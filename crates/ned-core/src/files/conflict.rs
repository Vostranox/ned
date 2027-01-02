// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! An open file conflict blocks automatic saves. Recheck both sides before resolving it
//! so a choice discards only changes the user saw.

use std::ops::Range;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, CancelToken, Cancelled, KeymapId, Kinded, LanguageId, Prio, UnitId, defer_drop};
use ned_text::{
    ChangeSet, DecorKind, DecorScope, Decoration, Gravity, Placement, PreparedChange, Rgba, StyledText, Text,
    VRow,
};
use smallvec::SmallVec;

use super::diff::FileChange;
use super::encoding::FileForm;
use super::save;
use super::sync::{self, Checked, Conflict, FileSync, Synced};
use super::visit::shown;
use crate::buffer::{BufferFlags, BufferKind, BufferSpec};
use crate::command::StaticPlace;
use crate::command::args::Args;
use crate::command::def::{CmdError, CmdResult, CommandDef, Handler};
use crate::command::invocation::Invocation;
use crate::cx::{AsyncCx, Cx};
use crate::edit::open_tx::{Caps, EditError, Origin};
use crate::editor::Editor;
use crate::event::hooks::HookErrors;
use crate::face::spec::{ColorRef, FaceSpec, Weight};
use crate::keymap::describe::{BindingContext, KeyNames};
use crate::mode::activate::{set_major, set_minor};
use crate::mode::{Detect, ModeDef, ModeKind};
use crate::registry::{RegisterError, Registrar};
use crate::view::display_rule::{DisplayAction, DisplayParams, display_buffer};

/// A full rewrite can put both versions of the file in the popup. Limit its size in bytes.
const MAX_DIFF: usize = 8 << 20;

pub(super) const SAVING: &str = "The file is being saved; try again";

const CHANGED: &str = "The buffer changed meanwhile; try again";

pub const MODE: &str = "changed-on-disk";

pub const BANNER_FACE: &str = "file-conflict-banner";

pub const DIFF_BUFFER: &str = "disk diff";

const COMMANDS: [(&str, &str); 5] = [
    (
        "file.conflict_take_disk",
        "In a buffer whose file changed on disk under its edits: take the file's text from disk (one \
         undoable change).",
    ),
    (
        "file.conflict_keep_buffer",
        "In a buffer whose file changed on disk under its edits: keep the buffer's text: the next save \
         writes it over the file's.",
    ),
    (
        "file.conflict_base",
        "In a buffer whose file changed on disk under its edits: put the buffer and the file back to the \
         text they last shared, and save it.",
    ),
    (
        "file.conflict_merge",
        "In a buffer whose file changed on disk under its edits: merge the file's changes into the buffer, \
         with diff3 markers where both changed the same lines.",
    ),
    (
        "file.conflict_diff",
        "In a buffer whose file changed on disk under its edits: show the diff from the buffer to the file \
         on disk in a popup.",
    ),
];

pub(crate) fn show(cx: &mut Cx<'_>, buffer: BufferId) {
    if let Some(mode) = cx.editor().reg.modes.id(MODE) {
        let _ = set_minor(cx, buffer, mode, true, HookErrors::Report);
    }
    let ed = cx.editor();
    ed.flush(buffer);
    if let Some(b) = ed.buffers.get_mut(buffer) {
        b.flags.insert(BufferFlags::CONFLICT);
    }
    if let Some(text) = banner_text(ed, buffer, &mut KeyNames::new(ed, buffer)) {
        put_banner(ed, buffer, &text);
    }
    if let Some(sync) = sync::sync_mut(ed, buffer) {
        sync.banner_keys = None;
    }
    sync::show_note(ed, buffer);
}

fn put_banner(ed: &mut Editor, buffer: BufferId, text: &str) {
    let ns = crate::decor::namespace(ed, sync::NAMESPACE);
    let face = ed.reg.faces.id(BANNER_FACE);
    ed.flush(buffer);
    let Some(b) = ed.buffers.get_mut(buffer) else {
        return;
    };
    let old = b.ext.get_mut::<FileSync>().and_then(|s| s.banner.take());
    let decor = &mut b.derived().decor;
    if let Some(old) = old {
        decor.remove(ns, old);
    }
    let id = decor.add(ns, banner(text, face));
    if let Some(sync) = b.ext.get_mut::<FileSync>() {
        sync.banner = Some(id);
    }
}

