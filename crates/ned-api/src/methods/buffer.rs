// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! `buffer.read` falls back to the core for path misses, pending loads and external text.
//! Agent proposals pass edits to review without copying the buffer on the core.

use std::borrow::Cow;
use std::fmt;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use futures_util::future::BoxFuture;
use globset::{Glob, GlobSet, GlobSetBuilder};
use ned_api_proto::methods::{
    BufferEdit, BufferEditParams, BufferEditResult, BufferInfo, BufferList, BufferListParams,
    BufferListResult, BufferRead, BufferReadParams, BufferRevert, BufferRevertResult, BufferSave,
    BufferSaveResult, BufferTarget, TextEdit,
};
use ned_base::{BufferId, CallerId, CancelToken, ColumnUnit, ErrorKind, Pos, Version, WireId};
use ned_core::api_registry::ApiViews;
use ned_core::buffer::{Buffer, BufferFlags, external};
use ned_core::edit::open_tx::{Caps, Origin};
use ned_core::files::revert::{self, RevertOpts, Reverted};
use ned_core::files::save;
use ned_core::files::visit::{self, LoadTicket};
use ned_core::proposal::{self, Proposal, ProposalChange, ProposalOutcome, ProposalTarget};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{AsyncCx, Cx, Editor};
use ned_display::index::BufferSnap;
use ned_platform::fs::FileId;
use ned_rpc::{RawJson, RpcError};
use ned_text::{ChangeSet, Text};
use serde::{Serialize, Serializer};

use super::{Exec, MethodCx, encode_large, encoded, failure, gone, prompting, refused, reviewed, typed};
use crate::server::policy::{CallerClass, Policy};
use crate::server::question::Subject;

/// Byte limit shared by `buffer.read` and `selection.get`.
pub const MAX_READ: usize = 8 << 20;

const CONTEXT_EXCLUDE: [&str; 7] = [
    "**/.env*",
    "**/*.[gG][pP][gG]",
    "**/*.pem",
    "**/*.key",
    "**/id_*",
    "**/.netrc",
    "**/.ssh/**",
];

/// Checks one name only. Use [`hidden`] for buffers and [`super::reach::withheld`] for unvisited paths.
pub fn excluded(path: &Path) -> bool {
    static PATTERNS: OnceLock<Option<GlobSet>> = OnceLock::new();
    let patterns = PATTERNS.get_or_init(|| {
        let mut set = GlobSetBuilder::new();
        for pattern in CONTEXT_EXCLUDE {
            set.add(Glob::new(pattern).ok()?);
        }
        set.build().ok()
    });
    patterns.as_ref().is_none_or(|set| set.is_match(path))
}

/// Undo can restore text from a former target after a symlink changes.
/// Reviews can quote protected files even when the buffer's own paths are safe.
pub fn hidden(snap: &BufferSnap) -> Option<&Path> {
    [snap.path.as_deref(), snap.canonical.as_deref()]
        .into_iter()
        .flatten()
        .chain(snap.former.iter().map(PathBuf::as_path))
        .find(|path| excluded(path))
        .or(snap.quotes.first().map(PathBuf::as_path))
}

pub(crate) fn not_for_agents(path: &Path) -> RpcError {
    refused(
        ErrorKind::PermissionDenied,
        format!("{} is excluded from agents' context", path.display()),
    )
}

pub(crate) async fn snapshot(
    cx: &MethodCx,
    buffer: Option<u64>,
    path: Option<&str>,
) -> Result<Arc<BufferSnap>, RpcError> {
    let id = match (buffer, path) {
        (Some(wire), _) => BufferId::from_wire(wire),
        (None, Some(path)) => {
            // The view prefers an exact match on the visited path over a canonical match.
            let path = Path::new(path);
            let entries = &cx.view.buffers.entries;
            let named = entries
                .iter()
                .find(|snap| snap.path.as_deref() == Some(path))
                .or_else(|| {
                    entries
                        .iter()
                        .find(|snap| snap.canonical.as_deref() == Some(path))
                });
            match named {
                Some(snap) => return Ok(Arc::clone(snap)),
                None => visiting(cx, path).await?,
            }
        }
        (None, None) => return Err(RpcError::invalid_params("name a buffer or a path")),
    };
    id.and_then(|id| cx.view.buffers.get(id).cloned())
        .ok_or_else(|| match (buffer, path) {
            (Some(wire), _) => refused(ErrorKind::NotFound, format!("no buffer {wire}")),
            (None, path) => refused(
                ErrorKind::NotFound,
                format!("no buffer visits {}", path.unwrap_or_default()),
            ),
        })
}

