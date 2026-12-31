// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Install the layout before loading missing buffers. Visible windows share
//! read-only placeholders until their recipes finish. Hidden tabs wait until
//! shown, except that scratch buffers load immediately. Restart without a display
//! also loads local files for clients.
//! A visit can replace a placeholder before its recipe runs. Keep each window's saved
//! position until the replacement has its text.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::rc::Rc;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, UNIX_EPOCH};

use futures_util::future::{self, Either, LocalBoxFuture};
use futures_util::{StreamExt, stream};
use ned_base::{AnchorId, BufferId, CancelToken, FrameId, Pos, Prio, SubId, ViewId, WireId};
use serde_json::Value as Json;
use tokio::sync::{Notify, Semaphore, oneshot};

use super::doc::{BufferEntry, FrameRecord, JumpPlace, JumpRecord, SessionDoc, plural};
use super::recipe::{self, FILE, Restoring, Saver};
use super::record;
use super::{RESTORE, RESTORED_EVENT};
use crate::buffer::kind::DIR_LISTING;
use crate::buffer::name::{self, DerivedName};
use crate::buffer::{Buffer, BufferFlags, BufferKind, BufferProps, BufferSpec, Role};
use crate::command::args::{ArgSpec, ArgValue, Args, SourceSpec, cancellable};
use crate::command::def::{CmdError, CmdResult, CommandDef, Handler};
use crate::command::invocation::Invocation;
use crate::cx::{AsyncCx, Cx};
use crate::edit::open_tx::{Caps, Origin};
use crate::editor::Editor;
use crate::event::{EventKind, Scope, Subscription};
use crate::option::store::{self, SetRequest};
use crate::option::{OptScope, Source, opt};
use crate::prompt::{Asker, ask_with_default};
use crate::redisplay::modeline::{self, Span};
use crate::registry::{RegisterError, Registrar};
use crate::runtime::{GateState, PendingMenuInput, TaskScope, waits};
use crate::server::{self, Frontend};
use crate::space::{self, Layout, TabLayout};
use crate::syntax::barrier;
use crate::value::{Callback, Value};
use crate::view::config::WindowRecord;
use crate::view::frame::{FRAME_CLASS, own_class};
use crate::view::jumps::{self, SESSION_HISTORY};
use crate::view::{View, WindowConfig, config, ops, tab};

const TERMINAL: &str = "terminal";

const AGENT: &str = "agent";

struct Placeholder {
    entry: BufferEntry,
    /// Deferred reads from a restart must never pick up another process's recovery copies.
    from_restart: bool,
    failed: Option<String>,
    restoring: Option<Underway>,
    /// The recipe has taken the title and will replace the placeholder when its panel is ready.
    released: bool,
}

#[derive(Clone)]
struct Underway {
    done: Arc<Notify>,
    stop: CancelToken,
}

/// A file visit can replace a placeholder before its text has arrived.
#[derive(Default)]
struct SavedPositions(HashMap<ViewId, WindowRecord>);

/// A tool can restore an editable tail before its read-only prefix arrives.
struct PendingPrefix {
    old: (Pos, u32),
    tail: AnchorId,
    windows: HashMap<ViewId, PlacedWindow>,
}

impl PendingPrefix {
    fn live_tail(&self, buf: &Buffer) -> Option<(Pos, u32)> {
        let start = buf.anchors().pos(self.tail)?;
        Some((start, buf.text().line_of(start)))
    }
}

pub fn defer_prefix(ed: &mut Editor, b: BufferId, old: (Pos, u32), tail: AnchorId) {
    if let Some(buf) = ed.buffers.get_mut(b) {
        buf.ext.insert(PendingPrefix {
            old,
            tail,
            windows: HashMap::new(),
        });
    }
}

/// Window positions and the saved tail must use the same coordinates until the prefix arrives.
pub fn recorded_prefix(buf: &Buffer) -> Option<(Pos, u32)> {
    let old = buf.ext.get::<PendingPrefix>()?.old;
    (old.0 != Pos::MAX).then_some(old)
}

pub(crate) fn initial_position<'a>(buf: &Buffer, record: &'a WindowRecord) -> Cow<'a, WindowRecord> {
    if let Some(pending) = buf.ext.get::<PendingPrefix>()
        && let Some(tail) = pending.live_tail(buf)
    {
        let mut initial = record.clone();
        move_tail(&mut initial, pending.old, tail);
        return Cow::Owned(initial);
    }
    Cow::Borrowed(record)
}

pub(crate) fn record_tail(buf: &Buffer, view: &View, record: &mut WindowRecord) {
    if let Some(pending) = buf.ext.get::<PendingPrefix>()
        && let Some(old) = recorded_prefix(buf)
        && let Some(tail) = pending.live_tail(buf)
    {
        move_tail(record, tail, old);
        if let Some(placed) = pending.windows.get(&view.id).filter(|p| p.unmoved(view)) {
            record.top_line = placed.record.top_line;
        }
    }
}

fn move_tail(record: &mut WindowRecord, old: (Pos, u32), new: (Pos, u32)) {
    let shift = |p: &mut Pos| {
        if *p >= old.0 {
            *p = new.0.saturating_add(*p - old.0);
        }
    };
    for (head, mark) in &mut record.selections {
        shift(head);
        if let Some(mark) = mark {
            shift(mark);
        }
    }
    if record.top_line >= old.1 {
        record.top_line = new.1.saturating_add(record.top_line - old.1);
    }
}

/// Provider edits map the live selections. Only an explicit move or scroll supersedes the recording.
pub fn prefix_loaded(ed: &mut Editor, b: BufferId) {
    ed.flush(b);
    let Some(buf) = ed.buffers.get_mut(b) else { return };
    let Some(pending) = buf.ext.remove::<PendingPrefix>() else {
        return;
    };
    let Some(tail) = pending.live_tail(buf) else {
        return;
    };
    let lines = buf.text().line_count();
    for (id, mut placed) in pending.windows {
        let Some(v) = ed.views.get(id) else { continue };
        if placed.unmoved(v) {
            let draft = placed.in_tail(pending.old.0);
            move_tail(&mut placed.record, pending.old, tail);
            if draft {
                // The live selections already followed any edits to the draft.
                ed.views[id]
                    .layout
                    .set_top(ned_layout::Top::at(placed.record.top_line.min(lines)));
            } else {
                config::restore_position(ed, id, &placed.record, v.role);
            }
        }
    }
}

pub(crate) fn remember_position(ed: &mut Editor, buffer: BufferId, view: ViewId, record: &WindowRecord) {
    if let Some(b) = ed.buffers.get_mut(buffer)
        && (is_placeholder(b) || (b.file.is_some() && b.flags.contains(BufferFlags::LOADING)))
    {
        b.ext
            .get_or_default::<SavedPositions>()
            .0
            .insert(view, record.clone());
    } else if let Some(pending) = ed
        .buffers
        .get_mut(buffer)
        .and_then(|b| b.ext.get_mut::<PendingPrefix>())
        && let Some(v) = ed.views.get(view)
    {
        pending.windows.insert(
            view,
            PlacedWindow {
                buffer,
                record: record.clone(),
                at: (v.sels.generation(), v.sels.writes()),
                scroll: v.layout.scroll_generation(),
            },
        );
    } else if expecting_copies(ed)
        && text_pending(ed, buffer)
        && let Some(v) = ed.views.get(view)
    {
        let placed = PlacedWindow {
            buffer,
            record: record.clone(),
            at: (v.sels.generation(), v.sels.version()),
            scroll: v.layout.scroll_generation(),
        };
        ed.ext
            .get_or_default::<BeforeRecovery>()
            .windows
            .insert(view, placed);
    }
}

pub(crate) fn move_position(ed: &mut Editor, buffer: BufferId, from: ViewId, to: ViewId) {
    if let Some(saved) = ed
        .buffers
        .get_mut(buffer)
        .and_then(|b| b.ext.get_mut::<SavedPositions>())
        && let Some(mut record) = saved.0.remove(&from)
    {
        record.view = Some(to);
        saved.0.insert(to, record);
    }
}

pub(crate) fn expect_head(ed: &mut Editor, buffer: BufferId, view: ViewId, head: Pos) {
    let saved = pending_position(ed, buffer, view);
    let record = WindowRecord {
        top_line: saved.map_or(0, |record| record.top_line),
        selections: vec![(head, None)],
        ..config::empty_record()
    };
    remember_position(ed, buffer, view, &record);
}

/// Even after the file loads, offsets can still refer to a recovery copy yet to arrive.
pub(crate) fn text_pending(ed: &Editor, buffer: BufferId) -> bool {
    ed.buffers.get(buffer).is_some_and(|b| {
        is_placeholder(b)
            || b.flags.contains(BufferFlags::LOADING)
            || (b.file.is_some()
                && ed
                    .ext
                    .get::<BeforeRecovery>()
                    .is_some_and(|before| !before.recovered.contains(&buffer)))
    })
}

pub(crate) fn saved_position(buffer: &Buffer, view: ViewId) -> Option<&WindowRecord> {
    buffer.ext.get::<SavedPositions>()?.0.get(&view)
}

/// Live draft selections track edits. A reader only sees the temporary prefix.
pub fn deferred_reader<'a>(buf: &'a Buffer, view: &View) -> Option<&'a WindowRecord> {
    let pending = buf.ext.get::<PendingPrefix>()?;
    let placed = pending.windows.get(&view.id)?;
    (placed.unmoved(view) && !placed.in_tail(pending.old.0)).then_some(&placed.record)
}

pub(crate) fn pending_position(ed: &Editor, buffer: BufferId, view: ViewId) -> Option<&WindowRecord> {
    let buf = ed.buffers.get(buffer)?;
    saved_position(buf, view)
        .or_else(|| deferred_reader(buf, ed.views.get(view)?))
        .or_else(|| {
            let placed = ed.ext.get::<BeforeRecovery>()?.windows.get(&view)?;
            placed.unchanged(ed.views.get(view)?).then_some(&placed.record)
        })
}

/// `into` can differ from `buffer` if two visits merged.
pub(crate) fn file_loaded(ed: &mut Editor, buffer: BufferId, into: BufferId) {
    jumps::text_arrived(ed, buffer, into);
    let Some(saved) = ed
        .buffers
        .get_mut(buffer)
        .and_then(|b| b.ext.remove::<SavedPositions>())
    else {
        return;
    };
    for (view, record) in saved.0 {
        if let Some(v) = ed.views.get(view).filter(|v| v.buffer == into) {
            config::restore_position(ed, view, &record, v.role);
        }
    }
}

/// Recorded positions refer to unsaved text. Applying recovery copies to the
/// older file would move those positions a second time.
#[derive(Default)]
struct BeforeRecovery {
    windows: HashMap<ViewId, PlacedWindow>,
    recovered: HashSet<BufferId>,
}

struct PlacedWindow {
    buffer: BufferId,
    record: WindowRecord,
    /// A move away and back to the same offset still belongs to the user.
    at: (u64, u64),
    scroll: u64,
}

impl PlacedWindow {
    /// A prefix edit maps the selections without writing a new cursor position.
    fn unmoved(&self, view: &View) -> bool {
        self.buffer == view.buffer
            && self.at == (view.sels.generation(), view.sels.writes())
            && self.scroll == view.layout.scroll_generation()
    }

    fn in_tail(&self, start: Pos) -> bool {
        self.record
            .selections
            .iter()
            .all(|(head, mark)| *head >= start && mark.is_none_or(|m| m >= start))
    }

    fn unchanged(&self, view: &View) -> bool {
        self.buffer == view.buffer && self.at == (view.sels.generation(), view.sels.version())
    }
}

#[must_use = "recorded positions wait for the unsaved text only while the guard lives"]
pub struct UnsavedText(AsyncCx);

/// A restart brings back its own recovery copies before this guard is dropped.
pub fn expect_unsaved_text(core: &AsyncCx) -> UnsavedText {
    let _ = core.update(|cx| cx.editor().ext.insert(BeforeRecovery::default()));
    UnsavedText(core.clone())
}

pub(super) fn expecting_copies(ed: &Editor) -> bool {
    ed.ext.get::<BeforeRecovery>().is_some()
}