/// The banner follows the window accepting input for the conflicted file.
fn refresh_keys(cx: &mut Cx<'_>) {
    let ed = cx.editor();
    let buffers: SmallVec<[_; 1]> = ed
        .views
        .iter()
        .filter_map(|(view, v)| {
            let b = ed.buffers.get(v.buffer)?;
            (b.flags.contains(BufferFlags::CONFLICT) && ed.view_showing(v.buffer) == Some(view))
                .then_some((v.buffer, view))
        })
        .collect();
    for (buffer, view) in buffers {
        let ed = cx.editor();
        let context = BindingContext::capture(ed, view);
        let Some(sync) = sync::sync_mut(ed, buffer) else {
            continue;
        };
        if sync.banner_keys == context {
            continue;
        }
        sync.banner_keys = context;
        cx.spawn(
            crate::runtime::TaskScope::QuitScoped,
            "file.conflict_keys",
            move |core| {
                Box::pin(async move {
                    if let Ok(Some(text)) =
                        core.read(|r| banner_text(r.editor(), buffer, &mut KeyNames::live(r, &core, view)))
                    {
                        let _ = core.update(|cx| put_banner(cx.editor(), buffer, &text));
                    }
                })
            },
        );
    }
}

pub(crate) fn clear(cx: &mut Cx<'_>, buffer: BufferId) {
    let ed = cx.editor();
    let banner = sync::sync_mut(ed, buffer).and_then(|s| s.banner.take());
    sync::remove_decorations(ed, buffer, banner);
    if let Some(b) = ed.buffers.get_mut(buffer) {
        b.flags.remove(BufferFlags::CONFLICT);
    }
    sync::show_note(ed, buffer);
    if let Some(mode) = ed.reg.modes.id(MODE) {
        let _ = set_minor(cx, buffer, mode, false, HookErrors::Report);
    }
}

fn banner_text(ed: &Editor, buffer: BufferId, keys: &mut KeyNames<'_>) -> Option<String> {
    let b = ed.buffers.get(buffer)?;
    let name = b.file.as_ref()?.path.file_name()?.to_string_lossy().into_owned();
    let change = b.ext.get::<FileSync>()?.conflict()?.change;
    let by = match change.clock() {
        Some(clock) => format!("by {} ({clock})", change.by.label()),
        None => format!("by {}", change.by.label()),
    };
    Some(format!(
        "⚠ {name} changed on disk {by} — {} take disk   {} keep mine   {} base   {} merge   {} diff",
        keys.key("file.conflict_take_disk"),
        keys.key("file.conflict_keep_buffer"),
        keys.key("file.conflict_base"),
        keys.key("file.conflict_merge"),
        keys.key("file.conflict_diff"),
    ))
}

fn banner(text: &str, face: Option<ned_base::FaceId>) -> Decoration {
    Decoration {
        range: 0..0,
        kind: DecorKind::VirtualLines {
            placement: Placement::Above,
            rows: Arc::from([VRow {
                indent: 0,
                text: StyledText::plain(text, face),
                face,
                extend: true,
            }]),
            wrap: true,
            embed: None,
        },
        priority: 100,
        scope: DecorScope::Buffer,
        gravity: (Gravity::Left, Gravity::Left),
        evaporate: false,
        data: None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Resolution {
    TakeDisk,
    /// Leave the buffer unsaved so the next save overwrites the disk version.
    KeepBuffer,
    /// Both back to the base.
    Base,
    Merge,
    /// The diff in a popup. The conflict stays.
    Diff,
}

/// Encoding, BOM or line ending changes can invalidate a choice without a new text version.
#[derive(PartialEq)]
pub(crate) struct Sides {
    buffer: (ned_base::Version, FileForm),
    disk: (u64, Option<save::DiskVersion>),
}

impl Sides {
    pub(crate) fn of(b: &crate::Buffer, sync: &FileSync) -> Sides {
        Sides {
            buffer: (b.version(), b.form()),
            disk: (sync.generation, save::DiskVersion::seen(sync)),
        }
    }

    pub(super) fn check<'a>(&self, b: &'a crate::Buffer) -> Result<&'a FileSync, CmdError> {
        let sync = b.ext.get::<FileSync>().ok_or_else(|| CmdError::user(CHANGED))?;
        if sync.saving > 0 {
            return Err(CmdError::user(SAVING));
        }
        if sync.conflict().is_none()
            || sync.unverified.is_some()
            || sync.unread()
            || *self != Self::of(b, sync)
        {
            return Err(CmdError::user(CHANGED));
        }
        Ok(sync)
    }
}

struct Banner {
    conflict: Conflict,
    sides: Sides,
    base: Text,
    raw_base: bool,
    mine: Text,
    name: Arc<str>,
}