async fn visiting(cx: &MethodCx, path: &Path) -> Result<Option<BufferId>, RpcError> {
    let path = path.to_path_buf();
    cx.core
        .call("ned-api buffer", move |cx| cx.editor().buffers.visiting(&path))
        .await
        .map_err(gone)
}

pub(crate) fn resolve(ed: &Editor, buffer: Option<u64>, path: Option<&str>) -> Result<BufferId, RpcError> {
    match (buffer, path) {
        (Some(wire), _) => BufferId::from_wire(wire)
            .filter(|id| ed.buffers.get(*id).is_some())
            .ok_or_else(|| refused(ErrorKind::NotFound, format!("no buffer {wire}"))),
        (None, Some(path)) => ed
            .buffers
            .visiting(Path::new(path))
            .ok_or_else(|| refused(ErrorKind::NotFound, format!("no buffer visits {path}"))),
        (None, None) => Err(RpcError::invalid_params("name a buffer or a path")),
    }
}

fn list(cx: MethodCx, params: BufferListParams) -> BoxFuture<'static, Result<BufferListResult, RpcError>> {
    Box::pin(async move {
        let buffers = cx
            .view
            .buffers
            .entries
            .iter()
            .filter(|snap| !params.modified || snap.modified)
            .map(|snap| info(snap))
            .collect();
        Ok(BufferListResult { buffers })
    })
}

pub(super) fn shown_path(snap: &BufferSnap) -> Option<String> {
    snap.path
        .as_deref()
        .map(|p| ned_platform::path::shown(p).into_owned())
}

fn info(snap: &BufferSnap) -> BufferInfo {
    BufferInfo {
        buffer: snap.id.to_wire(),
        name: snap.name.to_string(),
        path: shown_path(snap),
        mode: snap.mode.to_string(),
        modified: snap.modified,
        revision: snap.version.0,
    }
}

/// Stream rope chunks into one JSON string to avoid copying the range before encoding.
pub(crate) struct TextRange {
    pub text: Text,
    /// The range, on character boundaries.
    pub range: Range<Pos>,
}

impl fmt::Display for TextRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.text
            .chunks(self.range.clone())
            .try_for_each(|chunk| f.write_str(chunk))
    }
}

impl Serialize for TextRange {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

/// Keep the fields in sync with `BufferReadResult` while encoding text directly from the rope.
#[derive(Serialize)]
struct ReadReply {
    buffer: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    revision: u64,
    modified: bool,
    line_count: u32,
    text: TextRange,
}

/// Wait for both the load and the batch that publishes the last part of the file.
async fn loaded_snapshot(cx: &MethodCx, buffer: BufferId) -> Result<Arc<BufferSnap>, RpcError> {
    let (ticket, views) = cx
        .core
        .call("ned-api buffer.read", move |cx| {
            let ed = cx.editor();
            (LoadTicket::of(ed, buffer), ed.ext.get::<ApiViews>().cloned())
        })
        .await
        .map_err(gone)?;
    let buffer = ticket.wait(true, &cx.cancel).await.map_err(|err| failure(&err))?;
    cx.core.published().await;
    views
        .and_then(|views| views.latest().buffers.get(buffer).cloned())
        .filter(|snap| !snap.loading)
        .ok_or_else(RpcError::cancelled)
}

/// Check again after a load, once the file's canonical path is known.
fn check_read(cx: &MethodCx, snap: &BufferSnap) -> Result<(), RpcError> {
    if cx.caller.class == CallerClass::Agent
        && let Some(path) = hidden(snap)
    {
        return Err(not_for_agents(snap.path.as_deref().unwrap_or(path)));
    }
    Ok(())
}

/// Materialize terminal text off the core and use the version from that same read.
async fn current_text(cx: &MethodCx, snap: &BufferSnap) -> Result<(Text, Version), RpcError> {
    if !snap.external {
        return Ok((snap.text.clone(), snap.version));
    }
    let buffer = snap.id;
    cx.core
        .spawn_call(Origin::Api(cx.caller.id), move |core| {
            Box::pin(async move {
                external::materialize(&core, buffer)
                    .await
                    .map_err(|err| failure(&err))
            })
        })
        .await
        .map_err(gone)?
}

fn read(cx: MethodCx, params: BufferReadParams) -> BoxFuture<'static, Result<RawJson, RpcError>> {
    Box::pin(async move {
        let mut snap = snapshot(&cx, params.buffer, params.path.as_deref()).await?;
        check_read(&cx, &snap)?;
        // The temporary "Opening" buffer also has the loading flag, but visits no file.
        if snap.loading && snap.path.is_some() {
            snap = loaded_snapshot(&cx, snap.id).await?;
            check_read(&cx, &snap)?;
        }
        let (text, version) = current_text(&cx, &snap).await?;
        let lines = text.line_count();
        let start = params.start_line.unwrap_or(0).min(lines);
        let end = params.end_line.unwrap_or(lines).clamp(start, lines);
        let range = line_start(&text, start)..line_start(&text, end);
        if range.len() > MAX_READ {
            return Err(refused(
                ErrorKind::TooLarge,
                format!("a read returns at most {MAX_READ} bytes; read fewer lines"),
            ));
        }
        let bytes = range.len();
        let reply = ReadReply {
            buffer: snap.id.to_wire(),
            path: shown_path(&snap),
            revision: version.0,
            modified: snap.modified,
            line_count: lines,
            text: TextRange { text, range },
        };
        encode_large(&cx, bytes, move || reply).await
    })
}