impl Drop for UnsavedText {
    fn drop(&mut self) {
        let _ = self.0.update(|cx| {
            let ed = cx.editor();
            ed.ext.remove::<BeforeRecovery>();
            jumps::settle(ed);
        });
    }
}

/// Collect unmoved windows before replacing the file text with the recovery copy.
pub(crate) fn placed_windows(ed: &mut Editor, buffer: BufferId) -> Vec<(ViewId, WindowRecord)> {
    ed.flush(buffer);
    let Some(before) = ed.ext.get_mut::<BeforeRecovery>() else {
        return Vec::new();
    };
    before
        .windows
        .extract_if(|_, placed| placed.buffer == buffer)
        .filter_map(|(id, mut placed)| {
            let v = ed.views.get(id)?;
            if !placed.unchanged(v) {
                return None;
            }
            if v.layout.scroll_generation() != placed.scroll {
                placed.record.top_line = v.layout.top().block;
            }
            Some((id, placed.record))
        })
        .collect()
}

/// Restore positions in the same update as the recovery edit so undo records them too.
pub(crate) fn text_recovered(ed: &mut Editor, buffer: BufferId, windows: Vec<(ViewId, WindowRecord)>) {
    ed.flush(buffer);
    if let Some(before) = ed.ext.get_mut::<BeforeRecovery>() {
        before.recovered.insert(buffer);
        jumps::text_arrived(ed, buffer, buffer);
    }
    for (view, record) in windows {
        if let Some(role) = ed.views.get(view).map(|v| v.role) {
            config::restore_position(ed, view, &record, role);
        }
    }
}

/// Shared by the initial restore and visits to previously hidden tabs.
struct RecipeSlots(Arc<Semaphore>);

const MAX_RESTORES: usize = 4;

impl Default for RecipeSlots {
    fn default() -> Self {
        Self(Arc::new(Semaphore::new(MAX_RESTORES)))
    }
}

struct ReopenFrames;

/// A restart also reopens frames with their own class, including drop-down terminals.
pub fn reopen_frames(ed: &mut Editor) {
    ed.ext.insert(ReopenFrames);
}

struct StartupFrame {
    frame: FrameId,
    layout: tokio::sync::watch::Sender<()>,
}

/// Remember the startup frame before a client can open another one.
pub fn starts_in_focused_frame(ed: &mut Editor) {
    if let Some(frame) = ed.focused_frame() {
        ed.ext.insert(StartupFrame {
            frame,
            layout: tokio::sync::watch::Sender::new(()),
        });
    }
}

/// A cold client can arrive at startup idle, before the restored layout takes its windows.
/// Dropping the sender also releases clients when there is no layout to restore.
pub fn startup_layout(ed: &Editor) -> Option<tokio::sync::watch::Receiver<()>> {
    let start = ed.ext.get::<StartupFrame>()?;
    let restoring = ed.ext.get::<ReopenFrames>().is_some() || startup_policy(ed).as_ref() != "never";
    (!ed.bare() && restoring).then(|| start.layout.subscribe())
}

/// The command line waits for the layout. Once it has the window, a later read of the
/// session (after a failed first read) must leave that window alone.
struct StartupFiles(Option<oneshot::Sender<()>>);

struct StartupInput {
    id: ned_base::InvocationId,
    keys: Rc<PendingMenuInput>,
    finished: bool,
    destination: Option<FrameId>,
}

/// Native focus events for newly opened windows can arrive after the command line runs.
pub fn startup_window(ed: &Editor) -> Option<ViewId> {
    ed.ext
        .get::<StartupInput>()
        .and_then(|input| ed.focused_view(input.destination?))
        .or_else(|| ed.focused_view(ed.focused_frame()?))
}

/// SSH can need the keyboard before the visit can finish. Only new keys may answer it.
pub fn startup_askpass(cx: &mut Cx<'_>) -> Option<waits::EntryGuard> {
    let id = cx.editor().ext.get::<StartupInput>()?.id;
    cx.gate().prompt_opened(id);
    Some(waits::EntryGuard::new(cx, move |cx| {
        cx.gate().prompt_closed(id);
        cx.gate().keep_until_prompt(id);
        release_startup_input(cx);
    }))
}

/// Cancellation can end the visit before its password prompt closes.
fn release_startup_input(cx: &mut Cx<'_>) {
    if let Some(input) = cx.editor().ext.get::<StartupInput>()
        && input.finished
    {
        let id = input.id;
        if cx.gate().state(id) == Some(GateState::Held)
            && let Some(input) = cx.editor().ext.remove::<StartupInput>()
        {
            input.keys.opened();
            cx.gate().finish(id);
        }
    }
}

fn startup_policy(ed: &Editor) -> Arc<str> {
    opt(ed, RESTORE, BufferId::default(), ViewId::default())
}

/// Hold typed keys for the command-line destination until the caller drops the guard.
pub async fn before_startup_files(core: &AsyncCx) -> Option<waits::EntryGuard> {
    let (input, wait) = core
        .update(|cx| {
            let ed = cx.editor();
            if ed.bare() || startup_policy(ed).as_ref() == "never" {
                return None;
            }
            let (ready, wait) = oneshot::channel();
            ed.ext.insert(StartupFiles(Some(ready)));
            let id = ed.cmdloop.new_invocation();
            cx.gate().hold_until_prompt(
                id,
                "session.restore".into(),
                cx.services().clock.now(),
                ned_display::InputOrigin::Interactive,
            );
            let keys = PendingMenuInput::reserve(cx, id, CancelToken::never());
            cx.editor().ext.insert(StartupInput {
                id,
                keys,
                finished: false,
                destination: None,
            });
            // A skipped or failed restore has no layout to wait for.
            let done = waits::EntryGuard::new(cx, layout_ready);
            cx.spawn(TaskScope::Detached, "session.start", move |core| {
                Box::pin(async move {
                    let _done = done;
                    record::start(&core).await;
                })
            });
            let input = waits::EntryGuard::new(cx, |cx| {
                if let Some(input) = cx.editor().ext.get_mut::<StartupInput>() {
                    input.finished = true;
                }
                release_startup_input(cx);
            });
            Some((input, wait))
        })
        .ok()??;
    let _ = wait.await;
    Some(input)
}

fn layout_ready(cx: &mut Cx<'_>) {
    cx.editor().ext.remove::<StartupFrame>();
    if let Some(files) = cx.editor().ext.get_mut::<StartupFiles>()
        && let Some(ready) = files.0.take()
    {
        let _ = ready.send(());
    }
}

pub fn startup_over(ed: &mut Editor) {
    ed.ext.remove::<StartupFrame>();
    if record::started(ed) {
        ed.ext.remove::<StartupFiles>();
    }
    ed.ext.remove::<ReopenFrames>();
}

#[derive(Default)]
struct Waiting(HashSet<BufferId>);

#[derive(Default)]
struct Singletons(HashMap<Arc<str>, Option<BufferId>>);

/// Shared panels without a directory of their own follow the window that opens them.
struct WindowDirectory;

pub(crate) fn inherits_directory(buffer: &Buffer) -> bool {
    buffer.ext.get::<WindowDirectory>().is_some()
}

/// Entries of this kind share one buffer even before the tool first opens.
pub fn register_singleton(reg: &mut Registrar<'_>, kind: &'static str) {
    let tools = &mut reg.editor().ext.get_or_default::<Singletons>().0;
    let previous = tools.get(kind).copied();
    tools.entry(Arc::from(kind)).or_default();
    reg.replacing(kind, previous, move |ed, previous| {
        let tools = &mut ed.ext.get_or_default::<Singletons>().0;
        if let Some(slot) = previous {
            tools.insert(Arc::from(kind), slot);
        } else {
            tools.remove(kind);
        }
    });
}

fn is_singleton(ed: &Editor, kind: &str) -> bool {
    ed.ext.get::<Singletons>().is_some_and(|s| s.0.contains_key(kind))
}

impl Editor {
    pub(crate) fn panel_dir(&self, panel: BufferId, from: ViewId) -> Option<PathBuf> {
        self.buffers.get(panel)?.ext.get::<WindowDirectory>()?;
        let dir = crate::view::buffer_dir(self, from);
        (!dir.as_os_str().is_empty()).then_some(dir)
    }

    pub(crate) fn set_panel_dir(&mut self, view: ViewId, panel: BufferId, dir: Option<PathBuf>) {
        if let Some(dir) = dir
            && let Some(window) = self.views.get_mut(view).filter(|v| v.buffer == panel)
        {
            window.inherited_dir = Some(dir);
        }
    }

    pub fn singleton(&self, kind: &str) -> Option<BufferId> {
        let id = self.ext.get::<Singletons>()?.0.get(kind).copied().flatten()?;
        self.buffers.get(id).map(|_| id)
    }

    /// Panels with no fixed directory follow the window that displays them.
    pub fn create_panel(&mut self, spec: BufferSpec) -> BufferId {
        let inherits = spec.dir.as_os_str().is_empty();
        let id = self.create_buffer(spec);
        if inherits && let Some(b) = self.buffers.get_mut(id) {
            b.ext.insert(WindowDirectory);
        }
        id
    }

    /// Free the singleton's title even if a restore is queued for its placeholder.
    pub fn create_singleton(&mut self, spec: BufferSpec) -> BufferId {
        let kind = spec.props.kind.clone();
        if let Some(id) = self.singleton(&kind) {
            return id;
        }
        let holders: Vec<_> = holders_of_kind(self, &kind)
            .filter(|(_, p)| !p.released)
            .filter_map(|(id, _)| Some((id, placeholder_entry(self, id)?)))
            .collect();
        for (p, entry) in &holders {
            release_title(self, *p, entry);
        }
        let id = self.create_panel(spec);
        self.ext.get_or_default::<Singletons>().0.insert(kind, Some(id));
        for (p, entry) in holders {
            replace_placeholder(self, p, id, &entry);
        }
        id
    }
}

#[derive(Default)]
struct Became(HashMap<BufferId, BufferId>);

/// The saved row a process took over. Its original ID is for list position
/// only. Visits and commands must still use the current buffer and job.
pub struct RestoredProcess(pub BufferId);

/// List rows can still name a placeholder after a preview or visit replaces it.
pub fn live(ed: &Editor, b: BufferId) -> Option<BufferId> {
    let became = ed.ext.get::<Became>().map(|became| &became.0);
    let mut at = b;
    // A replacement can itself be a placeholder (duplicate directory listings).
    // Each link in the chain accounts for one retired placeholder ID.
    for _ in 0..=became.map_or(0, HashMap::len) {
        if ed.buffers.get(at).is_some() {
            return Some(at);
        }
        at = *became?.get(&at)?;
    }
    None
}

fn prune_replacements(ed: &mut Editor) {
    let Some(map) = ed.ext.get::<Became>() else {
        return;
    };
    let kept = map
        .0
        .keys()
        .filter_map(|&old| live(ed, old).map(|now| (old, now)))
        .collect();
    ed.ext.insert(Became(kept));
}

/// Two shells in one directory can save identical data. Track which entry
/// claimed each buffer so another name cannot take it.
#[derive(Default)]
struct Taken(HashMap<BufferId, String>);

fn take(ed: &mut Editor, b: BufferId, entry: &BufferEntry) {
    ed.ext.get_or_default::<Taken>().0.insert(b, entry.name.clone());
}

/// Claim the buffer in the update that chose it so another entry cannot take it.
pub(super) fn take_for(ed: &mut Editor, b: BufferId, what: &Restoring) {
    let name = ed
        .buffers
        .get(what.placeholder)
        .map_or_else(|| what.name.to_string(), |holder| holder.name().to_string());
    ed.ext.get_or_default::<Taken>().0.insert(b, name);
}

pub(super) fn taken(ed: &Editor, b: BufferId) -> bool {
    ed.ext
        .get::<Taken>()
        .is_some_and(|taken| taken.0.contains_key(&b))
}

/// A placeholder keeps the live title and reset state throughout the recipe's I/O.
pub fn placeholder_entry(ed: &Editor, b: BufferId) -> Option<BufferEntry> {
    let buffer = ed.buffers.get(b)?;
    let mut entry = buffer.ext.get::<Placeholder>()?.entry.clone();
    entry.name = buffer.name().to_string();
    refresh_props(buffer, &mut entry);
    if entry_path(&entry).is_some() {
        recipe::save_path_title(buffer, &mut entry.data);
    }
    let automatic = buffer.ext.get::<name::Automatic>().map(|a| a.name.to_string());
    if automatic.is_some() || entry.props.is_some() {
        entry
            .props
            .get_or_insert_with(|| super::doc::PropsRecord::of(&buffer.props))
            .automatic = automatic;
    }
    Some(entry)
}