pub async fn resolve(core: &AsyncCx, buffer: BufferId, how: Resolution, cancel: &CancelToken) -> CmdResult {
    let chosen = core.update(|cx| {
        let ed = cx.editor();
        ed.flush(buffer);
        let b = ed.buffers.get(buffer)?;
        Some(Sides::of(b, b.ext.get::<FileSync>()?))
    })?;
    // The check already reported the deletion and cleared the banner.
    match crate::command::args::cancellable(cancel, sync::check_contents(core, buffer)).await?? {
        Checked::Deleted => return Ok(()),
        Checked::Unverified | Checked::ReadDenied => {
            return Err(CmdError::user("The file could not be verified"));
        }
        _ => {}
    }
    if how != Resolution::Diff
        && core.read(|r| sync::state(r.editor(), buffer).is_some_and(|s| s.saving > 0))?
    {
        return Err(CmdError::user(SAVING));
    }
    let banner = core
        .update(|cx| {
            let ed = cx.editor();
            ed.flush(buffer);
            let b = ed.buffers.get(buffer)?;
            let sync = b.ext.get::<FileSync>()?;
            Some(Banner {
                conflict: sync.conflict()?.clone(),
                sides: Sides::of(b, sync),
                base: sync.base().clone(),
                raw_base: sync.raw_base,
                mine: b.text().clone(),
                name: shown(&b.file.as_ref()?.path),
            })
        })?
        .ok_or_else(|| CmdError::user("The buffer's file has not changed on disk"))?;
    let Banner {
        conflict,
        sides,
        base,
        raw_base,
        mine,
        name,
    } = banner;
    let version = sides.buffer.0;
    let edited = chosen.as_ref().is_none_or(|chosen| chosen.buffer != sides.buffer);
    let replaced = chosen.is_none_or(|chosen| chosen.disk != sides.disk);
    let (theirs, form, raw) = (&conflict.theirs, conflict.form, conflict.raw);
    let settled: CmdResult = async {
        match how {
            Resolution::TakeDisk | Resolution::Base if edited => Err(CmdError::user(CHANGED)),
            Resolution::KeepBuffer | Resolution::Base if replaced => Err(CmdError::user(CHANGED)),
            Resolution::Base | Resolution::Merge if raw_base => {
                Err(CmdError::user("The file could not be verified"))
            }
            Resolution::TakeDisk => {
                let disk = (theirs.clone(), form, raw);
                let current = (mine.clone(), sides);
                take_disk_text(core, buffer, current, disk, &name, cancel).await
            }
            Resolution::KeepBuffer => {
                core.update(|cx| {
                    let b = cx.editor().buffers.get(buffer).ok_or(CmdError::Cancelled)?;
                    sides.check(b)?;
                    keep_buffer(cx, buffer, conflict.clone());
                    Ok(())
                })?
            }
            Resolution::Base => {
                let plan = plan_change(core, mine.clone(), version, base.clone(), cancel).await?;
                let approval = core.update(|cx| {
                    let ed = cx.editor();
                    ed.flush(buffer);
                    let b = ed.buffers.get(buffer).ok_or(CmdError::Cancelled)?;
                    sides.check(b)?;
                    let disk = sides.disk.1.clone().ok_or_else(|| CmdError::user(CHANGED))?;
                    let file = b.file.as_ref().ok_or(CmdError::Cancelled)?;
                    Ok::<_, CmdError>(save::WriteTarget::approved(&file.path, disk))
                })??;
                let restore = Some(Box::new((sides, plan)));
                save::save_approved(core, buffer, cancel, approval, restore).await.map(drop)
            }
            Resolution::Merge if raw => Err(CmdError::user(format!(
                "{name}'s bytes on disk are not text in its encoding: \\<changed-on-disk>\\[file.conflict_take_disk] shows them raw, \\[file.conflict_keep_buffer] keeps \
                 yours"
            ))),
            Resolution::Merge => {
                let current = (base.clone(), mine.clone(), sides);
                merge_disk(core, buffer, current, (theirs.clone(), form), &name, cancel).await
            }
            Resolution::Diff => show_diff(core, mine.clone(), theirs.clone(), &name, cancel).await,
        }
    }
    .await;
    // These may be the last references to texts the buffer released during the check.
    defer_drop((base, mine, conflict));
    settled
}

async fn take_disk_text(
    core: &AsyncCx,
    buffer: BufferId,
    (mine, sides): (Text, Sides),
    (theirs, form, raw): (Text, FileForm, bool),
    name: &str,
    cancel: &CancelToken,
) -> CmdResult {
    let plan = plan_change(core, mine, sides.buffer.0, theirs.clone(), cancel).await?;
    core.update(|cx| {
        let (stat, hash) =
            sync::state(cx.editor(), buffer).map_or((None, None), |s| (s.stat.clone(), s.fingerprint));
        let synced = Synced {
            text: theirs,
            form,
            stat,
            hash,
        };
        settle_with(cx, buffer, sides, plan, Origin::Disk, Some(synced))?;
        if raw {
            show_raw(cx.editor(), buffer, name);
        }
        super::revert::notify(cx.editor(), buffer, false);
        Ok(())
    })?
}