fn line_start(text: &Text, line: u32) -> Pos {
    if line >= text.line_count() {
        text.len()
    } else {
        text.line_range(line).start
    }
}

type ByteEdit<'e> = (Range<Pos>, Cow<'e, str>);

fn byte_edits<'e>(text: &Text, edits: &'e [TextEdit]) -> Result<Vec<ByteEdit<'e>>, RpcError> {
    let mut ranges = Vec::with_capacity(edits.len());
    for edit in edits {
        let (start, end) = (edit.range.start, edit.range.end);
        let from = text.from_line_col(start.line, start.character, ColumnUnit::Utf16);
        let to = text.from_line_col(end.line, end.character, ColumnUnit::Utf16);
        if from > to {
            return Err(RpcError::invalid_params("an edit's range ends before it starts"));
        }
        ranges.push((from..to, edit.text.as_str()));
    }
    // Stable: edits at one position keep their order.
    ranges.sort_by_key(|(range, _)| range.start);
    let mut out: Vec<ByteEdit<'e>> = Vec::with_capacity(ranges.len());
    for (range, replacement) in ranges {
        match out.last_mut() {
            Some((last, joined)) if last.start == range.start => {
                if last.start != last.end && range.start != range.end {
                    return Err(RpcError::invalid_params("edits overlap"));
                }
                last.end = last.end.max(range.end);
                joined.to_mut().push_str(replacement);
            }
            Some((last, _)) if last.end > range.start => {
                return Err(RpcError::invalid_params("edits overlap"));
            }
            _ => out.push((range, Cow::Borrowed(replacement))),
        }
    }
    Ok(out)
}

/// Agents must pin the revision because the buffer can change while approval is pending.
fn check_edit(
    _cx: MethodCx,
    params: &mut BufferEditParams,
) -> BoxFuture<'_, Result<Option<Subject>, RpcError>> {
    Box::pin(async move {
        match params.base_revision {
            Some(_) => Ok(None),
            None => Err(RpcError::invalid_params(
                "an agent's edit gives the base_revision it is against",
            )),
        }
    })
}

fn edit(cx: MethodCx, params: BufferEditParams) -> BoxFuture<'static, Result<BufferEditResult, RpcError>> {
    Box::pin(async move {
        let caller = cx.caller.id;
        cx.change("ned-api buffer.edit", move |cx| apply(cx, caller, &params))
            .await
    })
}