fn refresh_props(buffer: &Buffer, entry: &mut BufferEntry) {
    if recorded_props(entry) != buffer.props {
        let mut props = super::doc::PropsRecord::of(&buffer.props);
        props.automatic = entry.props.take().and_then(|p| p.automatic);
        entry.props = Some(props);
    }
}

pub fn is_placeholder(buffer: &Buffer) -> bool {
    buffer.ext.get::<Placeholder>().is_some()
}

/// Lists need the recipe even during a slow restore, without copying drafts or attachments.
pub fn placeholder_process(buffer: &Buffer) -> Option<(&str, &Json)> {
    let entry = &buffer.ext.get::<Placeholder>()?.entry;
    let kind = entry.kind.as_str();
    matches!(kind, AGENT | TERMINAL).then_some((kind, &entry.data))
}

/// Showing the placeholder itself in any preview window would start its process.
pub fn process_notice(ed: &mut Editor, id: BufferId) -> Option<String> {
    placeholder_process(ed.buffers.get(id)?)?;
    ed.flush(id);
    let b = ed.buffers.get(id)?;
    Some(if b.text().is_empty() {
        format!("Restoring {}…", b.name())
    } else {
        b.text().slice(0..b.text().len()).to_string()
    })
}

fn placeholder_mut(ed: &mut Editor, id: BufferId) -> Option<&mut Placeholder> {
    ed.buffers.get_mut(id)?.ext.get_mut::<Placeholder>()
}

pub fn failed_placeholder(buffer: &Buffer) -> bool {
    buffer
        .ext
        .get::<Placeholder>()
        .is_some_and(|p| p.failed.is_some())
}

pub fn placeholder_file(buffer: &Buffer) -> Option<&Path> {
    let p = buffer.ext.get::<Placeholder>()?;
    recipe::text_field(&p.entry.data, "path")
        .filter(|_| p.entry.kind == FILE)
        .map(Path::new)
}

/// The directory a restored listing will reuse. Project trees have separate buffers.
pub fn placeholder_listing(buffer: &Buffer) -> Option<PathBuf> {
    let p = buffer.ext.get::<Placeholder>()?;
    if p.entry.kind != crate::buffer::kind::DIR_LISTING {
        return None;
    }
    let (dir, side) = recipe::recorded_listing(&p.entry.data)?;
    (!side).then_some(dir)
}

fn holders_of_kind<'a>(ed: &'a Editor, kind: &'a str) -> impl Iterator<Item = (BufferId, &'a Placeholder)> {
    ed.buffers.iter().filter_map(move |(id, buffer)| {
        let p = buffer.ext.get::<Placeholder>()?;
        (p.entry.kind == kind).then_some((id, p))
    })
}

/// Includes failed placeholders but excludes those already loading.
pub fn placeholders(ed: &Editor, kind: &str) -> Vec<(BufferId, Json)> {
    holders_of_kind(ed, kind)
        .filter(|(_, p)| p.restoring.is_none())
        .map(|(id, p)| (id, p.entry.data.clone()))
        .collect()
}

/// Across restores a file keeps one placeholder per path and a singleton tool one per kind.
fn matching_placeholder(ed: &Editor, entry: &BufferEntry) -> Option<BufferId> {
    let path = recipe::recorded_file(&entry.data).filter(|_| entry.kind == FILE);
    let singleton = is_singleton(ed, &entry.kind);
    ed.buffers.iter().find_map(|(id, buffer)| {
        let saved = &buffer.ext.get::<Placeholder>()?.entry;
        let matches = match &path {
            Some(path) => saved.kind == FILE && recipe::recorded_file(&saved.data).as_ref() == Some(path),
            None if singleton => saved.kind == entry.kind,
            None => saved == entry,
        };
        matches.then_some(id)
    })
}

/// Only a new visit inherits the holder's properties. An alias may resolve to an edited live buffer.
pub(super) fn take_file_props(ed: &mut Editor, p: BufferId, b: BufferId) {
    if let Some(props) = ed.buffers.get(p).map(|holder| holder.props.clone())
        && let Some(buffer) = ed.buffers.get_mut(b)
    {
        buffer.props = props;
    }
}

/// A visit or recovery can open the file first. Its placeholders must share that buffer.
pub fn stand_in_file(ed: &mut Editor, b: BufferId, path: &Path) {
    for (p, data) in placeholders(ed, FILE) {
        if recipe::recorded_file(&data).is_some_and(|recorded| recorded == path) {
            take_file_props(ed, p, b);
            supersede(ed, p, b);
        }
    }
}

/// Keep the earlier buffer-list position. [`live`] still resolves the retired ID.
pub fn supersede(ed: &mut Editor, p: BufferId, b: BufferId) {
    if let Some(entry) = placeholder_entry(ed, p) {
        replace_placeholder(ed, p, b, &entry);
    }
}

fn replace_placeholder(ed: &mut Editor, p: BufferId, b: BufferId, entry: &BufferEntry) {
    if p == b || ed.buffers.get(b).is_none() {
        return;
    }
    let Some(holder) = placeholder_mut(ed, p) else {
        return;
    };
    // The recipe continues in its new buffer.
    holder.restoring = None;
    if let Some(buffer) = ed.buffers.get_mut(b).filter(|b| b.file.is_none()) {
        let recorded = recorded_props(entry);
        buffer.props.visibility = recorded.visibility.or(buffer.props.visibility);
        buffer.props.keep |= recorded.keep;
    }
    if let Some(waiting) = ed.ext.get_mut::<Waiting>() {
        waiting.0.remove(&p);
    }
    let mut views = Vec::new();
    for (id, v) in &mut ed.views {
        if v.made_for == Some(p) {
            v.made_for = Some(b);
        }
        if v.buffer == p {
            views.push(id);
        }
    }
    for view in views {
        let position = ed
            .buffers
            .get(p)
            .and_then(|holder| saved_position(holder, view))
            .cloned();
        if let Ok(shown) = ops::show(ed, view, b)
            && let Some(position) = position
        {
            config::restore_position(ed, shown, &position, ed.views[shown].role);
        }
    }
    jumps::text_arrived(ed, p, b);
    ed.buffers.take_place(b, p);
    crate::space::replace_buffer(ed, p, b);
    ed.ext.get_or_default::<Became>().0.insert(p, b);
    if matches!(entry.kind.as_str(), AGENT | TERMINAL)
        && let Some(buffer) = ed.buffers.get_mut(b)
    {
        buffer.ext.insert(RestoredProcess(p));
    }
    // Some recipes release the title before creating their panel.
    if ed.buffers.by_name(&entry.name) == Some(p)
        && (entry_path(entry).is_none()
            || entry
                .props
                .as_ref()
                .is_some_and(|props| props.automatic.is_some()))
    {
        ed.buffers.swap_titles(p, b);
    }
    ed.kill_buffer(p);
    take_recorded_name(ed, b, entry);
}

/// Without a saved title or base, a name outside the file's qualifiers can indicate a rename.
fn explicit_path_title<'a>(entry: &'a BufferEntry, path: &Path) -> Option<&'a str> {
    if let Some(title) = recipe::text_field(&entry.data, "buffer_title") {
        return Some(title);
    }
    if entry.kind == FILE && recipe::text_field(&entry.data, "base").is_none() {
        let base = name::file_name(path);
        if entry.name != base
            && name::without_suffix(&entry.name) != base
            && recorded_title(&entry.name) != base
        {
            return Some(&entry.name);
        }
    }
    None
}

fn entry_title(entry: &BufferEntry) -> Cow<'_, str> {
    if entry.props.as_ref().is_some_and(|p| p.automatic.is_some()) {
        return Cow::Borrowed(&entry.name);
    }
    if let Some(path) = entry_path(entry) {
        if let Some(title) = explicit_path_title(entry, path) {
            return Cow::Borrowed(title);
        }
        if entry.kind == FILE {
            return name::file_name(path);
        }
        if let Some(base) = recipe::text_field(&entry.data, "base") {
            return Cow::Borrowed(base);
        }
    }
    Cow::Borrowed(recorded_title(&entry.name))
}

fn recorded_title(name: &str) -> &str {
    name::without_suffix(name).trim_start_matches(' ')
}

fn recorded_props(entry: &BufferEntry) -> BufferProps {
    entry.props.as_ref().map_or_else(
        || match entry.kind.as_str() {
            FILE => BufferProps::new(Role::File, FILE),
            recipe::SCRATCH => BufferProps::new(Role::Scratch, recipe::SCRATCH),
            kind => BufferProps::new(Role::Tool, kind),
        },
        |props| props.props(),
    )
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    pub spaces: usize,
    pub tabs: usize,
    /// The buffers made or waiting as placeholders (not those that failed).
    pub buffers: usize,
    pub terminals: usize,
    pub agents: usize,
    pub failed: Vec<String>,
}

impl Outcome {
    pub fn message(&self) -> String {
        let spaces = if self.spaces > 1 {
            format!("{} spaces, ", self.spaces)
        } else {
            String::new()
        };
        let mut text = format!(
            "[ned] Restored {spaces}{} tab{}, {} buffer{}",
            self.tabs,
            plural(self.tabs),
            self.buffers,
            plural(self.buffers)
        );
        let mut kinds = Vec::new();
        if self.terminals > 0 {
            kinds.push(format!("{} terminal{}", self.terminals, plural(self.terminals)));
        }
        if self.agents > 0 {
            kinds.push(format!("{} agent{}", self.agents, plural(self.agents)));
        }
        if !kinds.is_empty() {
            text.push_str(&format!(" ({})", kinds.join(", ")));
        }
        if !self.failed.is_empty() {
            text.push_str(&format!("; not restored: {}", self.failed.join("; ")));
        }
        text
    }
}

/// Lua savers cannot run while the editor is borrowed, so match Lua buffers by title and kind.
fn live_match(ed: &Editor, entry: &BufferEntry) -> Option<BufferId> {
    if is_singleton(ed, &entry.kind) {
        return ed.singleton(&entry.kind);
    }
    let real = |b: &BufferId| ed.buffers.get(*b).is_some_and(|buffer| !is_placeholder(buffer));
    if entry.kind == FILE {
        return ed
            .buffers
            .visiting(&recipe::recorded_file(&entry.data)?)
            .filter(real);
    }
    let recipe = recipe::by_kind(ed, &entry.kind)?;
    let taken = ed.ext.get::<Taken>();
    let free = |b: BufferId| {
        taken
            .and_then(|t| t.0.get(&b))
            .is_none_or(|name| *name == entry.name)
    };
    let claimed = |b: BufferId| {
        real(&b) && free(b) && recipe::recipe_for(ed, b).is_some_and(|r| *r.kind == *entry.kind)
    };
    match &recipe.save {
        Saver::Rust(save) | Saver::WithFiles { current: save, .. } => {
            let data = &entry.data;
            // The resume argv identifies the agent kind and native session. Its title,
            // current task and working directory can all change during a session.
            let same = |live: Json| {
                if entry.kind == AGENT && data.get("argv").is_some_and(Json::is_array) {
                    live.get("argv") == data.get("argv")
                } else {
                    live == *data
                }
            };
            ed.buffers
                .iter()
                .filter(|&(b, _)| claimed(b) && save(ed, b).is_some_and(same))
                .min_by_key(|(_, buffer)| **buffer.name() != *entry.name)
                .map(|(b, _)| b)
        }
        Saver::Script(_) => ed
            .buffers
            .find(&recorded_props(entry).kind, &entry_title(entry))
            .filter(|&b| claimed(b)),
    }
}