fn show_raw(ed: &mut Editor, buffer: BufferId, name: &str) {
    if let Some(b) = ed.buffers.get_mut(buffer) {
        b.flags.insert(BufferFlags::READ_ONLY);
        let version = b.version();
        if let Some(sync) = b.ext.get_mut::<FileSync>() {
            sync.raw = Some(version);
        }
    }
    ed.message(format!(
        "{name} is not text in its encoding: it shows raw and read-only; \\[file.set_encoding] reopens it in its encoding"
    ));
}

/// Raw bytes are only a comparison base. Keep the previous encoding for the next read.
fn keep_buffer(cx: &mut Cx<'_>, buffer: BufferId, conflict: Conflict) {
    let ed = cx.editor();
    let Some(sync) = sync::sync_mut(ed, buffer) else {
        return;
    };
    defer_drop(sync.conflict.take());
    defer_drop(std::mem::replace(&mut sync.base, conflict.theirs));
    sync.raw_base = conflict.raw;
    if !conflict.raw {
        sync.disk = conflict.form;
    }
    sync.generation += 1;
    if let Some(b) = ed.buffers.get_mut(buffer) {
        b.forget_saved();
    }
    ed.message("Keeping the buffer; \\[file.save] writes it over the file");
    clear(cx, buffer);
}

/// The disk text and metadata become the base. Preserve the buffer's explicit choices.
async fn merge_disk(
    core: &AsyncCx,
    buffer: BufferId,
    (base, mine, sides): (Text, Text, Sides),
    (theirs, form): (Text, FileForm),
    name: &str,
    cancel: &CancelToken,
) -> CmdResult {
    let other = theirs.clone();
    let (version, buffer_form) = sides.buffer;
    let merging = move |cancel: &CancelToken| -> Result<(FileChange, usize), Cancelled> {
        let (merged, conflicts) = merge3(&base, &mine, &other, cancel)?;
        let mut to = Text::from(merged.as_str());
        buffer_form.apply_line_choice(&mut to);
        Ok((FileChange::reload(&mine, &to, version, cancel)?, conflicts))
    };
    let (plan, conflicts) = core
        .services()
        .cpu
        .run(Prio::Interactive, cancel.clone(), merging)
        .await??;
    core.update(|cx| {
        settle_with(cx, buffer, sides, plan, Origin::User, None)?;
        let ed = cx.editor();
        if let Some(b) = ed.buffers.get_mut(buffer)
            && let Some(sync) = b.ext.get_mut::<FileSync>()
        {
            defer_drop(sync.conflict.take());
            b.form = b.form.merged(sync.disk, form);
            defer_drop(std::mem::replace(&mut sync.base, theirs));
            sync.disk = form;
            sync.meta_changed = b.form.meta != form.meta;
        }
        clear(cx, buffer);
        cx.editor().message(match conflicts {
            0 => format!("Merged the changes of {name} on disk"),
            1 => String::from("Merged with 1 conflict to resolve"),
            n => format!("Merged with {n} conflicts to resolve"),
        });
        Ok::<(), CmdError>(())
    })?
}

fn take_disk(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move { resolve(&core, inv.buffer, Resolution::TakeDisk, &inv.cancel).await })
}

fn keep(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move { resolve(&core, inv.buffer, Resolution::KeepBuffer, &inv.cancel).await })
}

fn back_to_base(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move { resolve(&core, inv.buffer, Resolution::Base, &inv.cancel).await })
}

fn merge(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move { resolve(&core, inv.buffer, Resolution::Merge, &inv.cancel).await })
}

fn diff(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move { resolve(&core, inv.buffer, Resolution::Diff, &inv.cancel).await })
}

async fn show_diff(core: &AsyncCx, mine: Text, theirs: Text, name: &str, cancel: &CancelToken) -> CmdResult {
    let (popup, current, version) = core
        .update(|cx| {
            let ed = cx.editor();
            let popup = match ed.buffers.find(crate::files::DIFF_KIND, DIFF_BUFFER) {
                Some(existing) => existing,
                None => ed.create_buffer(
                    BufferSpec::new(DIFF_BUFFER, BufferKind::Special).tool(crate::files::DIFF_KIND),
                ),
            };
            ed.flush(popup);
            let b = ed.buffers.get(popup)?;
            Some((popup, b.text().clone(), b.version()))
        })?
        .ok_or_else(|| CmdError::user("The diff buffer was killed"))?;
    let labels = (format!("{name} (buffer)"), format!("{name} (disk)"));
    let diffing = move |cancel: &CancelToken| -> Result<PreparedChange, Cancelled> {
        let mut diff = unified(&mine, &theirs, &labels.0, &labels.1, cancel)?;
        cap_diff(&mut diff, MAX_DIFF);
        let mut edits = ChangeSet::builder(current.len());
        edits.replace(0..current.len(), &diff);
        Ok(PreparedChange::from_edits(&current, version, edits.build()))
    };
    let plan = core
        .services()
        .cpu
        .run(Prio::Interactive, cancel.clone(), diffing)
        .await??;
    core.update(|cx| fill_diff(cx, popup, plan))?
}