fn apply(cx: &mut Cx<'_>, caller: CallerId, params: &BufferEditParams) -> Result<BufferEditResult, RpcError> {
    let ed = cx.editor();
    let buffer = resolve(ed, params.buffer, params.path.as_deref())?;
    ed.flush(buffer);
    let (version, len, edits) = {
        let b = ed
            .buffers
            .get(buffer)
            .ok_or_else(|| refused(ErrorKind::NotFound, "the buffer is gone"))?;
        let version = b.version();
        check_revision(params.base_revision, version.0)?;
        (version, b.text().len(), byte_edits(b.text(), &params.edits)?)
    };
    let changes = change_set(len, &edits);
    let revision = if changes.is_empty() {
        version
    } else {
        // Joining touching edits can hide an insertion at a protected edge.
        if changes.edits().len() < edits.len() {
            for (range, text) in &edits {
                if range.is_empty() && !text.is_empty() {
                    ned_core::edit::readonly::user_range(ed, buffer, range).map_err(|err| failure(&err))?;
                }
            }
        }
        cx.edit_with(buffer, Origin::Api(caller), Caps::empty())
            .and_then(|mut tx| tx.apply_user_changes(&changes))
            .map_err(|err| failure(&err))?;
        version.next()
    };
    Ok(BufferEditResult {
        revision: revision.0,
        reviewed: false,
    })
}

fn check_revision(base: Option<u64>, current: u64) -> Result<(), RpcError> {
    match base {
        Some(base) if base != current => Err(refused(
            ErrorKind::Conflict,
            format!("the buffer is at revision {current}, the edits are against {base}: read it again"),
        )),
        _ => Ok(()),
    }
}

fn change_set(len: usize, edits: &[ByteEdit<'_>]) -> ChangeSet {
    let mut changes = ChangeSet::builder(len);
    for (range, text) in edits {
        changes.replace(range.clone(), text);
    }
    changes.build()
}

pub struct LoadingFile {
    pub buffer: BufferId,
    path: PathBuf,
    canonical: Option<PathBuf>,
    file_id: Option<FileId>,
}

impl LoadingFile {
    pub fn of(buffer: &Buffer, file_id: Option<FileId>) -> Option<Self> {
        if !buffer.flags.contains(BufferFlags::LOADING) {
            return None;
        }
        let file = buffer.file.as_ref()?;
        Some(Self {
            buffer: buffer.id,
            path: file.path.clone(),
            canonical: file.canonical.clone(),
            file_id: file_id.or_else(|| file.stat.as_ref()?.id),
        })
    }

    /// A restarted read can follow another link.
    pub fn loaded<'a>(&self, ed: &'a Editor, requested: Option<&Path>) -> Option<&'a Buffer> {
        let buffer = ed.buffers.get(self.buffer)?;
        let file = buffer.file.as_ref()?;
        if buffer.flags.contains(BufferFlags::LOADING)
            || file.path != self.path
            || self.canonical.is_some() && self.canonical != file.canonical
            || self.file_id.is_some() && self.file_id != file.stat.as_ref().and_then(|s| s.id)
            || requested.is_some_and(|p| ed.buffers.visiting(p) != Some(self.buffer))
        {
            return None;
        }
        Some(buffer)
    }
}

/// Convert positions only on the complete revision the caller named.
async fn proposed_edit(
    core: &AsyncCx,
    params: &BufferEditParams,
    cancel: &CancelToken,
) -> Result<(BufferId, Version, ChangeSet), RpcError> {
    enum Edit {
        Ready((BufferId, Version, ChangeSet)),
        Loading(LoadingFile),
    }
    let prepare = |b: &Buffer| -> Result<_, RpcError> {
        check_revision(params.base_revision, b.version().0)?;
        let edits = byte_edits(b.text(), &params.edits)?;
        Ok((b.id, b.version(), change_set(b.text().len(), &edits)))
    };
    let edit = core
        .read(|r| {
            let ed = r.editor();
            let id = resolve(ed, params.buffer, params.path.as_deref())?;
            let b = ed.buffers.get(id).ok_or_else(RpcError::cancelled)?;
            Ok::<_, RpcError>(match LoadingFile::of(b, None) {
                Some(file) => Edit::Loading(file),
                None => Edit::Ready(prepare(b)?),
            })
        })
        .map_err(|e| failure(&e))??;
    let loading = match edit {
        Edit::Ready(ready) => return Ok(ready),
        Edit::Loading(file) => file,
    };
    visit::wait_loaded(core, loading.buffer, cancel)
        .await
        .map_err(|e| failure(&e))?;
    core.read(|r| {
        let ed = r.editor();
        let requested = params
            .path
            .as_deref()
            .filter(|_| params.buffer.is_none())
            .map(Path::new);
        let b = loading.loaded(ed, requested).ok_or_else(RpcError::cancelled)?;
        prepare(b)
    })
    .map_err(|e| failure(&e))?
}