/// User titles and session numbers are literal. Recompute automatic file and directory titles.
fn take_recorded_name(ed: &mut Editor, b: BufferId, entry: &BufferEntry) {
    if let Some(automatic) = entry.props.as_ref().and_then(|p| p.automatic.as_ref()) {
        let Some(buffer) = ed.buffers.get_mut(b) else {
            return;
        };
        if buffer
            .ext
            .get::<name::Automatic>()
            .is_some_and(|a| *a.name == **automatic)
            && **buffer.name() == *entry.name
        {
            return;
        }
        let derived = buffer.ext.remove::<DerivedName>().is_some();
        let stable = matches!(entry.kind.as_str(), TERMINAL | AGENT);
        buffer.ext.insert(name::Automatic {
            name: Arc::from(automatic.as_str()),
            derived,
            parent: entry_path(entry).map(|path| path.parent().unwrap_or(path).to_owned()),
        });
        let base = buffer.ext.remove::<name::NameBase>();
        if stable {
            ed.buffers.remember_session_name(b, Arc::from(automatic.as_str()));
        }
        if let Some(actual) = ed.buffers.give_name(b, &entry.name, true)
            && *actual != *entry.name
        {
            ed.message_literal(format!("‘{}’ is taken. Restored as {actual}", entry.name));
        }
        if let Some(base) = base {
            name::uniquify(&mut ed.buffers, &base.title);
        }
        return;
    }
    if let Some(path) = entry_path(entry) {
        if let Some(title) = explicit_path_title(entry, path) {
            ed.buffers.rename(b, title);
        }
        return;
    }
    let wanted = entry_title(entry);
    let Some(buffer) = ed.buffers.get(b) else {
        return;
    };
    let derived = buffer.ext.get::<DerivedName>().map(|d| Arc::clone(&d.0));
    if derived.as_deref() == Some(&*wanted) || **buffer.name() == *wanted {
        return;
    }
    // Removing the placeholder can free its suffix for a plain buffer.
    if ed.buffers.by_name(&wanted).is_none()
        || (derived.is_none() && name::without_suffix(buffer.name()) == wanted)
    {
        ed.buffers.rename(b, &wanted);
    }
}

fn release_title(ed: &mut Editor, placeholder: BufferId, entry: &BufferEntry) {
    if let Some(p) = placeholder_mut(ed, placeholder) {
        p.released = true;
    }
    ed.buffers
        .rename(placeholder, &format!("session: {}", entry.name));
}

/// The initial layout already matched live buffers. An identical run started later
/// owns a different buffer, so only the recipe may supply this placeholder's replacement.
async fn make_buffer(
    core: &AsyncCx,
    placeholder: BufferId,
    entry: &BufferEntry,
    cancel: &CancelToken,
) -> Result<BufferId, String> {
    let (recipe, singleton, opened) = core
        .read(|r| {
            let ed = r.editor();
            (
                recipe::by_kind(ed, &entry.kind),
                is_singleton(ed, &entry.kind),
                ed.singleton(&entry.kind),
            )
        })
        .map_err(|err| err.to_string())?;
    // A command can open a tool while this job waits for a restore slot.
    if let Some(id) = opened {
        return Ok(id);
    }
    let recipe = recipe.ok_or_else(|| format!("no recipe restores `{}` buffers", entry.kind))?;
    // Finish a shown panel's replacement after its recipe has set up the mode and drawn the rows.
    let release = singleton || matches!(recipe.save, Saver::Script(_));
    if release {
        core.update(|cx| release_title(cx.editor(), placeholder, entry))
            .map_err(|err| err.to_string())?;
    }
    let what = Restoring {
        placeholder,
        name: Arc::from(entry_title(entry)),
        automatic: entry
            .props
            .as_ref()
            .and_then(|p| p.automatic.as_deref())
            .map(Arc::from),
        data: entry.data.clone(),
        cancel: cancel.clone(),
    };
    // Check cancellation first so killing a placeholder during lookup cannot start a program.
    let recipe = (recipe.restore)(core.clone(), what);
    let b = match future::select(pin!(cancel.cancelled()), recipe).await {
        Either::Left(_) => return Err(STOPPED.to_owned()),
        Either::Right((made, _)) => made?,
    };
    let _ = core.update(|cx| {
        let ed = cx.editor();
        if entry.kind != FILE && !singleton {
            take(ed, b, entry);
        }
        if release && let Some(holder) = ed.buffers.get(placeholder) {
            let mut entry = entry.clone();
            refresh_props(holder, &mut entry);
            replace_placeholder(ed, placeholder, b, &entry);
        }
    });
    Ok(b)
}

fn entry_path(entry: &BufferEntry) -> Option<&Path> {
    let field = match entry.kind.as_str() {
        FILE => "path",
        DIR_LISTING => "dir",
        _ => return None,
    };
    recipe::text_field(&entry.data, field).map(Path::new)
}

/// Even failed placeholders share path qualifiers with live buffers.
fn name_placeholder(ed: &mut Editor, b: BufferId, entry: &BufferEntry) {
    if entry.props.as_ref().is_some_and(|p| p.automatic.is_some()) {
        take_recorded_name(ed, b, entry);
        return;
    }
    let title = entry_title(entry);
    if let Some(path) = entry_path(entry) {
        if explicit_path_title(entry, path).is_some() {
            ed.buffers.rename(b, &title);
        } else {
            ed.buffers.name_from_path(b, &title, path);
        }
    } else {
        ed.buffers.rename_derived(b, &title);
    }
}

fn restore_failure(ed: &Editor, buffer: BufferId, entry: &BufferEntry, why: &str) -> String {
    let retry =
        crate::keymap::describe::substitute_keys(ed, buffer, r"\[session.retry_restore] tries again.");
    format!("Could not restore {}: {why}\n{retry}\n", entry_title(entry))
}

/// File and tool commands can run before the recipe finishes, even on a remote host.
fn entry_dir(entry: &BufferEntry) -> Option<PathBuf> {
    use ned_platform::fs::ssh;
    let dir = match entry.kind.as_str() {
        FILE => crate::files::visit::visit_dir(&recipe::recorded_file(&entry.data)?),
        DIR_LISTING => recipe::recorded_listing(&entry.data)?.0,
        _ if entry.data.get("dir").is_some() => recipe::recorded_path(&entry.data, "dir")?,
        _ => ned_platform::path::typed(recipe::text_field(&entry.data, "cwd")?),
    };
    ssh::is_absolute(&dir).then(|| ssh::as_remote(&dir).into_owned())
}

fn buffer_for_entry(ed: &mut Editor, entry: &BufferEntry) -> BufferId {
    let from_restart = expecting_copies(ed);
    if let Some(b) = live_match(ed, entry).or_else(|| matching_placeholder(ed, entry)) {
        take(ed, b, entry);
        take_recorded_name(ed, b, entry);
        if let Some(buffer) = ed.buffers.get_mut(b) {
            if (is_placeholder(buffer) || inherits_directory(buffer))
                && let Some(dir) = entry_dir(entry)
            {
                buffer.dir = dir;
            }
            let Some(p) = buffer.ext.get_mut::<Placeholder>() else {
                return b;
            };
            p.entry = entry.clone();
            p.from_restart = from_restart;
            buffer.props = recorded_props(entry);
            if p.restoring.is_none() {
                p.failed = None;
                ed.ext.get_or_default::<Waiting>().0.insert(b);
            }
        }
        return b;
    }
    let text = format!(
        "This {} buffer comes back from the session when a window shows it.\n",
        entry.kind
    );
    let named = entry_title(entry);
    let b = ed.create_buffer(
        BufferSpec::new(&named, BufferKind::Special)
            .in_dir(entry_dir(entry).unwrap_or_default())
            .with_props(recorded_props(entry))
            .with_text(ned_text::Text::from(text.as_str()))
            .with_flags(BufferFlags::READ_ONLY | BufferFlags::NO_LINE_NUMBERS),
    );
    name_placeholder(ed, b, entry);
    // Leave membership to `restore_spaces` even if another space has focus.
    space::claim(ed, b);
    if let Some(buffer) = ed.buffers.get_mut(b) {
        // A popped tree can return to its section before the directory lookup finishes.
        if entry.kind == DIR_LISTING && matches!(recipe::recorded_listing(&entry.data), Some((_, true))) {
            buffer.ext.insert(crate::view::side::Section::Files);
        }
        buffer.ext.insert(Placeholder {
            entry: entry.clone(),
            from_restart,
            failed: None,
            restoring: None,
            released: false,
        });
    }
    ed.ext.get_or_default::<Waiting>().0.insert(b);
    b
}

fn resolved(ed: &Editor, layout: &WindowConfig, made: &HashMap<String, BufferId>) -> WindowConfig {
    let mut layout = layout.clone();
    layout.side_preferences.resolve_names(ed, made);
    for w in layout.windows_mut() {
        // In-memory sessions, too, can reuse a buffer ID from a previous editor.
        w.at = None;
        // A hidden space can outlive its file and another file can take the name.
        if let Some(buffer) = made.get(&w.buffer).and_then(|b| ed.buffers.get(*b))
            && w.file
                .as_deref()
                .is_none_or(|path| name::file_path(buffer) == Some(path))
        {
            w.name_buffer(buffer);
        }
    }
    layout
}

/// A restart that skipped saving the session supplies no tabs. Keep the existing ones.
fn lay_out(
    ed: &mut Editor,
    frame: FrameId,
    record: &FrameRecord,
    made: &HashMap<String, BufferId>,
) -> Result<usize, CmdError> {
    let count = |ed: &Editor| ed.frames.get(frame).map_or(0, |f| f.tabs.len());
    if record.tabs.is_empty() {
        return Ok(count(ed));
    }
    let want = record.tabs.len();
    while count(ed) > want {
        if tab::close_tab(ed, frame, count(ed) - 1).is_err() {
            break;
        }
    }
    while count(ed) < want {
        let shown = ed
            .focused_view(frame)
            .and_then(|v| ed.views.get(v))
            .map(|v| v.buffer)
            .ok_or_else(|| CmdError::user("The frame shows no buffer"))?;
        if let Some(f) = ed.frames.get_mut(frame) {
            f.current = f.tabs.len() - 1;
        }
        if tab::new_tab(ed, frame, None, shown).is_err() {
            break;
        }
    }
    for (i, recorded) in record.tabs.iter().enumerate() {
        let layout = resolved(ed, &recorded.layout, made);
        config::restore(ed, frame, i, &layout);
        set_jumps(ed, frame, i, &recorded.jumps, made);
        if let Some(t) = ed.frames.get_mut(frame).and_then(|f| f.tabs.get_mut(i)) {
            t.explicit_name = recorded.name.as_deref().map(Arc::from);
        }
    }
    let selected = record.selected_tab.min(count(ed).saturating_sub(1));
    let _ = tab::select_tab(ed, frame, selected);
    Ok(count(ed))
}

fn set_jumps(
    ed: &mut Editor,
    frame: FrameId,
    index: usize,
    jumps: &[JumpRecord],
    made: &HashMap<String, BufferId>,
) {
    if jumps.is_empty() || !opt(ed, SESSION_HISTORY, BufferId::default(), ViewId::default()) {
        return;
    }
    let Some(laid) = ed
        .frames
        .get(frame)
        .and_then(|f| f.tabs.get(index))
        .map(|tab| WindowConfig::of_tab(ed, tab))
    else {
        return;
    };
    let views: Vec<Option<ViewId>> = record::windows_in_order(&laid)
        .into_iter()
        .map(|w| w.view)
        .collect();
    // A window the restore could not make shifts every later one: no history beats a wrong one.
    if views.len() != jumps.len() {
        return;
    }
    let placed = |places: &[JumpPlace], current: ViewId| -> jumps::Places {
        places
            .iter()
            .filter_map(|JumpPlace(name, pos, lookup)| {
                let window = lookup.map(|i| views.get(i).copied().flatten().unwrap_or(current));
                Some((*made.get(name)?, *pos, window))
            })
            .collect()
    };
    for (&view, record) in views.iter().zip(jumps) {
        let Some(view) = view else {
            continue;
        };
        jumps::set_places(
            ed,
            view,
            &placed(&record.back, view),
            &placed(&record.forward, view),
        );
    }
}

/// Switch before creating buffers so they join the recorded space.
fn enter_recorded_space(ed: &mut Editor, frame: FrameId, record: &FrameRecord) {
    let Some(name) = record.space.as_deref() else {
        return;
    };
    let id = match space::named(ed, name) {
        Some(id) => Ok(id),
        None => space::create(ed, name),
    };
    if let Err(err) = id.and_then(|id| space::switch(ed, frame, id)) {
        tracing::warn!(target: "ned_core", %err, "the recorded space was not entered");
    }
}