fn cap_diff(diff: &mut String, limit: usize) {
    if diff.len() > limit {
        let cut = diff.as_bytes()[..limit]
            .iter()
            .rposition(|&c| c == b'\n')
            .map_or(0, |at| at + 1);
        diff.truncate(cut);
        diff.push_str("[The diff goes on: it is cut here]\n");
    }
}

/// Each invocation rebuilds the diff, so the popup needs no undo history.
fn fill_diff(cx: &mut Cx<'_>, popup: BufferId, plan: PreparedChange) -> CmdResult {
    let refused = |err: EditError| CmdError::failed(err.kind(), &err);
    let mut tx = cx
        .edit_with(popup, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
        .map_err(refused)?;
    tx.apply_prepared(plan)
        .map_err(|err| err.on_stale(|| CmdError::user("The diff buffer changed meanwhile; try again")))?;
    let ed = cx.editor();
    if let Some(b) = ed.buffers.get_mut(popup) {
        b.flags.insert(BufferFlags::READ_ONLY);
    }
    if let Some(mode) = ed.reg.modes.id("diff") {
        set_major(cx, popup, mode)?;
    }
    display_buffer(cx, popup, DisplayAction::BottomPopup, DisplayParams::POPUP);
    Ok(())
}

async fn plan_change(
    core: &AsyncCx,
    from: Text,
    version: ned_base::Version,
    to: Text,
    cancel: &CancelToken,
) -> Result<FileChange, CmdError> {
    let planning = move |cancel: &CancelToken| FileChange::reload(&from, &to, version, cancel);
    Ok(core
        .services()
        .cpu
        .run(Prio::Interactive, cancel.clone(), planning)
        .await??)
}

/// When taking the disk version, share the buffer's rope so the decoded copy can be freed.
fn settle_with(
    cx: &mut Cx<'_>,
    buffer: BufferId,
    sides: Sides,
    plan: FileChange,
    origin: Origin,
    synced: Option<Synced>,
) -> CmdResult {
    let ed = cx.editor();
    ed.flush(buffer);
    let current = ed.buffers.get(buffer).ok_or_else(|| CmdError::user(CHANGED));
    if let Err(err) = current.and_then(|b| sides.check(b)) {
        defer_drop(synced.map(|synced| synced.text));
        return Err(err);
    }
    if let Err(err) = sync::apply(cx, buffer, plan, origin) {
        defer_drop(synced.map(|synced| synced.text));
        return Err(err.on_stale(|| CmdError::user(CHANGED)));
    }
    match synced {
        Some(mut synced) => {
            if let Some(b) = cx.editor().buffers.get_mut(buffer) {
                let version = b.version();
                b.mark_saved(version);
                b.form = synced.form;
                defer_drop(std::mem::replace(&mut synced.text, b.text().clone()));
            }
            sync::resynced(cx, buffer, synced);
        }
        None => {
            if let Some(b) = cx.editor().buffers.get_mut(buffer) {
                b.forget_saved();
            }
            if let Some(sync) = sync::sync_mut(cx.editor(), buffer) {
                sync.generation += 1;
            }
        }
    }
    Ok(())
}

/// Line-based diff3. Returns the merged text and conflict count.
pub fn merge3(
    base: &Text,
    mine: &Text,
    theirs: &Text,
    cancel: &CancelToken,
) -> Result<(String, usize), Cancelled> {
    let ours = hunks(base, mine, cancel)?;
    let other = hunks(base, theirs, cancel)?;
    let base_str = base.slice(0..base.len()).to_cow();
    let mut out = String::with_capacity(mine.len().max(theirs.len()));
    let mut conflicts = 0;
    let (mut i, mut j, mut copied) = (0, 0, 0);
    while i < ours.len() || j < other.len() {
        // The next chunk: hunks of either side whose base ranges overlap or touch, grown until none does.
        let start = match (ours.get(i), other.get(j)) {
            (Some(a), Some(b)) => a.0.start.min(b.0.start),
            (Some(a), None) => a.0.start,
            (None, Some(b)) => b.0.start,
            (None, None) => break,
        };
        let (mut end, i0, j0) = (start, i, j);
        loop {
            if let Some(a) = ours.get(i).filter(|a| a.0.start <= end) {
                end = end.max(a.0.end);
                i += 1;
            } else if let Some(b) = other.get(j).filter(|b| b.0.start <= end) {
                end = end.max(b.0.end);
                j += 1;
            } else {
                break;
            }
        }
        out.push_str(&base_str[copied..start]);
        copied = end;
        let side = |hunks: &[Hunk]| version_of(&base_str, start..end, hunks);
        match (i0 < i, j0 < j) {
            (true, false) => out.push_str(&side(&ours[i0..i])),
            (false, true) => out.push_str(&side(&other[j0..j])),
            _ => {
                let (a, b) = (side(&ours[i0..i]), side(&other[j0..j]));
                if a == b {
                    out.push_str(&a);
                } else {
                    conflicts += 1;
                    conflict_block(&mut out, &a, &base_str[start..end], &b);
                }
            }
        }
    }
    out.push_str(&base_str[copied..]);
    Ok((out, conflicts))
}

/// A line hunk: a base range and its replacement.
type Hunk = (Range<usize>, Arc<str>);

fn hunks(base: &Text, other: &Text, cancel: &CancelToken) -> Result<Vec<Hunk>, Cancelled> {
    Ok(ned_text::line_diff_within(base, other, cancel)?
        .edits()
        .iter()
        .map(|e| (e.at.clone(), Arc::clone(&e.text)))
        .collect())
}

fn version_of(base: &str, range: Range<usize>, hunks: &[Hunk]) -> String {
    let mut out = String::new();
    let mut at = range.start;
    for (r, text) in hunks {
        out.push_str(&base[at..r.start]);
        out.push_str(text);
        at = r.end;
    }
    out.push_str(&base[at..range.end]);
    out
}

fn conflict_block(out: &mut String, mine: &str, base: &str, theirs: &str) {
    for (marker, lines) in [
        ("<<<<<<< buffer\n", mine),
        ("||||||| base\n", base),
        ("=======\n", theirs),
    ] {
        out.push_str(marker);
        out.push_str(lines);
        if !lines.is_empty() && !lines.ends_with('\n') {
            out.push('\n');
        }
    }
    out.push_str(">>>>>>> disk\n");
}

const CONTEXT: usize = 3;

pub fn unified(
    a: &Text,
    b: &Text,
    a_label: &str,
    b_label: &str,
    cancel: &CancelToken,
) -> Result<String, Cancelled> {
    let changes = ned_text::line_diff_within(a, b, cancel)?;
    if changes.is_empty() {
        return Ok(String::new());
    }
    let (a_str, b_str) = (a.slice(0..a.len()).to_cow(), b.slice(0..b.len()).to_cow());
    let a_lines: Vec<&str> = a_str.split_inclusive('\n').collect();
    let b_lines: Vec<&str> = b_str.split_inclusive('\n').collect();
    // Each pair uses line indices in the old and new texts respectively.
    let mut spans: Vec<(Range<usize>, Range<usize>)> = Vec::new();
    let mut shift: isize = 0;
    for edit in changes.edits() {
        let old = line_span(a, a_str.ends_with('\n'), &edit.at);
        let new_start = old.start.saturating_add_signed(shift);
        let new = new_start..new_start + edit.text.split_inclusive('\n').count();
        shift += new.len() as isize - old.len() as isize;
        spans.push((old, new));
    }
    let mut out = format!("--- {a_label}\n+++ {b_label}\n");
    let mut k = 0;
    while k < spans.len() {
        // A hunk: changes whose contexts meet.
        let mut last = k;
        while last + 1 < spans.len() && spans[last + 1].0.start <= spans[last].0.end + 2 * CONTEXT {
            last += 1;
        }
        let first_a = spans[k].0.start.saturating_sub(CONTEXT);
        let end_a = (spans[last].0.end + CONTEXT).min(a_lines.len());
        let first_b = spans[k].1.start.saturating_sub(spans[k].0.start - first_a);
        let end_b = (spans[last].1.end + (end_a - spans[last].0.end)).min(b_lines.len());
        let header = |start: usize, len: usize| match len {
            0 => format!("{start},0"),
            1 => format!("{}", start + 1),
            _ => format!("{},{len}", start + 1),
        };
        out.push_str(&format!(
            "@@ -{} +{} @@\n",
            header(first_a, end_a - first_a),
            header(first_b, end_b - first_b)
        ));
        let mut at = first_a;
        for (old, new) in &spans[k..=last] {
            push_lines(&mut out, ' ', &a_lines[at..old.start]);
            push_lines(&mut out, '-', &a_lines[old.clone()]);
            push_lines(&mut out, '+', &b_lines[new.clone()]);
            at = old.end;
        }
        push_lines(&mut out, ' ', &a_lines[at..end_a]);
        k = last + 1;
    }
    Ok(out)
}

/// `closed` means the text ends in a line break.
fn line_span(text: &Text, closed: bool, range: &Range<usize>) -> Range<usize> {
    let line = |at: usize| text.line_of(at) as usize;
    // `line_of` returns the unterminated last line at EOF. Count it in a range reaching EOF.
    let open_tail = !closed && range.end == text.len() && range.end > range.start;
    line(range.start)..line(range.end) + usize::from(open_tail)
}

fn push_lines(out: &mut String, mark: char, lines: &[&str]) {
    for line in lines {
        out.push(mark);
        out.push_str(line);
        if !line.ends_with('\n') {
            out.push_str("\n\\ No newline at end of file\n");
        }
    }
}

fn mode() -> ModeDef {
    ModeDef {
        id: ned_base::ModeId(0),
        name: Arc::from(MODE),
        kind: ModeKind::Minor { global: false },
        parent: None,
        extra_parents: SmallVec::new(),
        lighter: None,
        keymap: KeymapId(0),
        options: Vec::new(),
        detect: Detect::default(),
        language: None::<LanguageId>,
        initial_state: None,
        setup: None,
        teardown: None,
        globalize: None,
        owner: UnitId::default(),
        doc: Arc::from(
            "The keys of a buffer whose file changed on disk while it was modified: `\\<changed-on-disk>\\[file.conflict_take_disk]` takes the \
             disk's text, `\\[file.conflict_keep_buffer]` keeps the buffer's, `\\[file.conflict_base]` goes back to the base, `\\[file.conflict_merge]` merges, \
             `\\[file.conflict_diff]` shows the diff.",
        ),
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.face(
        BANNER_FACE,
        FaceSpec {
            fg: Some(ColorRef::Rgba(Rgba::rgb(0xf0, 0xca, 0x54))),
            bg: Some(ColorRef::Rgba(Rgba::rgb(0x46, 0x3e, 0x2a))),
            weight: Some(Weight(700)),
            extend: Some(true),
            ..FaceSpec::default()
        },
    );
    reg.mode(mode())?;
    reg.background("file.conflict_keys", refresh_keys);
    let handlers: [Handler; 5] = [
        Handler::Async(take_disk),
        Handler::Async(keep),
        Handler::Async(back_to_base),
        Handler::Async(merge),
        Handler::Async(diff),
    ];
    for ((name, doc), handler) in COMMANDS.into_iter().zip(handlers) {
        reg.command(CommandDef::at(
            StaticPlace::Modes(&["changed-on-disk"]),
            name,
            doc,
            handler,
        ))?;
    }
    Ok(())
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "the test thread creates and inspects its private file fixtures"
)]
mod tests {
    use super::*;

    fn merged(base: &str, mine: &str, theirs: &str) -> (String, usize) {
        let never = CancelToken::never();
        merge3(&Text::from(base), &Text::from(mine), &Text::from(theirs), &never).expect("never cancelled")
    }

    #[test]
    fn conflict_on_clean_text() {
        crate::files::visit::tests::with_file("conflict-clean", async |t, b, path, cancel| {
            for keep in [true, false] {
                std::fs::write(path, "on disk").unwrap();
                t.update(|cx| {
                    let v = cx.editor().buffers.get(b).unwrap().version();
                    cx.edit(b).unwrap().insert(0, "x").unwrap();
                    crate::edit::commit::commit_buffer(cx, b);
                    assert_ne!(v, cx.editor().buffers.get(b).unwrap().version());
                });
                assert!(matches!(
                    sync::check(&t.core, b).await.unwrap(),
                    Checked::Conflict
                ));
                t.update(|cx| {
                    cx.edit(b).unwrap().replace(0..1, "").unwrap();
                    crate::edit::commit::commit_buffer(cx, b);
                    let buffer = cx.editor().buffers.get_mut(b).unwrap();
                    buffer.mark_saved(buffer.version());
                });
                let action = if keep {
                    Resolution::KeepBuffer
                } else {
                    Resolution::Base
                };
                resolve(&t.core, b, action, cancel).await.unwrap();
                if keep {
                    assert!(t.read(|ed| ed.buffers.get(b).unwrap().modified()));
                    save::save(&t.core, b, cancel).await.unwrap();
                }
                assert_eq!(std::fs::read_to_string(path).unwrap(), "saved\n");
            }
        });
    }

    #[test]
    fn an_unverified_file_leaves_the_conflict_open() {
        crate::files::visit::tests::with_file("conflict-read", async |t, b, path, cancel| {
            t.update(|cx| {
                cx.edit(b).unwrap().insert(0, "mine ").unwrap();
                crate::edit::commit::commit_buffer(cx, b);
            });
            std::fs::write(path, "theirs").unwrap();
            assert_eq!(sync::check(&t.core, b).await.unwrap(), Checked::Conflict);
            std::fs::remove_file(path).unwrap();
            std::fs::create_dir(path).unwrap();
            for action in [
                Resolution::TakeDisk,
                Resolution::Merge,
                Resolution::Diff,
                Resolution::KeepBuffer,
                Resolution::Base,
            ] {
                assert!(matches!(
                    resolve(&t.core, b, action, cancel).await,
                    Err(CmdError::User(_))
                ));
                t.read(|ed| {
                    assert!(sync::state(ed, b).unwrap().conflict().is_some());
                    let buf = ed.buffers.get(b).unwrap();
                    assert_eq!(buf.text(), &Text::from("mine saved\n"));
                    assert!(buf.modified());
                });
            }
        });
    }

    #[test]
    fn a_replaced_conflict_cannot_be_taken() {
        crate::files::visit::tests::with_file("conflict-replaced", async |t, b, path, _| {
            t.update(|cx| {
                cx.edit(b).unwrap().insert(0, "mine").unwrap();
                crate::edit::commit::commit_buffer(cx, b);
            });
            std::fs::write(path, "theirs").unwrap();
            assert!(matches!(
                sync::check(&t.core, b).await.unwrap(),
                Checked::Conflict
            ));
            let plan = || {
                t.read(|ed| {
                    let buf = ed.buffers.get(b).unwrap();
                    let sync = sync::state(ed, b).unwrap();
                    (
                        Sides::of(buf, sync),
                        FileChange::reload(buf.text(), buf.text(), buf.version(), &CancelToken::never())
                            .unwrap(),
                    )
                })
            };
            let (rev, empty) = plan();
            std::fs::write(path, "theirs again").unwrap();
            sync::check(&t.core, b).await.unwrap();
            assert!(
                t.update(|cx| settle_with(cx, b, rev, empty, Origin::User, None))
                    .is_err()
            );
            let (rev, empty) = plan();
            t.update(|cx| {
                cx.edit(b).unwrap().insert(0, "more").unwrap();
                crate::edit::commit::commit_buffer(cx, b);
                assert!(settle_with(cx, b, rev, empty, Origin::User, None).is_err());
            });
            assert!(t.read(|ed| sync::state(ed, b).unwrap().conflict().is_some()));
        });
    }

    #[test]
    fn merging_keeps_independent_changes_and_marks_overlaps() {
        let base = "a\nb\nc\nd\ne\nf\n";
        let mine = "A\nb\nc\nd\ne\nf\n";
        let theirs = "a\nb\nc\nd\ne\nF\n";
        let at_eof = "<<<<<<< buffer\ny\n||||||| base\nx\n=======\nz\n>>>>>>> disk\n";
        for (base, mine, theirs, expected, count) in [
            (base, mine, theirs, "A\nb\nc\nd\ne\nF\n", 0),
            (base, mine, mine, mine, 0),
            (base, base, theirs, theirs, 0),
            (
                "a\nb\nc\n",
                "a\nmine\nc\n",
                "a\ntheirs\nc\n",
                "a\n<<<<<<< buffer\nmine\n||||||| base\nb\n=======\ntheirs\n>>>>>>> disk\nc\n",
                1,
            ),
            ("x", "y", "z", at_eof, 1),
        ] {
            assert_eq!(merged(base, mine, theirs), (expected.to_owned(), count));
        }
    }

    #[test]
    fn the_diff_limit_can_cut_through_a_multibyte_character() {
        for (mut diff, limit, prefix) in [("ok\né\n".to_string(), 4, "ok\n["), ("界".repeat(500), 1, "[")] {
            cap_diff(&mut diff, limit);
            assert!(diff.starts_with(prefix));
        }
    }

    #[test]
    fn unified_diffs_read_as_diff_u() {
        let diff = |a: &str, b: &str| {
            unified(&Text::from(a), &Text::from(b), "a", "b", &CancelToken::never()).unwrap()
        };
        let a = "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n";
        let b = "1\n2\n3\n4\nfive\n6\n7\n8\n9\n10\n11\n";
        assert_eq!(
            diff(a, b),
            "--- a\n+++ b\n@@ -2,9 +2,10 @@\n 2\n 3\n 4\n-5\n+five\n 6\n 7\n 8\n 9\n 10\n+11\n"
        );
        assert_eq!(
            diff("x", "y"),
            "--- a\n+++ b\n@@ -1 +1 @@\n-x\n\\ No newline at end of file\n+y\n\\ No newline at end of file\n"
        );
        assert_eq!(diff(a, a), "");
    }
}