fn propose(cx: MethodCx, params: BufferEditParams) -> BoxFuture<'static, Result<BufferEditResult, RpcError>> {
    Box::pin(async move {
        let caller = cx.caller.id;
        let cancel = cx.cancel;
        cx.core
            .spawn_call(Origin::Api(caller), move |core| {
                Box::pin(async move {
                    let (buffer, version, changes) = proposed_edit(&core, &params, &cancel).await?;
                    let proposal = Proposal {
                        caller,
                        target: ProposalTarget::Buffer {
                            id: buffer,
                            path: params.path.filter(|_| params.buffer.is_none()).map(PathBuf::from),
                        },
                        change: ProposalChange::Edits(changes),
                        reason: Arc::from("buffer.edit"),
                        writes: true,
                        withheld: false,
                    };
                    match proposal::propose(&core, proposal)
                        .await
                        .map_err(|e| failure(&e))?
                        .outcome
                    {
                        ProposalOutcome::Rejected => {
                            Err(refused(ErrorKind::UserRejected, "the user rejected the edit"))
                        }
                        ProposalOutcome::Accepted | ProposalOutcome::Edited(_) => {
                            let revision = core
                                .read(|r| r.editor().buffers.get(buffer).map_or(version, |b| b.version()))
                                .map_err(|err| failure(&err))?;
                            Ok(BufferEditResult {
                                revision: revision.0,
                                reviewed: true,
                            })
                        }
                    }
                })
            })
            .await
            .map_err(gone)?
    })
}

fn save_buffer(cx: MethodCx, params: BufferTarget) -> BoxFuture<'static, Result<BufferSaveResult, RpcError>> {
    Box::pin(async move {
        let cancel = cx.cancel.clone();
        // Cancellation closes a pending question but must let a write in progress finish.
        prompting(&cx.core, cx.caller.id, move |core| {
            Box::pin(async move {
                let buffer = core
                    .read(|r| resolve(r.editor(), params.buffer, params.path.as_deref()))
                    .map_err(|err| failure(&err))??;
                let saved = save::save_for_client(&core, buffer, &cancel)
                    .await
                    .map_err(|err| failure(&err))?;
                Ok(BufferSaveResult {
                    path: ned_platform::path::shown(&saved.path).into_owned(),
                    revision: saved.version.0,
                })
            })
        })
        .await?
    })
}