/// Without space records, restored buffers join the space of the first frame restored.
fn restore_spaces(
    ed: &mut Editor,
    doc: &SessionDoc,
    restored: &[(FrameId, usize)],
    made: &HashMap<String, BufferId>,
) -> usize {
    let frame = restored.first().map(|(frame, _)| *frame);
    let made_by = |ed: &Editor, name: &str| made.get(name).copied().filter(|b| ed.buffers.get(*b).is_some());
    if doc.spaces.is_empty() {
        let id = frame.map_or_else(|| space::ids(ed)[0], |f| space::space_of(ed, f));
        for name in made.keys() {
            if let Some(b) = made_by(ed, name) {
                let _ = space::add_buffer(ed, id, b);
            }
        }
        return 0;
    }
    for recorded in &doc.spaces {
        let id = match space::named(ed, &recorded.name) {
            Some(id) => id,
            None => match space::create(ed, &recorded.name) {
                Ok(id) => id,
                Err(err) => {
                    tracing::warn!(target: "ned_core", %err, "a recorded space was not restored");
                    continue;
                }
            },
        };
        for name in &recorded.buffers {
            if let Some(b) = made_by(ed, name) {
                let _ = space::add_buffer(ed, id, b);
            }
        }
        let tabs: Vec<TabLayout> = recorded
            .tabs
            .iter()
            .map(|tab| TabLayout {
                id: None,
                name: tab.name.as_deref().map(Arc::from),
                used: 0,
                config: resolved(ed, &tab.layout, made),
                history: Vec::new(),
                forward: Vec::new(),
                last_popup: None,
            })
            .collect();
        let layout = (!tabs.is_empty()).then_some(Layout {
            tabs,
            current: recorded.selected_tab,
        });
        let _ = space::set_layout(ed, id, layout);
        let _ = space::set_worktree(ed, id, recorded.worktree.clone());
    }
    for (frame, record) in restored {
        let recorded = doc.frames[*record].space.as_deref();
        if let Some(id) = recorded.and_then(|name| space::named(ed, name)) {
            let _ = space::assign(ed, *frame, id);
        }
    }
    doc.spaces.len()
}

fn recorded_class(ed: &Editor, frame: FrameId) -> Option<Json> {
    let class = own_class(ed, frame)?;
    Some(recipe::value_to_json(&Value::Str(class)))
}

fn of_its_class(ed: &Editor, frame: Option<FrameId>, record: &FrameRecord) -> bool {
    record.options.get(FRAME_CLASS.name) == frame.and_then(|f| recorded_class(ed, f)).as_ref()
}

/// Match the startup window's class even if a drop-down terminal had focus.
/// Leave the focused record to open last. A manual restore reuses the selected window first.
fn record_of(
    ed: &Editor,
    frame: Option<FrameId>,
    doc: &SessionDoc,
    reopen: bool,
    startup: bool,
) -> Option<usize> {
    let records = &doc.frames;
    if !reopen {
        return records
            .iter()
            .enumerate()
            .filter(|(_, record)| !record.options.contains_key(FRAME_CLASS.name))
            .min_by_key(|(index, record)| (record.parked, startup.then_some(std::cmp::Reverse(*index))))
            .map(|(index, _)| index);
    }
    if frame.is_some_and(|f| windowless(ed, f)) {
        let display = server::display_missing(ed).is_none();
        let last = records.len().checked_sub(1).filter(|_| display);
        if let Some(index) = records.iter().position(|record| record.parked).or(last) {
            return Some(index);
        }
    }
    let of_class = |record: &FrameRecord| of_its_class(ed, frame, record);
    records
        .iter()
        .rposition(|record| of_class(record) && !record.parked)
        .or_else(|| records.iter().position(of_class))
        .or((!records.is_empty()).then_some(0))
}

fn windowless(ed: &Editor, frame: FrameId) -> bool {
    server::frontend_of(ed, frame).is_none()
}

/// Only a frame without a window can adopt a different class. Otherwise the
/// main window could inherit a drop-down terminal's opacity.
fn take_frame_options(cx: &mut Cx<'_>, frame: FrameId, record: &FrameRecord, any_class: bool) {
    if !any_class && !of_its_class(cx.editor(), Some(frame), record) {
        return;
    }
    let scope = OptScope::Frame(frame);
    for (name, json) in &record.options {
        let Some(option) = cx.editor().reg.options.id(name) else {
            continue;
        };
        let request = SetRequest {
            option,
            scope: scope.clone(),
            value: Some(recipe::value_from_json(json)),
            source: Source::Session,
        };
        if let Err(err) = store::set_now(cx, request) {
            tracing::warn!(target: "ned_core", %err, "a frame's recorded option was not restored");
        }
    }
}

/// A manual restore reuses the windows present when it began. A client arriving
/// meanwhile keeps its window. On restart a matching client stands in for the record.
fn reopen_frame(
    cx: &mut Cx<'_>,
    record: &FrameRecord,
    made: &HashMap<String, BufferId>,
    known: &[(FrameId, usize)],
    targets: Option<&[FrameId]>,
) -> Result<Option<(FrameId, Option<usize>)>, CmdError> {
    let ed = cx.editor();
    let available = |f: &FrameId| !known.iter().any(|(id, _)| id == f) && of_its_class(ed, Some(*f), record);
    let existing = match targets {
        Some(frames) => frames
            .iter()
            .copied()
            .filter(|f| ed.frames.contains_key(*f))
            .find(available),
        None => {
            if !record.parked
                && let Some(client) = server::attached(ed).into_iter().find(available)
            {
                return Ok(Some((client, None)));
            }
            None
        }
    };
    // An ordinary restore follows the current workspace's window state, even if
    // the saved workspace was captured while waiting for its first client.
    let defer = server::parked(ed).is_some_and(|parked| match targets {
        Some(_) => known.first().is_some_and(|&(frame, _)| frame == parked),
        None => record.parked,
    });
    let frame = if let Some(frame) = existing {
        frame
    } else if defer {
        server::defer_frame(ed)
    } else {
        match server::open_new_frame(cx, Frontend::Gui, None) {
            Ok(frame) => frame,
            Err(err) => {
                tracing::warn!(target: "ned_core", %err, "a recorded frame was not opened again");
                return Ok(None);
            }
        }
    };
    take_frame_options(cx, frame, record, true);
    enter_recorded_space(cx.editor(), frame, record);
    let tabs = lay_out(cx.editor(), frame, record, made)?;
    if targets.is_none() && record.parked && !defer {
        server::park(cx, frame);
    }
    Ok(Some((frame, Some(tabs))))
}

/// Recheck the choice because a client may have taken the parked frame.
fn restore_into(
    cx: &mut Cx<'_>,
    frame: FrameId,
    doc: &SessionDoc,
    chosen: usize,
    reopen: bool,
    made: &HashMap<String, BufferId>,
) -> Result<(usize, usize), CmdError> {
    let ed = cx.editor();
    if !ed.frames.contains_key(frame) {
        return Err(CmdError::user("No frame to restore the session in"));
    }
    let index = if reopen {
        record_of(ed, Some(frame), doc, true, true).unwrap_or(chosen)
    } else {
        chosen
    };
    if index != chosen {
        enter_recorded_space(ed, frame, &doc.frames[index]);
    }
    let record = &doc.frames[index];
    let tabs = lay_out(ed, frame, record, made)?;
    let unshown = reopen && windowless(cx.editor(), frame);
    take_frame_options(cx, frame, record, unshown);
    // A daemon's startup frame gets its window now, before the others model their size on it.
    if unshown && !record.parked && server::display_missing(cx.editor()).is_none() {
        server::attach(cx, frame, Frontend::Gui);
    }
    Ok((index, tabs))
}

/// Resolve pop-in targets only after the restored layouts have their new window handles.
fn restore_origin(
    ed: &Editor,
    frame: FrameId,
    record: &super::doc::RecordedOrigin,
    made: &HashMap<String, BufferId>,
    in_this_process: bool,
    known: &[(FrameId, usize)],
    restored: &[(FrameId, usize)],
) -> crate::view::pop::PopOrigin<FrameId, ViewId> {
    let origin = &record.origin;
    let saved = origin.frame;
    let mapped = saved
        .and_then(|f| f.index)
        .and_then(|index| known.iter().find(|(_, i)| *i == index));
    let same_run = in_this_process && record.run == super::doc::recording_run();
    let dest = mapped.map(|(id, _)| *id).or_else(|| {
        let id = FrameId::from_wire(saved?.handle)?;
        (same_run && id != frame && ed.frames.contains_key(id)).then_some(id)
    });
    let buffer = |name: &String| made.get(name).copied();
    origin.remap(dest, buffer, |window| {
        if mapped.is_some_and(|entry| restored.contains(entry)) {
            let (tab, index) = window.index;
            ed.frames.get(dest?)?.tabs.get(tab)?.windows().get(index).copied()
        } else {
            let view = ViewId::from_wire(window.handle)?;
            (same_run && ops::locate(ed, view)?.frame == dest?).then_some(view)
        }
    })
}

/// Keep every name for layouts and jumps. Only the first record of a singleton supplies its state
/// and its place in the buffer order.
fn restore_buffers<'a>(
    ed: &mut Editor,
    recorded: &'a [BufferEntry],
) -> (HashMap<String, BufferId>, Vec<&'a BufferEntry>) {
    let mut made = HashMap::with_capacity(recorded.len());
    let mut tools = HashMap::new();
    let mut entries = Vec::with_capacity(recorded.len());
    for entry in recorded {
        let kind = entry.kind.as_str();
        let id = if let Some(&id) = tools.get(kind) {
            id
        } else {
            let id = buffer_for_entry(ed, entry);
            if is_singleton(ed, kind) {
                tools.insert(kind, id);
            }
            entries.push(entry);
            id
        };
        made.insert(entry.name.clone(), id);
    }
    (made, entries)
}

fn names_history(doc: &SessionDoc) -> bool {
    doc.buffers
        .iter()
        .any(|b| recipe::text_field(&b.data, "scrollback").is_some())
}

pub async fn restore(core: &AsyncCx, doc: &SessionDoc) -> Result<Outcome, CmdError> {
    let guard = record::pause(core)?;
    restore_paused(core, doc, guard, false).await
}

pub async fn restore_at_start(core: &AsyncCx, doc: &SessionDoc) -> Result<Outcome, CmdError> {
    let guard = core.update(record::pause_now)?;
    restore_paused(core, doc, guard, true).await
}

async fn restore_paused(
    core: &AsyncCx,
    doc: &SessionDoc,
    _paused: record::Paused,
    startup: bool,
) -> Result<Outcome, CmdError> {
    // Take the manual restore's targets before loading histories can let clients in.
    let (frame, index, reopen, targets) = core.update(|cx| {
        let ed = cx.editor();
        let reopen = ed.ext.remove::<ReopenFrames>().is_some();
        let into = ed
            .ext
            .get::<StartupFrame>()
            .filter(|_| startup)
            .map(|start| start.frame);
        let frame = into
            .or_else(|| {
                if reopen {
                    ed.focused_frame()
                } else {
                    server::main_frame(ed).or_else(|| server::parked(ed))
                }
            })
            .filter(|frame| ed.frames.contains_key(*frame));
        let targets = (!reopen).then(|| {
            ed.frames
                .keys()
                .filter(|f| !startup && server::recorded(ed, *f) && own_class(ed, *f).is_none())
                .collect::<Vec<_>>()
        });
        (frame, record_of(ed, frame, doc, reopen, startup), reopen, targets)
    })?;
    let index = index.ok_or_else(|| CmdError::user("The session has no windows"))?;
    let frame = frame.ok_or_else(|| CmdError::user("No frame to restore the session in"))?;
    if names_history(doc) {
        if !startup && !core.read(|r| record::started(r.editor()))? {
            // Starting the recorder can itself run a startup restore.
            Box::pin(record::start(core)).await;
        }
        if core.read(|r| record::is_guest(r.editor()))? {
            record::protect_restored_histories(core).await?;
        }
    }
    if core.read(|r| r.editor().ending() || !r.editor().frames.contains_key(frame))? {
        return Err(CmdError::Cancelled);
    }
    let (mut made, entries) = core.update(|cx| {
        let ed = cx.editor();
        prune_replacements(ed);
        ed.ext.insert(Taken::default());
        enter_recorded_space(ed, frame, &doc.frames[index]);
        restore_buffers(ed, &doc.buffers)
    })?;
    let mut outcome = Outcome::default();
    let order: Vec<BufferId> = entries
        .iter()
        .filter_map(|entry| made.get(&entry.name).copied())
        .collect();
    core.update(|cx| cx.editor().buffers.order_as(&order))?;
    // Serve queued client requests first so those clients keep their frames.
    core.services().core.frame_requests_served().await;
    let (index, tabs) = core.update(|cx| {
        let ed = cx.editor();
        if ed.ending() {
            return Err(CmdError::Cancelled);
        }
        // A client visit may have replaced a placeholder before the layout and spaces take it.
        for id in made.values_mut() {
            if let Some(now) = live(ed, *id) {
                *id = now;
            }
        }
        restore_into(cx, frame, doc, index, reopen, &made)
    })??;
    outcome.tabs = tabs;
    let mut restored = vec![(frame, index)];
    let mut known = restored.clone();
    if doc.frames.len() > 1 {
        // A normal startup skips custom classes, even if one had focus.
        let mut others: Vec<_> = (0..doc.frames.len())
            .filter(|&i| i != index && (reopen || !doc.frames[i].options.contains_key(FRAME_CLASS.name)))
            .collect();
        if index != 0 && !others.is_empty() {
            others.rotate_left(1);
        }
        for i in others {
            let reopened =
                core.update(|cx| reopen_frame(cx, &doc.frames[i], &made, &known, targets.as_deref()))??;
            if let Some((other, tabs)) = reopened {
                known.push((other, i));
                if let Some(tabs) = tabs {
                    restored.push((other, i));
                    outcome.tabs += tabs;
                }
            }
        }
        core.update(|cx| {
            let ed = cx.editor();
            if let Some(&(focused, _)) = restored.iter().min_by_key(|(_, i)| *i) {
                if startup && let Some(input) = ed.ext.get_mut::<StartupInput>() {
                    input.destination = Some(focused);
                }
                if !server::native_windows(ed) {
                    server::focus_frame(ed, focused);
                } else if startup && focused == frame && restored.len() > 1 {
                    // The startup window can be the only one of its class.
                    server::raise(ed, focused);
                }
            }
        })?;
    }
    outcome.spaces = core.update(|cx| {
        let ed = cx.editor();
        restored.retain(|(frame, _)| ed.frames.contains_key(*frame));
        known.retain(|(frame, _)| ed.frames.contains_key(*frame));
        for &(frame, index) in &restored {
            ed.frames[frame].pop_origin = doc.frames[index].pop_origin.as_ref().map(|record| {
                Box::new(restore_origin(
                    ed,
                    frame,
                    record,
                    &made,
                    !reopen && doc.pid == std::process::id(),
                    &known,
                    &restored,
                ))
            });
        }
        let spaces = restore_spaces(ed, doc, &restored, &made);
        // A shown space's layout duplicates a frame already counted above.
        for record in &doc.spaces {
            if let Some(id) = space::named(ed, &record.name)
                && space::frames_showing(ed, id).is_empty()
            {
                outcome.tabs += record.tabs.len();
            }
        }
        spaces
    })?;
    let jobs = core.update(|cx| {
        let mut buffers = shown_buffers(cx.editor());
        buffers.extend(
            entries
                .iter()
                .filter(|e| e.kind == recipe::SCRATCH)
                .map(|e| made[&e.name]),
        );
        let jobs = claim(cx, buffers);
        if startup {
            layout_ready(cx);
        }
        jobs
    })?;
    // A window already showing real text may be waiting for its colours. A missing file starts
    // its own highlight hold only when its read lands, so a slow read never holds a ready split.
    let held = core.update(barrier::hold_first_frame)?;
    futures_util::join!(
        barrier::release_first_frame(core, held, None),
        load_placeholders(core, jobs)
    );
    core.read(|r| {
        let ed = r.editor();
        for entry in entries {
            let id = made[&entry.name];
            let Some(b) = live(ed, id).and_then(|id| ed.buffers.get(id)) else {
                continue;
            };
            if let Some(why) = b.ext.get::<Placeholder>().and_then(|p| p.failed.as_ref()) {
                outcome.failed.push(format!("{}: {why}", entry.name));
                continue;
            }
            outcome.buffers += 1;
            match entry.kind.as_str() {
                TERMINAL => outcome.terminals += 1,
                AGENT => outcome.agents += 1,
                _ => {}
            }
        }
    })?;
    let args = vec![
        Value::Int(i64::try_from(outcome.tabs).unwrap_or(i64::MAX)),
        Value::Int(i64::try_from(outcome.buffers).unwrap_or(i64::MAX)),
    ];
    core.update(|cx| {
        cx.emit(EventKind::Feature(Arc::from(RESTORED_EVENT)), None, args);
        materialize_shown(cx);
    })?;
    Ok(outcome)
}

fn shown_buffers(ed: &Editor) -> Vec<BufferId> {
    ops::visible_windows(ed)
        .into_iter()
        .filter_map(|view| ed.views.get(view).map(|v| v.buffer))
        .collect()
}

fn holder_text(cx: &mut Cx<'_>, buffer: BufferId, text: &str) {
    let ed = cx.editor();
    ed.flush(buffer);
    let Some(len) = ed.buffers.get(buffer).map(|b| b.text().len()) else {
        return;
    };
    if let Err(err) = cx
        .edit_with(buffer, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
        .and_then(|mut tx| tx.replace(0..len, text))
    {
        cx.editor()
            .report_error("session", &CmdError::user(err.to_string()));
    }
    cx.editor().flush(buffer);
}

const STOPPED: &str = "stopped";

/// Dropping an unfinished job must wake waiters and leave the placeholder available for retry.
struct RestoreJob {
    core: AsyncCx,
    buffer: BufferId,
    entry: BufferEntry,
    underway: Underway,
}

impl Drop for RestoreJob {
    fn drop(&mut self) {
        let b = self.buffer;
        let done = &self.underway.done;
        if self.core.update(|cx| finish_job(cx, b, done)).is_err() {
            let done = Arc::clone(done);
            self.core
                .services()
                .core
                .apply("session.restore", move |cx| finish_job(cx, b, &done));
        }
    }
}

fn finish_job(cx: &mut Cx<'_>, b: BufferId, done: &Arc<Notify>) {
    if let Some(now) = placeholder_mut(cx.editor(), b).and_then(|holder| holder.restoring.as_ref())
        && Arc::ptr_eq(&now.done, done)
    {
        now.stop.cancel();
        not_made(cx, b, None);
    }
    done.notify_waiters();
}

pub(crate) fn stop(buffer: &Buffer) {
    if let Some(underway) = buffer.ext.get::<Placeholder>().and_then(|p| p.restoring.as_ref()) {
        underway.stop.cancel();
        underway.done.notify_waiters();
    }
}

/// Claim each placeholder once, even if several windows or a send need it.
fn claim(cx: &mut Cx<'_>, buffers: Vec<BufferId>) -> Vec<RestoreJob> {
    if cx.editor().ending() {
        return Vec::new();
    }
    let quit = Arc::clone(&cx.services().interrupt.quit);
    let mut jobs = Vec::new();
    for b in buffers {
        let ed = cx.editor();
        if !ed.ext.get_mut::<Waiting>().is_some_and(|w| w.0.remove(&b)) {
            continue;
        }
        let Some(entry) = placeholder_entry(ed, b) else {
            continue;
        };
        let Some(p) = placeholder_mut(ed, b) else {
            continue;
        };
        p.entry = entry.clone();
        let underway = Underway {
            done: Arc::new(Notify::new()),
            stop: CancelToken::quit_scoped(&quit),
        };
        p.restoring = Some(underway.clone());
        p.failed = None;
        modeline::set_running_process(ed, b, vec![Span::new("Restoring", &[])]);
        holder_text(cx, b, "");
        jobs.push(RestoreJob {
            core: cx.core(),
            buffer: b,
            entry,
            underway,
        });
    }
    jobs
}

async fn load_placeholders(core: &AsyncCx, jobs: Vec<RestoreJob>) {
    let Some(first) = jobs.first() else {
        return;
    };
    let Ok((slots, notice)) = core.update(|cx| {
        let ed = cx.editor();
        let what = if jobs.len() == 1 {
            first.entry.name.as_str()
        } else {
            "session buffers"
        };
        (
            ed.ext.get_or_default::<RecipeSlots>().0.clone(),
            LoadNotices::show(ed, what),
        )
    }) else {
        return;
    };
    let _notice = ShowingLoads(core, notice);
    stream::iter(jobs)
        .for_each_concurrent(MAX_RESTORES, |job| restore_one(core, job, &slots))
        .await;
}

struct ShowingLoads<'a>(&'a AsyncCx, u64);

impl Drop for ShowingLoads<'_> {
    fn drop(&mut self) {
        let id = self.1;
        let clear = move |cx: &mut Cx<'_>| LoadNotices::end(cx.editor(), id);
        if self.0.update(clear).is_err() {
            self.0.services().core.apply("session.restore", clear);
        }
    }
}

/// Show the stop key only while it would reach the load ahead of other waiting requests.
#[derive(Default)]
struct LoadNotices {
    last: u64,
    shown: Vec<LoadNotice>,
}

struct LoadNotice {
    id: u64,
    what: String,
    text: Arc<str>,
}

impl LoadNotices {
    fn text(ed: &Editor, what: &str) -> Arc<str> {
        if ed.focused_frame().is_some_and(|frame| waits::reaches(ed, frame)) {
            return format!("Restoring {what}…").into();
        }
        let quit = crate::keymap::describe::KeyNames::here(ed).key("keyboard.quit_dwim");
        format!("Restoring {what}…  {quit} to stop").into()
    }

    fn show(ed: &mut Editor, what: &str) -> u64 {
        let text = Self::text(ed, what);
        ed.message_literal(Arc::clone(&text));
        let notices = ed.ext.get_or_default::<Self>();
        notices.last += 1;
        let id = notices.last;
        notices.shown.push(LoadNotice {
            id,
            what: what.to_owned(),
            text,
        });
        id
    }

    fn end(ed: &mut Editor, id: u64) {
        let Some(notices) = ed.ext.get_mut::<Self>() else {
            return;
        };
        if let Some(at) = notices.shown.iter().position(|n| n.id == id) {
            let ended = notices.shown.remove(at);
            ed.clear_echo_if(&ended.text);
        }
    }
}

pub(crate) fn waits_changed(ed: &mut Editor) {
    let Some(mut notices) = ed.ext.remove::<LoadNotices>() else {
        return;
    };
    for notice in &mut notices.shown {
        let text = LoadNotices::text(ed, &notice.what);
        if text != notice.text {
            ed.replace_echo(&notice.text, &text);
            notice.text = text;
        }
    }
    ed.ext.insert(notices);
}

async fn restore_one(core: &AsyncCx, job: RestoreJob, slots: &Semaphore) {
    let (b, stop) = (job.buffer, &job.underway.stop);
    let made = match cancellable(stop, slots.acquire()).await {
        Ok(Ok(_permit)) if !stop.is_cancelled() => make_buffer(core, b, &job.entry, stop).await,
        _ => Err(STOPPED.to_owned()),
    };
    match made {
        Ok(real) => {
            let held = core.update(|cx| {
                let ed = cx.editor();
                supersede(ed, b, real);
                shown_buffers(ed)
                    .contains(&real)
                    .then(|| barrier::hold_first_frame(cx))
            });
            if let Ok(Some(held)) = held {
                barrier::release_first_frame(core, held, Some(vec![real])).await;
            }
        }
        Err(why) => {
            let _ = core.update(|cx| not_made(cx, b, Some(why)));
        }
    }
}