fn revert_buffer(
    cx: MethodCx,
    params: BufferTarget,
) -> BoxFuture<'static, Result<BufferRevertResult, RpcError>> {
    Box::pin(async move {
        let cancel = cx.cancel.clone();
        prompting(&cx.core, cx.caller.id, move |core| {
            Box::pin(async move {
                let buffer = core
                    .read(|r| resolve(r.editor(), params.buffer, params.path.as_deref()))
                    .map_err(|err| failure(&err))??;
                let reverted = revert::revert(&core, buffer, RevertOpts::default(), &cancel)
                    .await
                    .map_err(|e| failure(&e))?;
                let revision = core
                    .read(|r| r.editor().buffers.get(buffer).map(|b| b.version().0))
                    .map_err(|err| failure(&err))?
                    .ok_or_else(|| refused(ErrorKind::NotFound, "the buffer is gone"))?;
                Ok(BufferRevertResult {
                    reverted: reverted == Reverted::Reverted,
                    revision,
                })
            })
        })
        .await?
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.api_method(typed::<BufferList>(Exec::View, false, Policy::Allow, list));
    reg.api_method(encoded::<BufferRead>(Exec::View, Policy::Allow, read));
    reg.api_method(reviewed::<BufferEdit>(
        Exec::Call,
        edit,
        propose,
        Some(check_edit),
    ));
    reg.api_method(typed::<BufferSave>(Exec::Task, true, Policy::Prompt, save_buffer));
    reg.api_method(typed::<BufferRevert>(
        Exec::Task,
        true,
        Policy::Prompt,
        revert_buffer,
    ));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ned_api_proto::methods::{Position, Range as WireRange};

    fn edit_at(line: u32, from: u32, to: u32, text: &str) -> TextEdit {
        TextEdit {
            range: WireRange {
                start: Position {
                    line,
                    character: from,
                },
                end: Position { line, character: to },
            },
            text: text.to_owned(),
        }
    }

    fn edited(text: &Text, edits: &[TextEdit]) -> String {
        let ranges = byte_edits(text, edits).unwrap();
        let mut after = text.clone();
        change_set(text.len(), &ranges).apply(&mut after);
        after.slice(0..after.len()).to_string()
    }

    #[test]
    fn edits_apply_in_order_and_may_not_overlap() {
        let text = Text::from("héllo\nworld\n");
        let edits = [edit_at(1, 0, 5, "WORLD"), edit_at(0, 0, 1, "H")];
        let ranges = byte_edits(&text, &edits).unwrap();
        assert_eq!(ranges[0].0, 0..1, "first first");
        assert_eq!(edited(&text, &edits), "Héllo\nWORLD\n");
        let overlapping = [edit_at(0, 0, 3, "a"), edit_at(0, 2, 4, "b")];
        assert!(byte_edits(&text, &overlapping).is_err());
        let same_start = [edit_at(0, 0, 3, "a"), edit_at(0, 0, 2, "b")];
        assert!(
            byte_edits(&text, &same_start).is_err(),
            "two ranges from one position overlap"
        );
    }

    #[test]
    fn a_batch_can_make_room_for_its_own_append() {
        if usize::BITS <= u32::BITS {
            return;
        }
        let mut text = Text::from("x");
        for _ in 0..32 {
            text = text.appended(&text);
        }
        change_set(text.len(), &[(0..1, Cow::Borrowed(""))]).apply(&mut text);
        let mut h = ned_app::headless::Harness::new(Default::default()).unwrap();
        h.update(|cx| {
            let b = cx
                .editor()
                .create_buffer(ned_core::buffer::BufferSpec::scratch("large").with_text(text));
            let params = BufferEditParams {
                buffer: Some(b.to_wire()),
                path: None,
                base_revision: Some(0),
                edits: vec![edit_at(0, 0, 1, ""), edit_at(0, u32::MAX, u32::MAX, "!")],
            };
            let result = apply(cx, CallerId::default(), &params).unwrap();
            assert_eq!(result.revision, 1);
            let text = cx.editor().buffers.get(b).unwrap().text();
            assert_eq!(text.len(), u32::MAX as usize);
            assert_eq!(text.rope().byte(text.len() - 1), b'!');
        });
    }

    #[test]
    fn inserts_at_one_position_keep_their_order_as_in_lsp() {
        let text = Text::from("abc");
        let edits = [edit_at(0, 1, 1, "X"), edit_at(0, 1, 1, "Y")];
        assert_eq!(edited(&text, &edits), "aXYbc");
        let replace_then_insert = [edit_at(0, 1, 2, "R"), edit_at(0, 1, 1, "I")];
        assert_eq!(edited(&text, &replace_then_insert), "aRIc");
        let insert_then_replace = [edit_at(0, 1, 1, "I"), edit_at(0, 1, 2, "R")];
        assert_eq!(edited(&text, &insert_then_replace), "aIRc");
    }

    #[test]
    fn utf16_columns_count_astral_characters_twice() {
        let text = Text::from("😀x\n");
        let edits = [edit_at(0, 2, 3, "y")];
        let ranges = byte_edits(&text, &edits).unwrap();
        assert_eq!(ranges[0].0, 4..5);
    }

    #[test]
    fn keys_and_env_files_are_not_for_agents() {
        assert!(excluded(Path::new("/p/.env")));
        assert!(excluded(Path::new("/p/.env.local")));
        assert!(excluded(Path::new("/home/u/.ssh/config")));
        assert!(excluded(Path::new("/p/cert.pem")));
        assert!(excluded(Path::new("/p/private.GpG")));
        assert!(!excluded(Path::new("/p/private.gpg.txt")));
        assert!(!excluded(Path::new("/p/src/main.rs")));
    }
}