/// Keep the placeholder for retry. A dropped task has no error to echo.
fn not_made(cx: &mut Cx<'_>, b: BufferId, error: Option<String>) {
    if cx.editor().ending() {
        return;
    }
    if let Some(holder) = placeholder_mut(cx.editor(), b)
        && std::mem::take(&mut holder.released)
    {
        let entry = holder.entry.clone();
        name_placeholder(cx.editor(), b, &entry);
    }
    let Some(entry) = placeholder_entry(cx.editor(), b) else {
        return;
    };
    if let Some(why) = &error {
        cx.editor()
            .message_literal(format!("[ned] {} could not be restored: {why}", entry.name));
    }
    let why = error.unwrap_or_else(|| STOPPED.to_owned());
    let text = restore_failure(cx.editor(), b, &entry, &why);
    holder_text(cx, b, &text);
    let ed = cx.editor();
    modeline::set_process(ed, b, Vec::new());
    if let Some(holder) = placeholder_mut(ed, b) {
        holder.failed = Some(why);
        holder.restoring = None;
    }
}

fn materialize_shown(cx: &mut Cx<'_>) {
    let ed = cx.editor();
    let Some(waiting) = ed.ext.get_mut::<Waiting>() else {
        return;
    };
    waiting.0.retain(|b| ed.buffers.get(*b).is_some());
    if waiting.0.is_empty() {
        return;
    }
    let buffers = shown_buffers(ed);
    start_restores(cx, buffers);
}

/// Without a display no window can trigger lazy loads. Start them after recovery
/// so a slow mount cannot delay unsaved text. SSH may need a prompt and stays lazy.
pub fn load_parked_files(cx: &mut Cx<'_>) {
    let ed = cx.editor();
    if server::display_missing(ed).is_none() {
        return;
    }
    let buffers = holders_of_kind(ed, FILE)
        .filter(|(_, p)| p.from_restart)
        .filter_map(|(id, p)| {
            let path = recipe::recorded_file(&p.entry.data)?;
            (!ned_platform::fs::ssh::is_remote(&path)).then_some(id)
        })
        .collect();
    start_restores(cx, buffers);
}

fn start_restores(cx: &mut Cx<'_>, buffers: Vec<BufferId>) {
    let jobs = claim(cx, buffers);
    if !jobs.is_empty() {
        cx.spawn(TaskScope::Detached, "session.placeholder", move |core| {
            Box::pin(async move { load_placeholders(&core, jobs).await })
        });
    }
}

fn begin_materialization(cx: &mut Cx<'_>, b: BufferId) -> Option<Arc<Notify>> {
    start_restores(cx, vec![b]);
    cx.editor()
        .buffers
        .get(b)?
        .ext
        .get::<Placeholder>()?
        .restoring
        .as_ref()
        .map(|underway| Arc::clone(&underway.done))
}

/// Load a saved buffer by ID without selecting it.
pub async fn materialize(core: &AsyncCx, b: BufferId) -> Result<BufferId, CmdError> {
    if let Some(done) = core.update(|cx| begin_materialization(cx, b))? {
        done.notified().await;
    }
    core.read(|r| {
        let ed = r.editor();
        let id = live(ed, b).ok_or_else(|| CmdError::user("The buffer is gone"))?;
        if let Some(why) = ed
            .buffers
            .get(id)
            .and_then(|b| b.ext.get::<Placeholder>())
            .and_then(|p| p.failed.as_ref())
        {
            return Err(CmdError::user(why.clone()));
        }
        Ok(id)
    })?
}

impl Restoring {
    pub(super) fn is_restart(&self, ed: &Editor) -> bool {
        ed.buffers
            .get(self.placeholder)
            .and_then(|b| b.ext.get::<Placeholder>())
            .is_some_and(|p| p.from_restart)
    }

    /// A reused buffer can already have a different prefix. Move only this placeholder's
    /// saved positions, leaving any other windows waiting for the buffer's text alone.
    pub fn rebase_tail(&self, ed: &mut Editor, old: (Pos, u32), new: (Pos, u32)) {
        if let Some(saved) = ed
            .buffers
            .get_mut(self.placeholder)
            .and_then(|b| b.ext.get_mut::<SavedPositions>())
        {
            for window in saved.0.values_mut() {
                move_tail(window, old, new);
            }
        }
    }

    /// A terminal must own its current title before its first session event.
    pub fn take_terminal_name(&self, ed: &mut Editor, buffer: BufferId) {
        supersede(ed, self.placeholder, buffer);
    }
}

fn retry_restore(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let done = core
            .update(|cx| {
                let ed = cx.editor();
                ed.buffers.get(inv.buffer).filter(|b| failed_placeholder(b))?;
                ed.ext.get_or_default::<Waiting>().0.insert(inv.buffer);
                begin_materialization(cx, inv.buffer)
            })?
            .ok_or_else(|| CmdError::user("This buffer has no failed restore to retry"))?;
        done.notified().await;
        Ok(())
    })
}

fn on_shown(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    materialize_shown(cx);
    Ok(Value::Nil)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PreviousRun {
    pub crashed: bool,
    pub other_running: bool,
    /// The process of the run that ended; `0` when unknown.
    pub pid: u32,
}

#[derive(Default)]
pub struct StartupRestore(pub Vec<String>);

static ANNOUNCED: OnceLock<PreviousRun> = OnceLock::new();

pub fn announce_previous_run(run: PreviousRun) {
    let _ = ANNOUNCED.set(run);
}

/// A reused PID can suppress startup restore and history cleanup after a crash.
fn of_running_instance(previous: &SessionDoc) -> bool {
    !previous.clean
        && previous.pid != 0
        && previous.pid != std::process::id()
        && ned_platform::ipc::process_alive(previous.pid)
}

/// A recycled PID cannot overrule the startup lock. A different run's marker leaves the clean flag
/// to decide whether the run that recorded this session crashed.
fn verdict(run: Option<PreviousRun>, previous: &SessionDoc) -> PreviousRun {
    if let Some(run) = run
        && (run.other_running || previous.pid == 0 || run.pid == previous.pid)
    {
        return run;
    }
    let other_running = run.is_none() && of_running_instance(previous);
    PreviousRun {
        crashed: !previous.clean && !other_running,
        other_running,
        pid: previous.pid,
    }
}

pub(super) fn previous_run(previous: &SessionDoc) -> PreviousRun {
    verdict(ANNOUNCED.get().copied(), previous)
}

/// Another instance may still be using this directory's terminal histories.
pub fn other_running(previous: &SessionDoc) -> bool {
    previous_run(previous).other_running
}

/// Even `always` skips automatic restore while another instance owns the session.
pub(super) async fn at_startup(core: &AsyncCx, previous: &SessionDoc, run: PreviousRun) {
    // A restart chooses its session after startup.idle. It may carry a newer one than the store.
    let skip = core.read(|r| {
        let ed = r.editor();
        let visited = ed
            .ext
            .get::<StartupFiles>()
            .is_some_and(|files| files.0.is_none());
        visited || ed.ext.get::<ReopenFrames>().is_some()
    });
    if skip.unwrap_or(true) {
        return;
    }
    if run.other_running {
        let who = match previous.pid {
            0 => "Another ned".to_owned(),
            pid => format!("Another ned (pid {pid})"),
        };
        let _ = core.update(|cx| {
            cx.editor().message(format!(
                "[ned] {who} records the session; \\[session.restore] brings it here too"
            ));
        });
        return;
    }
    let policy = core.read(|r| startup_policy(r.editor())).unwrap_or_default();
    let wanted = match policy.as_ref() {
        "always" => true,
        "after_crash" => run.crashed,
        _ => false,
    };
    if wanted {
        let said = match restore_at_start(core, previous).await {
            Ok(outcome) => {
                let message = outcome.message();
                let _ = core.update(|cx| cx.editor().ext.insert(StartupRestore(outcome.failed)));
                message
            }
            Err(err) => {
                let message = format!("[ned] The session was not restored: {err}");
                let _ = core.update(|cx| cx.editor().ext.insert(StartupRestore(vec![err.to_string()])));
                message
            }
        };
        let _ = core.update(|cx| cx.editor().message(said));
    } else if run.crashed {
        let _ = core.update(|cx| {
            cx.editor().message(
                "[ned] The previous session ended unexpectedly; \\[session.restore] to bring it back",
            );
        });
    }
}

fn restore_last(core: AsyncCx, _inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let doc = record::restorable(&core)
            .await?
            .ok_or_else(|| CmdError::user("No session to restore"))?;
        let outcome = restore(&core, &doc).await?;
        core.update(|cx| cx.editor().message(outcome.message()))?;
        Ok(())
    })
}

fn snapshot_label(ms: u64, path: &Path) -> String {
    let at = UNIX_EPOCH + Duration::from_millis(ms);
    let when = ned_platform::time::local().map_or_else(
        || format!("{}", ms / 1000),
        |zone| ned_platform::time::current_time_string(zone, at),
    );
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    format!("{when}  ({name})")
}

fn restore_snapshot(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        // The local zone may read a file: off the core.
        core.services()
            .cpu
            .run(Prio::Io, CancelToken::never(), |_| {
                ned_platform::time::load_local();
            })
            .await?;
        let choices: Vec<_> = record::snapshot_list(&core)
            .await
            .map_err(|e| CmdError::user(e.to_string()))?
            .into_iter()
            .map(|file| (snapshot_label(file.at, &file.path), file))
            .collect();
        let first = choices
            .first()
            .map(|(label, _)| label.clone())
            .ok_or_else(|| CmdError::user("No session snapshots"))?;
        let spec = ArgSpec::Choose {
            prompt: Arc::from("Restore snapshot: "),
            source: SourceSpec::Static(choices.iter().map(|(l, _)| Arc::from(l.as_str())).collect()),
        };
        let ArgValue::Text(chosen) = ask_with_default(&core, Asker::of(&inv), &spec, &first).await? else {
            return Ok(());
        };
        let chosen = if chosen.is_empty() {
            Arc::from(first.as_str())
        } else {
            chosen
        };
        let file = choices
            .into_iter()
            .find(|(label, _)| **label == *chosen)
            .map(|(_, file)| file)
            .ok_or_else(|| CmdError::user(format!("No snapshot {chosen}")))?;
        let doc = file.read(&core).await?;
        let outcome = restore(&core, &doc).await?;
        core.update(|cx| cx.editor().message(outcome.message()))?;
        Ok(())
    })
}

fn save(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        record::save_now(&core, Some(&inv.cancel)).await?;
        Ok(())
    })
}

const COMMANDS: [(&str, &str); 4] = [
    (
        "session.restore",
        "Restore the last session: its tabs, windows and buffers (buffers no window shows come back when \
         shown).",
    ),
    (
        "session.restore_snapshot",
        "Pick one of the session snapshots (newest first; one each 15 minutes of changes, 48 kept) and \
         restore it.",
    ),
    (
        "session.retry_restore",
        "Retry restoring the file or tool in a failed session placeholder.",
    ),
    (
        "session.save",
        "Record the session now. ned also records it 2 s after the last workspace change and at exit.",
    ),
];

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let handlers = [
        Handler::Async(restore_last),
        Handler::Async(restore_snapshot),
        Handler::Async(retry_restore),
        Handler::Async(save),
    ];
    for ((name, doc), handler) in COMMANDS.into_iter().zip(handlers) {
        reg.command(CommandDef::anywhere(name, doc, handler))?;
    }
    let unit = reg.unit();
    for kind in [EventKind::CommandPost, EventKind::LayoutChanged] {
        reg.on(Subscription {
            id: SubId::default(),
            kind,
            priority: 0,
            scope: Scope::Global,
            once: false,
            is_async: false,
            callback: Callback::Rust(Rc::new(on_shown)),
            owner: unit,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_startup_marker_decides_how_the_last_run_ended() {
        let unclean = SessionDoc::default();
        let clean = SessionDoc {
            clean: true,
            ..SessionDoc::default()
        };
        let crashed = PreviousRun {
            crashed: true,
            ..PreviousRun::default()
        };
        assert_eq!(
            verdict(None, &unclean),
            crashed,
            "without a marker, an unclean session"
        );
        assert_eq!(verdict(None, &clean), PreviousRun::default());
        assert_eq!(
            verdict(Some(crashed), &clean),
            crashed,
            "the marker's word counts"
        );
        let other = PreviousRun {
            other_running: true,
            ..PreviousRun::default()
        };
        assert_eq!(
            verdict(Some(other), &unclean),
            other,
            "another ned's session is no crash"
        );
    }

    #[test]
    fn a_session_of_an_instance_beside_the_markers_speaks_for_itself() {
        let marker = |crashed| {
            Some(PreviousRun {
                crashed,
                other_running: false,
                pid: 1,
            })
        };
        // No process has this id on any platform.
        let left = |clean| SessionDoc {
            clean,
            pid: u32::MAX,
            ..SessionDoc::default()
        };
        assert!(
            verdict(marker(false), &left(false)).crashed,
            "the marker's owner ended cleanly, the session's did not"
        );
        assert!(
            !verdict(marker(true), &left(true)).crashed,
            "and the other way round"
        );
        let own = SessionDoc {
            pid: 1,
            ..left(false)
        };
        assert!(!verdict(marker(false), &own).crashed, "the marker's own session");
        let reused = SessionDoc {
            pid: ned_platform::test_tools::ALWAYS_RUNNING_PID,
            ..left(false)
        };
        assert!(
            verdict(Some(PreviousRun::default()), &reused).crashed,
            "the lock is ours"
        );
    }

    fn two_shells(kind: &'static str) -> (Editor, BufferId, BufferId, impl Fn(&str) -> BufferEntry) {
        use crate::buffer::Buffer;
        use crate::registry::{OwnerClass, Registrar};

        let mut ed = Editor::new(ned_display::RouteEpoch::new());
        let unit = ed.units.open("plugins");
        recipe::define(
            &mut Registrar::new(&mut ed, unit, OwnerClass::User),
            recipe::BufferRecipe {
                kind: Arc::from(kind),
                priority: 0,
                claims: Rc::new(move |_, b: &Buffer| &*b.props.kind == kind),
                save: Saver::Rust(Rc::new(|_, _| Some(serde_json::json!({ "dir": "/p" })))),
                restore: Rc::new(|_, _| Box::pin(async { Err(String::new()) })),
            },
        );
        let shell =
            |ed: &mut Editor| ed.create_buffer(BufferSpec::new("p/shell", BufferKind::Special).tool(kind));
        let (first, second) = (shell(&mut ed), shell(&mut ed));
        assert_eq!(&**ed.buffers.get(second).expect("alive").name(), "p/shell<2>");
        let entry = move |name: &str| BufferEntry {
            name: name.to_owned(),
            kind: kind.to_owned(),
            data: serde_json::json!({ "dir": "/p" }),
            props: None,
        };
        (ed, first, second, entry)
    }

    #[test]
    fn an_entry_takes_a_live_buffer_no_other_entry_took() {
        let (mut ed, first, second, entry) = two_shells("shell");
        let (one, two, three) = (entry("p/shell"), entry("p/shell<2>"), entry("p/shell<3>"));
        assert_eq!(
            live_match(&ed, &two),
            Some(second),
            "the one of its recorded name first"
        );
        take(&mut ed, second, &two);
        assert_eq!(
            live_match(&ed, &two),
            Some(second),
            "an entry finds its own again"
        );
        assert_eq!(live_match(&ed, &one), Some(first));
        take(&mut ed, first, &one);
        assert_eq!(live_match(&ed, &three), None, "both are taken");
    }
}

#[cfg(test)]
fn file_entry(keep: bool) -> BufferEntry {
    BufferEntry {
        name: "main.rs".into(),
        kind: FILE.into(),
        data: serde_json::json!({"path":"/p/main.rs"}),
        props: Some(super::doc::PropsRecord {
            role: "file".into(),
            kind: FILE.into(),
            keep,
            ..Default::default()
        }),
    }
}

#[test]
fn restart_waits_for_the_layout_even_when_automatic_restore_is_off() {
    let t = crate::server::tests::TestCore::new();
    t.update(|cx| {
        let ed = cx.editor();
        starts_in_focused_frame(ed);
        assert!(startup_layout(ed).is_none());
        reopen_frames(ed);
        let waiting = startup_layout(ed).expect("forced restart");
        assert!(!waiting.has_changed().unwrap());
        layout_ready(cx);
        assert!(waiting.has_changed().is_err(), "layout released the client");
    });
}

#[test]
fn startup_leaves_the_focused_window_to_open_last() {
    let t = crate::server::tests::TestCore::new();
    let mut doc = SessionDoc {
        frames: vec![FrameRecord::default(); 3],
        ..Default::default()
    };
    doc.frames[2].parked = true;
    t.read(|ed| {
        let frame = ed.focused_frame();
        assert_eq!(record_of(ed, frame, &doc, true, true), Some(1));
        assert_eq!(record_of(ed, frame, &doc, false, true), Some(1));
        assert_eq!(record_of(ed, frame, &doc, false, false), Some(0));
    });
}

#[test]
fn the_latest_restore_owns_the_properties_even_during_a_visit() {
    let t = crate::server::tests::TestCore::new();
    t.update(|cx| {
        let b = buffer_for_entry(cx.editor(), &file_entry(true));
        assert_eq!(buffer_for_entry(cx.editor(), &file_entry(false)), b);
        assert!(!cx.editor().buffers.get(b).expect("pending").props.keep);
        let jobs = claim(cx, vec![b]);
        assert_eq!(jobs.len(), 1);
        let ed = cx.editor();
        assert_eq!(buffer_for_entry(ed, &file_entry(true)), b);
        assert!(
            placeholder_entry(ed, b)
                .expect("pending")
                .props
                .expect("props")
                .keep
        );
        let real = ed.create_buffer(BufferSpec::scratch("actual"));
        supersede(ed, b, real);
        assert!(ed.buffers.get(real).expect("file").props.keep);
    });
}

#[test]
fn a_saved_window_rejects_a_different_file_that_took_its_name() {
    let t = crate::server::tests::TestCore::new();
    t.update(|cx| {
        let entry = file_entry(false);
        let ed = cx.editor();
        let other = buffer_for_entry(ed, &entry);
        let made = HashMap::from([(entry.name.clone(), other)]);
        let frame = ed.focused_frame().unwrap();
        let mut layout = WindowConfig::of_tab(ed, ed.frames[frame].tab().unwrap());
        let path = Path::new("/old/main.rs");
        *layout.windows_mut()[0] = WindowRecord {
            buffer: entry.name,
            file: Some(path.into()),
            selections: vec![(42, None)],
            ..config::empty_record()
        };
        let mut saved = resolved(ed, &layout, &made);
        assert_eq!(config::find_buffer(ed, saved.windows_mut()[0]), None);
        let (file, _) = crate::files::visit::visit(cx, path);
        assert_eq!(
            config::find_buffer(cx.editor(), saved.windows_mut()[0]),
            Some(file)
        );
    });
}

#[test]
fn opening_a_failed_session_file_keeps_point_without_selecting_unchecked_text() {
    use crate::files::visit;

    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
    for picked in [false, true] {
        let t = crate::server::tests::TestCore::new();
        let view = t.update(|cx| {
            let ed = cx.editor();
            let mut entry = file_entry(false);
            recipe::record_path(&mut entry.data, "path", &path);
            let b = buffer_for_entry(ed, &entry);
            placeholder_mut(ed, b).unwrap().failed = Some("directory unavailable".into());
            let view = ops::selected(ed, ed.focused_frame().unwrap()).unwrap();
            ed.show_buffer(view, b);
            let mut record = config::empty_record();
            record.selections = vec![(42, Some(12)), (90, Some(75)), (100, None)];
            remember_position(ed, b, view, &record);
            view
        });
        tokio::task::LocalSet::new().block_on(&t.rt, async {
            let cancel = CancelToken::never();
            if picked {
                visit::find_at(&t.core, view, &path, None, &cancel).await.unwrap();
            } else {
                visit::find(&t.core, view, &path, &cancel).await.unwrap();
            }
        });
        t.read(|ed| {
            assert_eq!(ed.views[view].sels.len(), 1, "no edits at unchecked offsets");
            let selection = ed.views[view].sels.primary();
            assert_eq!((selection.head, selection.mark), (42, None));
        });
    }
}

#[test]
fn a_hidden_space_preserves_the_pending_file_position() {
    let t = crate::server::tests::TestCore::new();
    t.update(|cx| {
        let ed = cx.editor();
        let b = buffer_for_entry(ed, &file_entry(false));
        let frame = ed.focused_frame().expect("frame");
        let view = ops::selected(ed, frame).expect("view");
        ed.show_buffer(view, b);
        let mut layout = space::Layout::of_frame(ed, frame).expect("frame");
        let window = &mut layout.tabs[0].config.windows_mut()[0];
        window.selections = vec![(8000, Some(7000))];
        window.top_line = 100;
        remember_position(ed, b, view, window);
        let home = space::space_of(ed, frame);
        let work = space::create(ed, "other").expect("space");
        space::switch(ed, frame, work).expect("away");
        space::switch(ed, frame, home).expect("back");
        let current = ops::selected(ed, frame).expect("view");
        let pending = saved_position(ed.buffers.get(b).expect("file"), current).expect("offsets");
        assert_eq!(pending.selections, window.selections);
        assert_eq!(pending.top_line, 100);
    });
}

#[test]
fn a_due_automatic_save_does_not_capture_a_partial_restore() {
    let t = crate::server::tests::TestCore::new();
    t.update(|cx| buffer_for_entry(cx.editor(), &file_entry(false)));
    tokio::task::LocalSet::new().block_on(&t.rt, async {
        record::start(&t.core).await;
        let hold = record::pause(&t.core).expect("no restart");
        assert!(!record::save_now(&t.core, None).await.expect("paused"));
        drop(hold);
        t.drain();
        assert!(record::save_now(&t.core, None).await.expect("resumed"));
    });
}

#[test]
fn dropping_a_load_releases_its_notice_and_the_tools_title() {
    let t = crate::server::tests::TestCore::new();
    let (id, jobs) = t.update(|cx| {
        let ed = cx.editor();
        let unit = ed.units.open("slow-panel");
        let mut reg = Registrar::new(ed, unit, crate::registry::OwnerClass::User);
        register_singleton(&mut reg, "panel");
        recipe::define(
            &mut reg,
            recipe::BufferRecipe {
                kind: "panel".into(),
                priority: 0,
                claims: Rc::new(|_, _| false),
                save: Saver::Rust(Rc::new(|_, _| None)),
                restore: Rc::new(|_, _| Box::pin(std::future::pending())),
            },
        );
        let entry = BufferEntry {
            kind: "panel".into(),
            name: "Panel".into(),
            ..Default::default()
        };
        let id = buffer_for_entry(cx.editor(), &entry);
        (id, claim(cx, vec![id]))
    });
    tokio::task::LocalSet::new().block_on(&t.rt, async {
        let mut load = Box::pin(load_placeholders(&t.core, jobs));
        assert!(futures_util::poll!(load.as_mut()).is_pending());
        assert!(t.read(|ed| ed.buffers.by_name("Panel").is_none()));
        drop(load);
        t.update(|cx| {
            let ed = cx.editor();
            assert!(ed.ext.get::<LoadNotices>().expect("loads").shown.is_empty());
            assert!(
                ed.frames[ed.focused_frame().expect("frame")]
                    .echo
                    .message
                    .is_none()
            );
            assert_eq!(ed.buffers.by_name("Panel"), Some(id));
            let panel = ed.create_singleton(BufferSpec::new("Panel", BufferKind::Special).tool("panel"));
            assert_eq!(live(ed, id), Some(panel));
        });
    });
}

#[test]
fn a_new_restore_prunes_only_chains_without_a_live_destination() {
    let t = crate::server::tests::TestCore::new();
    t.update(|cx| {
        let ed = cx.editor();
        let a = ed.create_buffer(BufferSpec::scratch("a"));
        let b = ed.create_buffer(BufferSpec::scratch("b"));
        let c = ed.create_buffer(BufferSpec::scratch("c"));
        let d = ed.create_buffer(BufferSpec::scratch("d"));
        ed.ext.insert(Became(HashMap::from([(a, b), (b, c), (d, a)])));
        for old in [a, b, d] {
            ed.kill_buffer(old);
        }
        prune_replacements(ed);
        assert_eq!(live(ed, d), Some(c));
        ed.kill_buffer(c);
        prune_replacements(ed);
        assert!(ed.ext.get::<Became>().expect("map").0.is_empty());
    });
}
