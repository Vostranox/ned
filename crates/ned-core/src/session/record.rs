// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Keep the session found at startup until the first manual save. A scratch-only
//! workspace must never replace the last real session.
//! A guest records in its own snapshot. Only an explicit save also writes
//! the shared session, after preserving the previous workspace.

use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ned_base::{BufferId, CancelToken, FrameId, Prio, SubId, ViewId, WireId};
use ned_platform::autostart::Primary;
use ned_platform::fs::{Bytes, EntryId, atomic, if_present, local, ops};
use ned_store::{DocSchema, StoreError};
use serde_json::Value as Json;

use super::doc::{
    BufferEntry, DOC, FrameRecord, JumpPlace, JumpRecord, PropsRecord, RecordedHandle, RecordedOrigin,
    SessionDoc, SpaceRecord, TabRecord, recording_run,
};
use super::recipe::{self, Saver};
use super::restore;
use crate::cx::{AsyncCx, Cx};
use crate::editor::Editor;
use crate::event::{EventKind, Scope, Subscription};
use crate::option::def::live;
use crate::option::{OptScope, opt, store};
use crate::registry::{RegisterError, Registrar};
use crate::runtime::{CoreSender, TaskScope};
use crate::value::{Callback, Handle, ScriptFn, Value};
use crate::view::WindowConfig;
use crate::view::config::{LayoutRecord, WindowRecord};
use crate::view::jumps::{self, SESSION_HISTORY};
use crate::{CmdError, server, space};

pub const DEBOUNCE: Duration = Duration::from_secs(2);

/// The least time between snapshots, except at startup or when saving another process's session.
pub const SNAPSHOT_EVERY: Duration = Duration::from_secs(15 * 60);

pub const SNAPSHOTS_KEPT: usize = 48;

pub const SNAPSHOT_DIR: &str = "session/snapshots";

#[derive(Default)]
pub(crate) struct Recorder {
    startup: Rc<tokio::sync::Mutex<()>>,
    turn: Rc<tokio::sync::Mutex<()>>,
    last_manual: Option<Arc<SessionDoc>>,
    file_problem: Option<String>,
    save_problem: Option<String>,
    started: bool,
    signature: u64,
    /// The newest change not recorded yet, on the editor's clock.
    changed: Option<std::time::Instant>,
    waiting: bool,
    pub(crate) previous: Option<Arc<SessionDoc>>,
    guest: Option<Arc<Guest>>,
    /// The newest snapshot: its time (Unix milliseconds) and fingerprint.
    newest_snapshot: Option<(u64, u64)>,
    /// The fixed snapshot that already covered the owner's layout at startup.
    startup_snapshot: Option<(Arc<SessionDoc>, u64)>,
    /// Exit cannot call Lua, so it reuses the last capture for this buffer and recipe.
    scripted: HashMap<(BufferId, recipe::RecipeId), Json>,
    /// Suppress automatic recording until every restore has finished.
    restoring: u32,
}

/// Workers serialize writes. Neither restore nor restart waits on a slow writer.
#[derive(Debug, Default)]
pub struct Guest {
    /// A terminal can reserve a name before the first session is ready.
    writing: parking_lot::Mutex<Option<Slot>>,
    slot: OnceLock<Slot>,
    last: arc_swap::ArcSwapOption<SessionDoc>,
}

#[derive(Debug)]
struct Slot {
    stamp: u64,
    lock: Primary,
}

/// A guest's snapshot name across restart. Zero means it has yet to record.
pub struct ResumedGuest(pub u64);

/// Keep an unread predecessor out of both pruning and the new recorder's writes.
struct UnreadGuest {
    _slot: Option<Slot>,
    error: CmdError,
}

/// The guest recording in this editor, if another ned owned the session at startup.
pub fn guest(ed: &Editor) -> Option<Arc<Guest>> {
    ed.ext.get::<Recorder>()?.guest.clone()
}

/// A restarted guest has this role even before the stores load.
pub fn is_guest(ed: &Editor) -> bool {
    ed.ext.get::<ResumedGuest>().is_some() || guest(ed).is_some()
}

impl Guest {
    /// Pass this snapshot's reservation to the next process after the core ends.
    pub fn handoff(&self) -> Option<(u64, Primary)> {
        let slot = self.slot.get()?;
        Some((slot.stamp, slot.lock.clone()))
    }

    /// A final recording may reach disk after the restart's wait ends.
    pub fn saved_at_exit(&self) -> bool {
        self.last.load().as_deref().is_some_and(|doc| doc.clean)
    }
}

/// A restart captures again with Lua. An ordinary exit flushes this capture.
struct GuestExit(Arc<Guest>, SessionDoc);

/// Dropping the last guard schedules a separate core turn to resume recording
/// and decide any pending restart.
#[must_use = "the restore counts as running only while the guard lives"]
pub struct Paused(CoreSender);

pub(crate) fn pause(core: &AsyncCx) -> Result<Paused, crate::CmdError> {
    core.update(|cx| {
        let ed = cx.editor();
        if server::restart_underway(ed) || server::exiting(ed) {
            return Err(crate::CmdError::Reported(
                "Cannot restore the session while the editor restarts".into(),
            ));
        }
        Ok(pause_now(cx))
    })?
}

/// Startup restores take precedence over a pending restart.
pub fn pause_now(cx: &mut Cx<'_>) -> Paused {
    cx.editor().ext.get_or_default::<Recorder>().restoring += 1;
    Paused(cx.services().core.clone())
}

impl Drop for Paused {
    fn drop(&mut self) {
        self.0.apply("session.restore", |cx| {
            let recorder = cx.editor().ext.get_or_default::<Recorder>();
            recorder.restoring = recorder.restoring.saturating_sub(1);
            if recorder.restoring == 0 {
                changed(cx);
                server::restore_over(cx);
            }
        });
    }
}

pub fn started(ed: &Editor) -> bool {
    ed.ext.get::<Recorder>().is_some_and(|r| r.started)
}

/// The selected window can still change while a saved layout is being restored.
pub fn restoring(ed: &Editor) -> bool {
    ed.ext.get::<Recorder>().is_some_and(|r| r.restoring > 0)
}

pub fn previous(ed: &Editor) -> Option<Arc<SessionDoc>> {
    ed.ext.get::<Recorder>()?.previous.clone()
}

/// Detects layout changes after a command. Layout events also cover resizes with the same buffers.
/// Buffer creation, deletion and renaming have their own events, so skip the buffer list.
fn signature(ed: &Editor) -> u64 {
    let mut h = DefaultHasher::new();
    crate::space::generation(ed).hash(&mut h);
    for (id, frame) in ed.frames.iter() {
        id.hash(&mut h);
        crate::server::frontend_of(ed, id).hash(&mut h);
        frame.current.hash(&mut h);
        frame.opts.epoch().hash(&mut h);
        for tab in &frame.tabs {
            tab.explicit_name.hash(&mut h);
            for view in tab.windows() {
                ed.views.get(view).map(|v| v.buffer).hash(&mut h);
            }
        }
    }
    h.finish()
}

/// Lua entries lack data until their savers run outside the editor borrow.
pub struct Capture {
    pub doc: SessionDoc,
    scripts: Vec<ScriptSave>,
}

struct ScriptSave {
    index: usize,
    buffer: BufferId,
    recipe: recipe::RecipeId,
    save: Rc<dyn ScriptFn>,
}

fn frame_options(ed: &Editor, frame: FrameId) -> BTreeMap<String, Json> {
    let scope = OptScope::Frame(frame);
    store::held_ids(ed, &scope)
        .into_iter()
        .filter_map(|id| {
            let name = live(ed, id)?.name.to_string();
            let (value, _) = store::held(ed, id, &scope)?;
            Some((name, recipe::value_to_json(&value)))
        })
        .collect()
}

fn spaces(ed: &Editor, recorded: &HashSet<&str>) -> Vec<SpaceRecord> {
    space::ids(ed)
        .into_iter()
        .filter_map(|id| {
            let layout = space::layout(ed, id);
            Some(SpaceRecord {
                name: space::name(ed, id)?.to_string(),
                worktree: space::worktree(ed, id),
                buffers: space::buffers(ed, id)
                    .into_iter()
                    .filter_map(|b| ed.buffers.get(b))
                    .map(|b| b.name().to_string())
                    .filter(|name| recorded.contains(name.as_str()))
                    .collect(),
                selected_tab: layout.as_ref().map_or(0, |l| l.current),
                tabs: layout
                    .map(|l| {
                        l.tabs
                            .into_iter()
                            .map(|tab| TabRecord {
                                name: tab.name.as_deref().map(str::to_owned),
                                layout: tab.config,
                                jumps: Vec::new(),
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
            })
        })
        .collect()
}

/// Recording and restoring jump histories must use the same window order.
/// Saved indices count main windows in tree order, then side windows, then bottom and top slots.
pub(crate) fn windows_in_order(layout: &WindowConfig) -> Vec<&WindowRecord> {
    fn leaves<'l>(record: &'l LayoutRecord, out: &mut Vec<&'l WindowRecord>) {
        match record {
            LayoutRecord::Leaf(window) => out.push(window),
            LayoutRecord::Split { children, .. } => {
                for (child, _) in children {
                    leaves(child, out);
                }
            }
        }
    }
    let mut windows = Vec::new();
    leaves(&layout.root, &mut windows);
    windows.extend(layout.sides.iter().map(|s| &s.window));
    windows.extend(layout.slots().map(|s| &s.window));
    windows
}

fn jump_records(ed: &Editor, layout: &WindowConfig) -> Vec<JumpRecord> {
    if !opt(ed, SESSION_HISTORY, BufferId::default(), ViewId::default()) {
        return Vec::new();
    }
    let windows = windows_in_order(layout);
    let indices: HashMap<_, _> = windows
        .iter()
        .enumerate()
        .filter_map(|(i, w)| Some((w.view?, i)))
        .collect();
    let named = |places: jumps::Places, current: usize| -> Vec<JumpPlace> {
        places
            .into_iter()
            .filter_map(|(b, pos, lookup)| {
                let name = ed.buffers.get(b)?.name().to_string();
                let window = lookup.map(|v| indices.get(&v).copied().unwrap_or(current));
                Some(JumpPlace(name, pos, window))
            })
            .collect()
    };
    let records: Vec<JumpRecord> = windows
        .into_iter()
        .enumerate()
        .map(|(i, window)| {
            let (back, forward) = window.view.map(|v| jumps::places(ed, v)).unwrap_or_default();
            JumpRecord {
                back: named(back, i),
                forward: named(forward, i),
            }
        })
        .collect();
    let any = records
        .iter()
        .any(|r| !r.back.is_empty() || !r.forward.is_empty());
    if any { records } else { Vec::new() }
}

fn record_origin(
    ed: &Editor,
    ids: &[FrameId],
    origin: &crate::view::pop::PopOrigin<FrameId, ViewId>,
) -> RecordedOrigin {
    let frame = origin
        .frame
        .filter(|frame| ed.frames.contains_key(*frame))
        .map(|frame| RecordedHandle {
            index: ids.iter().position(|f| *f == frame),
            handle: frame.to_wire(),
        });
    let name = |id: &BufferId| {
        let live = restore::live(ed, *id)?;
        Some(ed.buffers.get(live)?.name().to_string())
    };
    RecordedOrigin {
        run: recording_run(),
        origin: origin.remap(frame, name, |view| {
            let loc = crate::view::ops::locate(ed, view)?;
            if Some(loc.frame) != origin.frame {
                return None;
            }
            let tab = crate::view::ops::tab_at(ed, loc)?;
            let window = tab.windows().iter().position(|v| *v == view)?;
            Some(RecordedHandle {
                index: (loc.tab, window),
                handle: view.to_wire(),
            })
        }),
    }
}

/// A placeholder of an earlier restore keeps its recorded entry.
/// Restore treats the first frame as focused. Keep all layouts parked by a windowless restore.
pub fn capture(ed: &Editor) -> Capture {
    capture_with(ed, |_, _, _, _| {})
}

fn capture_with(
    ed: &Editor,
    mut prepare: impl FnMut(&str, BufferId, recipe::PrepareFiles, &mut Json),
) -> Capture {
    let focused = ed.focused_frame();
    let mut ids: Vec<_> = ed
        .frames
        .keys()
        .filter(|id| crate::server::recorded(ed, *id))
        .collect();
    ids.sort_by_key(|id| Some(*id) != focused);
    let mut frames = Vec::with_capacity(ids.len());
    for id in ids.iter().copied() {
        let frame = &ed.frames[id];
        frames.push(FrameRecord {
            pop_origin: frame
                .pop_origin
                .as_ref()
                .map(|origin| record_origin(ed, &ids, origin)),
            selected_tab: frame.current,
            tabs: frame
                .tabs
                .iter()
                .map(|tab| {
                    let layout = WindowConfig::of_tab(ed, tab);
                    TabRecord {
                        name: tab.explicit_name.as_deref().map(str::to_owned),
                        jumps: jump_records(ed, &layout),
                        layout,
                    }
                })
                .collect(),
            options: frame_options(ed, id),
            space: space::name(ed, space::space_of(ed, id)).map(|name| name.to_string()),
            parked: crate::server::frontend_of(ed, id).is_none(),
        });
    }
    let mut buffers = Vec::new();
    let mut scripts = Vec::new();
    for (b, buffer) in ed.buffers.iter() {
        if let Some(entry) = restore::placeholder_entry(ed, b) {
            buffers.push(entry);
            continue;
        }
        let Some((id, recipe)) = recipe::selected(ed, b) else {
            continue;
        };
        let name = buffer.name().to_string();
        let mut props = PropsRecord::of(&buffer.props);
        props.automatic = buffer
            .ext
            .get::<crate::buffer::name::Automatic>()
            .map(|a| a.name.to_string());
        match &recipe.save {
            Saver::Rust(save) | Saver::WithFiles { current: save, .. } => {
                if let Some(mut data) = save(ed, b) {
                    if let Saver::WithFiles { prepare: write, .. } = &recipe.save {
                        prepare(&name, b, *write, &mut data);
                    }
                    buffers.push(BufferEntry {
                        name,
                        kind: recipe.kind.to_string(),
                        data,
                        props: Some(props),
                    });
                }
            }
            Saver::Script(f) => {
                scripts.push(ScriptSave {
                    index: buffers.len(),
                    buffer: b,
                    recipe: id,
                    save: Rc::clone(f),
                });
                buffers.push(BufferEntry {
                    name,
                    kind: recipe.kind.to_string(),
                    data: Json::Null,
                    props: Some(props),
                });
            }
        }
    }
    let recorded: HashSet<&str> = buffers.iter().map(|b| b.name.as_str()).collect();
    let spaces = spaces(ed, &recorded);
    Capture {
        doc: SessionDoc {
            saved_at: unix_millis(SystemTime::now()) / 1000,
            ned: env!("CARGO_PKG_VERSION").to_owned(),
            clean: ed.ending(),
            clean_only: false,
            manual: false,
            startup: ed.ext.get::<Recorder>().and_then(|r| r.startup_snapshot.clone()),
            pid: std::process::id(),
            frames,
            buffers,
            spaces,
        },
        scripts,
    }
}

fn unix_millis(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// A failed Lua saver drops only its own buffer.
pub fn finish(core: &AsyncCx, capture: Capture) -> SessionDoc {
    let Capture { mut doc, scripts } = capture;
    let mut dropped = Vec::new();
    let mut scripted = HashMap::new();
    for ScriptSave {
        index,
        buffer: b,
        recipe,
        save: f,
    } in scripts
    {
        match f.call(core, vec![Value::Handle(Handle::Buffer(b))]) {
            Ok(Value::Nil) => dropped.push(index),
            Ok(value) => {
                if let Some(entry) = doc.buffers.get_mut(index) {
                    entry.data = recipe::value_to_json(&value);
                    scripted.insert((b, recipe), entry.data.clone());
                }
            }
            Err(err) => {
                tracing::warn!(target: "ned_core", "a session recipe's save failed: {err}");
                dropped.push(index);
            }
        }
    }
    drop_entries(&mut doc, dropped);
    let _ = core.update(|cx| cx.editor().ext.get_or_default::<Recorder>().scripted = scripted);
    doc
}

/// Layouts retain their windows for fallback, but space membership names only saved buffers.
fn drop_entries(doc: &mut SessionDoc, dropped: Vec<usize>) {
    if dropped.is_empty() {
        return;
    }
    for index in dropped.into_iter().rev() {
        doc.buffers.remove(index);
    }
    let kept: HashSet<_> = doc.buffers.iter().map(|b| b.name.as_str()).collect();
    for space in &mut doc.spaces {
        space.buffers.retain(|name| kept.contains(name.as_str()));
    }
}

async fn read_session(core: &AsyncCx) -> Result<Arc<SessionDoc>, crate::CmdError> {
    core.services()
        .store
        .document::<SessionDoc>(DOC)
        .read()
        .await
        .map_err(|err| crate::CmdError::user(format!("Cannot read session: {err}")))
}

fn restore_target(ed: &Editor) -> Option<Arc<SessionDoc>> {
    let recorder = ed.ext.get::<Recorder>()?;
    recorder
        .last_manual
        .clone()
        .or_else(|| recorder.previous.clone())
        .or_else(|| recorder.guest.as_ref()?.last.load_full())
}

pub async fn restorable(core: &AsyncCx) -> Result<Option<Arc<SessionDoc>>, crate::CmdError> {
    crate::project::trust::stores_ready(core).await;
    let doc = match core.read(|r| restore_target(r.editor()))? {
        Some(doc) => doc,
        None => read_session(core).await?,
    };
    Ok((!doc.is_empty()).then_some(doc))
}

/// `false` means the previous session was kept. A failed recipe write
/// leaves that entry with its last completed data.
pub async fn save_now(core: &AsyncCx, manual: Option<&CancelToken>) -> Result<bool, crate::CmdError> {
    if core.read(|r| r.editor().ending())? {
        return Ok(false);
    }
    save_into(core, manual, &mut SessionDoc::default()).await
}

/// Every saved note needs its own explicit deletion. A missing entry or text field
/// can mean the buffer was closed or recording was disabled for just that buffer.
fn clears_scratch(doc: &SessionDoc, saved: &SessionDoc) -> bool {
    if saved.pid != std::process::id() || saved.is_empty() || doc.frames.is_empty() {
        return false;
    }
    let cleared: HashSet<_> = doc
        .buffers
        .iter()
        .filter(|b| b.kind == recipe::SCRATCH && recipe::text_field(&b.data, "text") == Some(""))
        .map(|b| b.name.as_str())
        .collect();
    saved.buffers.iter().all(|b| {
        b.kind == recipe::SCRATCH
            && (recipe::text_field(&b.data, "text").is_none_or(str::is_empty)
                || cleared.contains(b.name.as_str()))
    })
}

pub async fn save_into(
    core: &AsyncCx,
    manual: Option<&CancelToken>,
    doc: &mut SessionDoc,
) -> Result<bool, crate::CmdError> {
    let _activity = manual
        .is_some()
        .then(|| crate::redisplay::modeline::running(core, "session.save", "Save session"))
        .transpose()?;
    if manual.is_some() {
        core.update(|cx| {
            cx.editor()
                .message("Saving session… \\[keyboard.quit_dwim] stops before the write")
        })?;
        if !core.read(|r| started(r.editor()))? {
            start(core).await;
        }
    }
    let (turn, ready, guest) = core.update(|cx| {
        let rec = cx.editor().ext.get_or_default::<Recorder>();
        (Rc::clone(&rec.turn), rec.started, rec.guest.clone())
    })?;
    let automatic = CancelToken::never();
    let cancel = manual.unwrap_or(&automatic);
    let mut writes = HashMap::new();
    let session = core.services().store.document::<SessionDoc>(DOC);
    let (capture, during_restore, made_at) = core.read(|r| {
        let ed = r.editor();
        let capture = capture_with(ed, |name, b, prepare, data| {
            writes.insert(name.to_owned(), prepare(ed, b, data.clone()));
        });
        (capture, restoring(ed), session.version())
    })?;
    // Restart needs the frames even if it times out waiting for the lock or the read fails.
    *doc = finish(core, capture);
    if doc.clean
        && !during_restore
        && !doc.is_empty()
        && let Some(guest) = &guest
    {
        core.update(|cx| cx.editor().ext.insert(GuestExit(Arc::clone(guest), doc.clone())))?;
    }
    let _turn = crate::command::args::cancellable(cancel, turn.lock()).await?;
    // A restore can finish while we wait. Its partial capture is still unsafe to save.
    if manual.is_none() && during_restore {
        return Ok(false);
    }
    let kept = if guest.is_none() || manual.is_some() {
        Some(read_session(core).await?)
    } else {
        None
    };
    // Until recording starts, the file holds the previous session, which has no snapshot yet.
    if !ready || (manual.is_none() && core.read(|r| restoring(r.editor()))?) {
        return Ok(false);
    }
    let mut problem = None;
    for entry in &mut doc.buffers {
        if let Some(write) = writes.remove(&entry.name) {
            match crate::command::args::cancellable(cancel, write).await? {
                Ok(data) => entry.data = data,
                // The entry keeps what its last completed write left (`Saver::WithFiles::current`).
                Err(err) => {
                    problem.get_or_insert(err);
                }
            }
        }
    }
    report_file_problem(core, problem.as_deref())?;
    // A guest's explicit save would replace both its own snapshot and the shared session.
    let may_clear = || {
        let last = guest.as_ref().and_then(|g| g.last.load_full());
        match (kept.as_deref(), last.as_deref()) {
            (Some(shared), Some(own)) => clears_scratch(doc, shared) && clears_scratch(doc, own),
            (Some(saved), None) | (None, Some(saved)) => clears_scratch(doc, saved),
            (None, None) => false,
        }
    };
    if doc.is_empty() && !may_clear() {
        if manual.is_some()
            && let Some(kept) = kept
        {
            core.update(|cx| {
                let ed = cx.editor();
                let kept = guest.as_ref().and_then(|_| restore_target(ed)).unwrap_or(kept);
                if kept.is_empty() {
                    ed.message("Nothing to save (only scratch buffers)");
                } else {
                    ed.ext.get_or_default::<Recorder>().last_manual = Some(kept);
                    ed.message("Previous session kept (only scratch buffers)");
                }
            })?;
        }
        return Ok(false);
    }
    cancel.check()?;
    let _checkpoint = if let Some(guest) = &guest {
        if !doc.clean && core.read(|r| r.editor().ending())? {
            return Ok(false);
        }
        let found = if manual.is_some() {
            core.read(|r| previous(r.editor()))?
        } else {
            None
        };
        let written = save_guest(core, Arc::clone(guest), doc.clone(), found).await?;
        if !written || manual.is_none() {
            return Ok(written);
        }
        let guard = crate::command::args::cancellable(cancel, checkpoint(core)).await??;
        cancel.check()?;
        // A guest never marks the shared file at exit. This checkpoint is already complete.
        // The store must preserve the displaced session even for this explicit save.
        doc.clean = true;
        guard
    } else {
        doc.manual = manual.is_some();
        None
    };
    let written = session
        .replace_saved(doc.clone(), made_at)
        .await
        .map_err(save_failed)?;
    if !written {
        // The exit recorded a later workspace meanwhile.
        return Ok(false);
    }
    let saved = session.get();
    if manual.is_some() {
        core.update(|cx| {
            let recorder = cx.editor().ext.get_or_default::<Recorder>();
            recorder.last_manual = Some(Arc::clone(&saved));
            recorder.save_problem = None;
        })?;
    }
    if guest.is_none() {
        snapshot_if_due(core, saved, false).await;
    }
    if manual.is_some() {
        core.update(|cx| {
            cx.editor().message(match &problem {
                None => String::from("Session saved"),
                Some(problem) => format!("Session saved; {problem}"),
            });
        })?;
    }
    Ok(true)
}

/// Suppress repeated errors until the failure changes or a save succeeds.
fn report_file_problem(core: &AsyncCx, problem: Option<&str>) -> Result<(), crate::CmdError> {
    core.update(|cx| {
        let ed = cx.editor();
        let recorder = ed.ext.get_or_default::<Recorder>();
        if recorder.file_problem.as_deref() == problem {
            return;
        }
        recorder.file_problem = problem.map(str::to_owned);
        if let Some(problem) = problem {
            tracing::warn!(target: "ned_core", "{problem}; the session keeps the last saved files");
            ed.messages
                .push(format!("{problem}; the session keeps the last saved files"));
        }
    })?;
    Ok(())
}

pub async fn record_now(core: &AsyncCx) {
    let result = save_now(core, None).await;
    let _ = core.update(|cx| {
        let ed = cx.editor();
        let recorder = ed.ext.get_or_default::<Recorder>();
        match result {
            Ok(true) => recorder.save_problem = None,
            Ok(false) => {}
            Err(err) => {
                let message = err.to_string();
                if recorder.save_problem.as_ref() != Some(&message) {
                    recorder.save_problem = Some(message);
                    ed.report_error("session.save", &err);
                }
            }
        }
    });
}

fn snapshot_dir(core: &AsyncCx) -> Option<PathBuf> {
    core.read(|r| r.editor().state_dir().map(|dir| dir.join(SNAPSHOT_DIR)))
        .ok()
        .flatten()
}

fn save_failed(err: impl std::fmt::Display) -> CmdError {
    CmdError::user(format!("Session save failed: {err}"))
}

/// Only a guest's explicit save can change the owner's restart target. Serialize it with
/// the time from the owner's first restart save through its replacement's initial read.
///
/// # Errors
///
/// Another process still owns the checkpoint or its reservation cannot be opened.
pub async fn checkpoint(core: &AsyncCx) -> Result<Option<Primary>, CmdError> {
    let Some(dirs) = core.read(|r| r.editor().ext.get::<ned_platform::dirs::Dirs>().cloned())? else {
        return Ok(None);
    };
    let lock = core
        .services()
        .cpu
        .run(Prio::Io, CancelToken::never(), move |_| {
            Primary::checkpoint(&dirs)
        })
        .await?
        .map_err(save_failed)?;
    Ok(Some(lock))
}

impl Slot {
    /// The lock also marks a guest file after its writer exits.
    #[expect(
        clippy::disallowed_methods,
        reason = "only the I/O workers reserve snapshot names"
    )]
    fn claim(dir: &Path) -> io::Result<Self> {
        ops::create_dir_all_mode(dir, ned_store::atomic::STATE_DIR_MODE)?;
        for stamp in unix_millis(SystemTime::now()).max(1)..=u64::MAX {
            let path = dir.join(format!("{stamp}.lock"));
            if !path.try_exists()?
                && !path.with_extension("json").try_exists()?
                && let Some(lock) = Primary::session(&path, false)?
            {
                return Ok(Self { stamp, lock });
            }
        }
        Err(io::ErrorKind::AlreadyExists.into())
    }

    /// Only reclaim a guest's reservation. A bare timestamp can name an ordinary snapshot.
    #[expect(clippy::disallowed_methods, reason = "runs on an I/O worker")]
    fn resume(dir: &Path, stamp: u64) -> Option<Self> {
        let path = dir.join(format!("{stamp}.lock"));
        if !path.is_file() {
            return None;
        }
        let lock = Primary::session(&path, true).ok()??;
        Some(Self { stamp, lock })
    }
}

impl Guest {
    /// Claim the snapshot before the history writer creates any file it will name.
    ///
    /// # Errors
    ///
    /// The snapshot directory or its lock could not be opened.
    pub fn protect_histories(&self, state: &Path) -> io::Result<()> {
        if self.slot.get().is_some() {
            return Ok(());
        }
        let mut pending = self.writing.lock();
        if self.slot.get().is_none() && pending.is_none() {
            *pending = Some(Slot::claim(&state.join(SNAPSHOT_DIR))?);
        }
        Ok(())
    }

    /// The exit can pass an earlier save still waiting for a recipe. Only the last complete
    /// capture may replace the file, even when the task waiting for the write has timed out.
    fn write(&self, dir: &Path, doc: SessionDoc) -> Result<bool, StoreError> {
        let mut pending = self.writing.lock();
        if self.saved_at_exit() {
            return Ok(false);
        }
        let bytes = snapshot_bytes(&doc).map_err(|err| StoreError::io(dir, &io::Error::other(err)))?;
        if let Some(slot) = self.slot.get() {
            ned_store::atomic::write_state(&dir.join(format!("{}.json", slot.stamp)), &bytes)?;
            self.last.store(Some(Arc::new(doc)));
            return Ok(true);
        }
        // An ordinary snapshot could have picked this millisecond before we took the lock.
        let claim = || Slot::claim(dir).map_err(|err| StoreError::io(dir, &err));
        let next = match &mut *pending {
            Some(slot) => slot,
            empty => empty.insert(claim()?),
        };
        loop {
            let path = dir.join(format!("{}.json", next.stamp));
            if publish(&path, &bytes)? {
                break;
            }
            *next = claim()?;
            let _ = ops::remove_file(&path.with_extension("lock"));
        }
        if let Some(slot) = pending.take() {
            let _ = self.slot.set(slot);
        }
        self.last.store(Some(Arc::new(doc)));
        drop(pending);
        if let Ok(files) = snapshot_files(dir, Some(guest_identity)) {
            prune(files, SNAPSHOTS_KEPT);
        }
        Ok(true)
    }
}

/// A hidden terminal can keep its old history without ever asking the writer for a new file.
/// Register before adopting it. A cleanup already past its last check must finish first.
pub(super) async fn protect_restored_histories(core: &AsyncCx) -> Result<(), CmdError> {
    let Some(guest) = core.read(|r| guest(r.editor()))? else {
        return Ok(());
    };
    let state = core
        .read(|r| r.editor().state_dir().map(Path::to_owned))?
        .ok_or(CmdError::Cancelled)?;
    core.services()
        .cpu
        .run(Prio::Io, CancelToken::never(), move |_| {
            guest.protect_histories(&state).map_err(save_failed)?;
            let path = state.join(DOC).with_extension("json.lock");
            let file = ops::open_append(&path, ned_store::atomic::STATE_FILE_MODE).map_err(save_failed)?;
            ned_store::lock::lock_exclusive(&file, &path).map_err(save_failed)
        })
        .await?
}

/// Guest reservations in the snapshot directory. Called only by the history writer.
///
/// # Errors
///
/// An incomplete listing cannot justify deleting history.
#[expect(clippy::disallowed_methods, reason = "runs on the history writer")]
pub fn guest_locks(state: &Path) -> io::Result<HashSet<PathBuf>> {
    let mut locks = HashSet::new();
    for entry in if_present(std::fs::read_dir(state.join(SNAPSHOT_DIR)))?
        .into_iter()
        .flatten()
    {
        let lock = entry?.path();
        if lock.extension().is_some_and(|ext| ext == "lock") {
            locks.insert(lock);
        }
    }
    Ok(locks)
}

/// Read just the guest's history names outside the session writer's lock. Keep the guest
/// reservation until cleanup ends so a pruner cannot free its name for a different guest.
///
/// # Errors
///
/// The guest is still writing or its history references could not be read.
#[expect(clippy::disallowed_methods, reason = "runs on the history writer")]
pub fn guest_histories(lock: &Path, mut protect: impl FnMut(String)) -> io::Result<Primary> {
    #[derive(serde::Deserialize)]
    struct Histories {
        #[serde(default)]
        buffers: Vec<Entry>,
    }
    #[derive(serde::Deserialize)]
    struct Entry {
        data: Option<History>,
    }
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum History {
        Terminal { scrollback: String },
        Other(serde::de::IgnoredAny),
    }
    let held = Primary::session(lock, false)?.ok_or(io::ErrorKind::WouldBlock)?;
    // A crash before the first recording can leave just the lock.
    if let Some(bytes) = if_present(std::fs::read(lock.with_extension("json")))? {
        for entry in serde_json::from_slice::<Histories>(&bytes)?.buffers {
            if let Some(History::Terminal { scrollback }) = entry.data {
                protect(scrollback);
            }
        }
    }
    Ok(held)
}

async fn save_guest(
    core: &AsyncCx,
    guest: Arc<Guest>,
    doc: SessionDoc,
    found: Option<Arc<SessionDoc>>,
) -> Result<bool, CmdError> {
    let dir = snapshot_dir(core).ok_or(CmdError::Cancelled)?;
    core.services()
        .cpu
        .run(Prio::Io, CancelToken::never(), move |_| {
            let written = guest.write(&dir, doc)?;
            // The startup session can differ from the one the store will back up under its lock.
            if written && let Some(found) = found {
                preserve_snapshot(&dir, &found)?;
            }
            Ok::<_, StoreError>(written)
        })
        .await?
        .map_err(save_failed)
}

/// Flush a guest alongside the stores. A restart may have already written the final capture.
pub async fn flush_guest_exit(core: &AsyncCx) {
    if let Ok(Some(GuestExit(guest, doc))) = core.update(|cx| cx.editor().ext.remove::<GuestExit>())
        && !guest.saved_at_exit()
        && let Err(err) = save_guest(core, guest, doc, None).await
    {
        tracing::warn!(target: "ned_core", "{err}");
    }
}

/// For a guest, the picker needs the listed bytes and pruning needs the file's identity.
pub(super) struct Snapshot<T> {
    pub(super) at: u64,
    pub(super) path: PathBuf,
    guest: Option<T>,
}

impl Snapshot<Bytes> {
    pub(super) async fn read(self, core: &AsyncCx) -> Result<SessionDoc, CmdError> {
        decode_snapshot(core, &self.path, self.guest).await
    }
}

/// A listing of fixed snapshots alone needs no guest inspection.
type InspectGuest<T> = fn(&Path) -> io::Result<(SystemTime, T)>;

// Some shares refuse to replace an open file. Close it before showing the picker.
#[expect(clippy::disallowed_types, reason = "runs on an I/O worker")]
fn guest_bytes(path: &Path) -> io::Result<(SystemTime, Bytes)> {
    let mut file = std::fs::File::open(path)?;
    let at = file.metadata()?.modified()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok((at, bytes.into()))
}

#[expect(clippy::disallowed_types, reason = "runs on an I/O worker")]
fn guest_identity(path: &Path) -> io::Result<(SystemTime, EntryId)> {
    let id = local::entry_id(path)?;
    let file = std::fs::File::open(path)?;
    Ok((file.metadata()?.modified()?, id))
}

/// The snapshots on disk, newest first, with their Unix time in milliseconds and path.
pub async fn snapshots(core: &AsyncCx) -> io::Result<Vec<(u64, PathBuf)>> {
    Ok(list(core, Some(guest_identity))
        .await?
        .into_iter()
        .map(|s| (s.at, s.path))
        .collect())
}

pub(super) async fn snapshot_list(core: &AsyncCx) -> io::Result<Vec<Snapshot<Bytes>>> {
    list(core, Some(guest_bytes)).await
}

async fn list<T: Send + 'static>(
    core: &AsyncCx,
    inspect: Option<InspectGuest<T>>,
) -> io::Result<Vec<Snapshot<T>>> {
    let Some(dir) = snapshot_dir(core) else {
        return Ok(Vec::new());
    };
    core.services()
        .cpu
        .run(Prio::Io, CancelToken::never(), move |_| {
            snapshot_files(&dir, inspect)
                .map_err(|err| io::Error::new(err.kind(), format!("{}: {err}", dir.display())))
        })
        .await
        .map_err(io::Error::other)?
}

#[expect(clippy::disallowed_methods, reason = "runs on an I/O worker")]
fn snapshot_files<T>(dir: &Path, inspect: Option<InspectGuest<T>>) -> io::Result<Vec<Snapshot<T>>> {
    // Learn which names have locks from one listing, even on a slow state directory.
    let mut locks = HashSet::new();
    let mut paths = Vec::new();
    for entry in if_present(std::fs::read_dir(dir))?.into_iter().flatten() {
        let entry = entry?;
        let path = entry.path();
        if path.extension().is_some_and(|ext| ext == "lock") {
            locks.insert(path.with_extension("json"));
        } else if entry.file_type().is_ok_and(|kind| kind.is_file())
            && let Some(stamp) = path
                .file_name()
                .and_then(|n| n.to_str()?.strip_suffix(".json")?.parse().ok())
        {
            paths.push((stamp, path));
        }
    }
    let mut found = Vec::with_capacity(paths.len());
    for (mut at, path) in paths {
        let guest = if locks.contains(&path) {
            // A missing or unreadable guest can neither serve as a backup nor be pruned.
            let Some((modified, version)) = inspect.and_then(|inspect| inspect(&path).ok()) else {
                continue;
            };
            at = unix_millis(modified);
            Some(version)
        } else {
            None
        };
        found.push(Snapshot { at, path, guest });
    }
    found.sort_unstable_by(|a, b| (b.at, &b.path).cmp(&(a.at, &a.path)));
    Ok(found)
}

pub async fn read_snapshot(core: &AsyncCx, file: &Path) -> Result<SessionDoc, crate::CmdError> {
    decode_snapshot(core, file, None).await
}

async fn decode_snapshot(core: &AsyncCx, file: &Path, listed: Option<Bytes>) -> Result<SessionDoc, CmdError> {
    let failed = |reason: String| crate::CmdError::user(format!("Cannot read {}: {reason}", file.display()));
    let bytes = match listed {
        Some(bytes) => bytes,
        None => core
            .services()
            .vfs
            .read(file)
            .await
            .map_err(|e| failed(e.to_string()))?,
    };
    let cancel = core.invocation().map_or_else(CancelToken::never, |i| i.cancel);
    core.services()
        .cpu
        .run(Prio::Interactive, cancel, move |_| serde_json::from_slice(&bytes))
        .await?
        .map_err(|e| failed(e.to_string()))
}

/// A scratch-only restart also needs the last completed recording for an explicit restore.
async fn resume_guest(core: &AsyncCx, guest: &Guest, stamp: u64) -> Result<(), CmdError> {
    let dir = snapshot_dir(core).ok_or(CmdError::Cancelled)?;
    let path = dir.join(format!("{stamp}.json"));
    let slot = core
        .services()
        .cpu
        .run(Prio::Io, CancelToken::never(), move |_| Slot::resume(&dir, stamp))
        .await?;
    let mut doc = match read_snapshot(core, &path).await {
        Ok(doc) => doc,
        Err(error) => {
            core.update(|cx| cx.editor().ext.insert(UnreadGuest { _slot: slot, error }))?;
            return Ok(());
        }
    };
    // The predecessor exited cleanly. This editor still has to record its own exit.
    doc.clean = false;
    guest.last.store(Some(Arc::new(doc)));
    if let Some(slot) = slot {
        let _ = guest.slot.set(slot);
    }
    Ok(())
}

/// The guest recording validated at startup, while the restart still pauses the recorder.
///
/// # Errors
///
/// The guest snapshot could not be read.
pub fn resumed_session(core: &AsyncCx) -> Result<Arc<SessionDoc>, CmdError> {
    core.read(|r| {
        let ed = r.editor();
        if let Some(failed) = ed.ext.get::<UnreadGuest>() {
            return Err(failed.error.clone());
        }
        guest(ed)
            .and_then(|g| g.last.load_full())
            .ok_or(CmdError::Cancelled)
    })?
}

async fn snapshot_if_due(core: &AsyncCx, doc: Arc<SessionDoc>, startup: bool) {
    let Some(dir) = snapshot_dir(core) else {
        return;
    };
    let now = unix_millis(SystemTime::now());
    let fingerprint = doc.fingerprint();
    if let Ok(Some((at, previous))) = core.read(|r| r.editor().ext.get::<Recorder>()?.newest_snapshot)
        && (previous == fingerprint
            || (!startup && Duration::from_millis(now.saturating_sub(at)) < SNAPSHOT_EVERY))
    {
        if startup {
            let _ = core.update(|cx| {
                cx.editor().ext.get_or_default::<Recorder>().startup_snapshot = Some((doc, at));
            });
        }
        return;
    }
    let write = core
        .services()
        .cpu
        .run(Prio::Io, CancelToken::never(), move |_| {
            // Exclude this write even when all older snapshots are live.
            let files = snapshot_files(&dir, Some(guest_identity));
            let stamp = write_snapshot(&dir, now, &doc)?;
            if let Ok(files) = files {
                prune(files, SNAPSHOTS_KEPT - 1);
            }
            Ok::<_, StoreError>(stamp)
        })
        .await;
    let Ok(Ok(stamp)) = write else {
        tracing::warn!(target: "ned_core", "the session snapshot was not written: {write:?}");
        return;
    };
    let _ = core.update(|cx| {
        cx.editor().ext.get_or_default::<Recorder>().newest_snapshot = Some((stamp, fingerprint));
    });
}

/// The recorder's cached fingerprint misses snapshots from other processes. Only a fixed
/// snapshot can serve as a backup because a guest can change its file at any time.
#[expect(clippy::disallowed_methods, reason = "runs on an I/O worker")]
pub(super) fn preserve_snapshot(dir: &Path, doc: &SessionDoc) -> Result<(), StoreError> {
    let files = snapshot_files(dir, Some(guest_identity)).map_err(|err| StoreError::io(dir, &err))?;
    for file in files.iter().take(SNAPSHOTS_KEPT) {
        if file.guest.is_none()
            && let Ok(bytes) = std::fs::read(&file.path)
            && let Ok(snapshot) = serde_json::from_slice::<SessionDoc>(&bytes)
            && snapshot.buffers == doc.buffers
            && snapshot.frames == doc.frames
            && snapshot.spaces == doc.spaces
        {
            return Ok(());
        }
    }
    write_snapshot(dir, unix_millis(SystemTime::now()), doc)?;
    prune(files, SNAPSHOTS_KEPT - 1);
    Ok(())
}

/// Two servers can pick the same millisecond. Publish each complete snapshot under a free name.
#[expect(clippy::disallowed_methods, reason = "runs on an I/O worker")]
fn write_snapshot(dir: &Path, stamp: u64, doc: &SessionDoc) -> Result<u64, StoreError> {
    let bytes = snapshot_bytes(doc).map_err(|err| StoreError::io(dir, &io::Error::other(err)))?;
    ned_store::atomic::ensure_dir(dir)?;
    for stamp in stamp..=u64::MAX {
        let file = dir.join(format!("{stamp}.json"));
        let lease = file.with_extension("lock");
        if !lease.try_exists().map_err(|err| StoreError::io(&lease, &err))? && publish(&file, &bytes)? {
            return Ok(stamp);
        }
    }
    Err(StoreError::io(dir, &io::ErrorKind::AlreadyExists.into()))
}

/// False means another recording got this name first.
fn publish(path: &Path, bytes: &[u8]) -> Result<bool, StoreError> {
    match atomic::save_exclusive(path, bytes, Some(ned_store::atomic::STATE_FILE_MODE)) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(err) => Err(StoreError::io(path, &err)),
    }
}

/// Include the store's `format` and `version` so snapshots read like `session.json`.
fn snapshot_bytes(doc: &SessionDoc) -> serde_json::Result<Vec<u8>> {
    #[derive(serde::Serialize)]
    struct Snapshot<'a> {
        format: &'static str,
        version: u32,
        #[serde(flatten)]
        document: &'a SessionDoc,
    }
    serde_json::to_vec(&Snapshot {
        format: SessionDoc::FORMAT,
        version: SessionDoc::VERSION,
        document: doc,
    })
}

/// Trim oldest first. A guest can finish and release its lock after the listing.
#[expect(clippy::disallowed_methods, reason = "checks the snapshot on the I/O worker")]
fn prune(files: Vec<Snapshot<EntryId>>, keep: usize) {
    let mut excess = files.len().saturating_sub(keep);
    for file in files.into_iter().rev() {
        if excess == 0 {
            break;
        }
        let lease = file.path.with_extension("lock");
        let lock = if let Some(id) = file.guest {
            let Ok(Some(lock)) = Primary::session(&lease, false) else {
                continue;
            };
            if local::entry_id(&file.path).ok() != Some(id) {
                continue;
            }
            Some(lock)
        } else if lease.try_exists().unwrap_or(true) {
            continue;
        } else {
            None
        };
        if let Err(err) = ops::remove_file(&file.path) {
            tracing::warn!(target: "ned_core", "an old session snapshot stays: {err}");
        } else if lock.is_some() {
            let _ = ops::remove_file(&lease);
        }
        excess -= 1;
    }
}

pub async fn start(core: &AsyncCx) {
    // A restart and startup.idle can arrive together. Keep the startup lock
    // through the snapshot and restore so both see the same session.
    let Ok(startup) = core.update(|cx| Rc::clone(&cx.editor().ext.get_or_default::<Recorder>().startup))
    else {
        return;
    };
    let _startup = startup.lock().await;
    if core.read(|r| started(r.editor())).unwrap_or(true) {
        return;
    }
    crate::project::trust::stores_ready(core).await;
    let resumed = core
        .read(|r| r.editor().ext.get::<ResumedGuest>().map(|g| g.0))
        .ok()
        .flatten();
    let found = match read_session(core).await {
        Ok(found) => found,
        Err(err) => {
            let _ = core.update(|cx| cx.editor().report_error("session.restore", &err));
            // Guests can still record their own files without reading the owner's.
            if resumed.is_none() && !restore::other_running(&SessionDoc::default()) {
                return;
            }
            Arc::default()
        }
    };
    // The startup lock can be held before either editor has a file open.
    let mut run = restore::previous_run(&found);
    run.other_running |= resumed.is_some();
    let guest = run.other_running.then(Arc::<Guest>::default);
    if let Some(guest) = &guest
        && let Some(stamp) = resumed.filter(|stamp| *stamp != 0)
        && resume_guest(core, guest, stamp).await.is_err()
    {
        return;
    }
    let previous = (!found.is_empty()).then_some(found);
    let newest = if !run.other_running
        && let Ok(files) = list::<()>(core, None).await
        && let Some(file) = files.into_iter().next()
    {
        read_snapshot(core, &file.path)
            .await
            .ok()
            .map(|doc| (file.at, doc.fingerprint()))
    } else {
        None
    };
    let ready = core.update(|cx| {
        let ed = cx.editor();
        let signature = signature(ed);
        let recorder = ed.ext.get_or_default::<Recorder>();
        recorder.guest = guest;
        recorder.started = true;
        recorder.previous.clone_from(&previous);
        recorder.newest_snapshot = newest;
        recorder.signature = signature;
    });
    if ready.is_err() {
        return;
    }
    if let Some(previous) = &previous {
        if !run.other_running {
            snapshot_if_due(core, Arc::clone(previous), true).await;
        }
        restore::at_startup(core, previous, run).await;
    }
    let _ = core.update(changed);
}

/// Schedule a debounced capture when a recipe's persistent data changes.
pub fn changed(cx: &mut Cx<'_>) {
    let now = cx.services().clock.now();
    let recorder = cx.editor().ext.get_or_default::<Recorder>();
    if !recorder.started || recorder.restoring > 0 {
        return;
    }
    recorder.changed = Some(now);
    if recorder.waiting {
        return;
    }
    recorder.waiting = true;
    cx.spawn(TaskScope::Detached, "session.record", |core| {
        Box::pin(async move { debounce(&core).await })
    });
}

async fn debounce(core: &AsyncCx) {
    loop {
        let changed = core
            .read(|r| r.editor().ext.get::<Recorder>().and_then(|rec| rec.changed))
            .ok()
            .flatten();
        let Some(changed) = changed else {
            break;
        };
        let due = changed + DEBOUNCE;
        if core.services().clock.now() < due {
            core.sleep_until(due).await;
            continue;
        }
        let _ = core.update(|cx| cx.editor().ext.get_or_default::<Recorder>().changed = None);
        record_now(core).await;
    }
    let _ = core.update(|cx| cx.editor().ext.get_or_default::<Recorder>().waiting = false);
}

fn workspace_changed(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, crate::CmdError> {
    if started(cx.editor()) {
        changed(cx);
    }
    Ok(Value::Nil)
}

fn text_changed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, crate::CmdError> {
    if let Some(b) = args.first().and_then(Value::as_buffer)
        && recipe::saves_scratch_text(cx.editor(), b)
    {
        changed(cx);
    }
    Ok(Value::Nil)
}

fn check(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, crate::CmdError> {
    let ed = cx.editor();
    if !started(ed) {
        return Ok(Value::Nil);
    }
    let now = signature(ed);
    let recorder = ed.ext.get_or_default::<Recorder>();
    if recorder.signature != now {
        recorder.signature = now;
        changed(cx);
    }
    Ok(Value::Nil)
}

/// Exit runs no Lua, so a scripted buffer keeps the data its recipe last saved.
fn capture_at_exit(ed: &Editor, recorder: &Recorder) -> SessionDoc {
    let Capture { mut doc, scripts } = capture(ed);
    let mut missing = Vec::new();
    for ScriptSave {
        index,
        buffer,
        recipe,
        ..
    } in scripts
    {
        let saved = recorder.scripted.get(&(buffer, recipe)).cloned();
        match (saved, doc.buffers.get_mut(index)) {
            (Some(data), Some(entry)) => entry.data = data,
            _ => missing.push(index),
        }
    }
    drop_entries(&mut doc, missing);
    doc
}

/// The exit event precedes the restart save. Neither may replace a complete session with a partial restore.
fn at_exit(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, crate::CmdError> {
    let ed = cx.editor();
    let Some(recorder) = ed.ext.get::<Recorder>().filter(|r| r.started) else {
        return Ok(Value::Nil);
    };
    let capture = (recorder.restoring == 0).then(|| capture_at_exit(ed, recorder));
    if let Some(guest) = &recorder.guest {
        if let Some(mut doc) = capture.filter(|doc| {
            !doc.is_empty()
                || guest
                    .last
                    .load_full()
                    .is_some_and(|saved| clears_scratch(doc, &saved))
        }) {
            doc.clean = true;
            ed.ext.insert(GuestExit(Arc::clone(guest), doc));
        }
        return Ok(Value::Nil);
    }
    let session = cx.services().store.document::<SessionDoc>(DOC);
    let previous = session.get();
    let capture = capture.filter(|doc| !doc.is_empty() || clears_scratch(doc, &previous));
    // A second instance with no workspace must not publish the copy it read at startup.
    if capture.is_none() && previous.pid != std::process::id() {
        return Ok(Value::Nil);
    }
    session.update(|saved| {
        if let Some(doc) = capture {
            *saved = doc;
        } else {
            saved.clean_only = true;
        }
        saved.clean = true;
    });
    Ok(Value::Nil)
}

fn at_idle(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, crate::CmdError> {
    cx.spawn(TaskScope::Detached, "session.start", |core| {
        Box::pin(async move { start(&core).await })
    });
    Ok(Value::Nil)
}

fn subscription(
    unit: ned_base::UnitId,
    kind: EventKind,
    callback: crate::value::RustCallback,
) -> Subscription {
    Subscription {
        id: SubId::default(),
        kind,
        priority: 0,
        scope: Scope::Global,
        once: false,
        is_async: false,
        callback: Callback::Rust(callback),
        owner: unit,
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let unit = reg.unit();
    reg.on(subscription(unit, EventKind::StartupIdle, Rc::new(at_idle)));
    reg.on(subscription(unit, EventKind::Exit, Rc::new(at_exit)));
    reg.on(subscription(unit, EventKind::CommandPost, Rc::new(check)));
    reg.on(subscription(
        unit,
        EventKind::BufferChanged,
        Rc::new(text_changed),
    ));
    for kind in [
        EventKind::LayoutChanged,
        EventKind::BufferCreated,
        EventKind::BufferKilled,
        EventKind::BufferRenamed,
    ] {
        reg.on(subscription(unit, kind, Rc::new(workspace_changed)));
    }
    Ok(())
}

#[test]
fn snapshots_from_the_same_millisecond_keep_both_sessions() {
    let dir = ned_platform::test_tools::Scratch::new("session-stamp").expect("directory");
    let first = SessionDoc {
        pid: 1,
        ..Default::default()
    };
    let second = SessionDoc {
        pid: 2,
        ..Default::default()
    };
    assert_eq!(write_snapshot(&dir, 1234, &first).expect("first"), 1234);
    assert_eq!(write_snapshot(&dir, 1234, &second).expect("second"), 1235);
    let t = crate::server::tests::TestCore::new();
    tokio::task::LocalSet::new().block_on(&t.rt, async {
        for (stamp, expected) in [(1234, first), (1235, second)] {
            let file = dir.join(format!("{stamp}.json"));
            let found = read_snapshot(&t.core, &file).await.expect("snapshot");
            assert_eq!(found, expected);
        }
    });
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "changes the listed file in the test directory"
)]
fn a_guests_final_write_survives_pruning_from_an_older_listing() {
    let dir = ned_platform::test_tools::Scratch::new("session-final").expect("directory");
    let guest = Guest::default();
    let mut doc = SessionDoc::default();
    guest.write(&dir, doc.clone()).expect("first");
    let choice = snapshot_files(&dir, Some(guest_bytes)).expect("picker").remove(0);
    // An open file would see this edit too. The picker must already have its own bytes.
    std::fs::write(&choice.path, "{").expect("edit in place");
    let listed = snapshot_files(&dir, Some(guest_identity)).expect("prune candidates");
    doc.clean = true;
    guest.write(&dir, doc.clone()).expect("final");
    drop(guest);
    prune(listed, 0);

    let t = crate::server::tests::TestCore::new();
    tokio::task::LocalSet::new().block_on(&t.rt, async {
        assert_eq!(read_snapshot(&t.core, &choice.path).await.expect("kept"), doc);
        assert!(!choice.read(&t.core).await.expect("listed version").clean);
    });
    write_snapshot(&dir, 1, &doc).expect("fixed backup");
    let readable = snapshot_files::<EntryId>(&dir, Some(|_| Err(io::ErrorKind::PermissionDenied.into())))
        .expect("one failed guest does not hide the backup");
    assert_eq!(readable.len(), 1);
    assert_eq!(readable[0].path, dir.join("1.json"));
    prune(readable, 0);
    let current = snapshot_files(&dir, Some(guest_identity)).expect("current");
    assert_eq!(current.len(), 1);
    assert!(current[0].guest.is_some(), "an unreadable guest cannot be pruned");
    prune(current, 0);
    assert!(
        snapshot_files(&dir, Some(guest_identity))
            .expect("trimmed")
            .is_empty()
    );
}

#[test]
fn an_empty_scratch_cannot_clear_another_note() {
    let entry = |name: &str, text: Option<&str>| BufferEntry {
        name: name.to_owned(),
        kind: recipe::SCRATCH.into(),
        data: serde_json::json!({ "text": text }),
        ..BufferEntry::default()
    };
    let saved = SessionDoc {
        pid: std::process::id(),
        frames: vec![FrameRecord::default()],
        buffers: vec![entry("scratch", Some("")), entry("notes", Some("keep"))],
        ..SessionDoc::default()
    };
    let mut doc = saved.clone();
    doc.buffers.pop();
    assert!(!clears_scratch(&doc, &saved));
    doc.buffers.push(entry("notes", None));
    assert!(doc.is_empty());
    assert!(!clears_scratch(&doc, &saved));
    doc.buffers[1] = entry("notes", Some(""));
    assert!(clears_scratch(&doc, &saved));
}

#[test]
fn a_queued_save_checks_for_a_restore_before_and_after_the_wait() {
    use crate::buffer::{BufferKind, BufferSpec};
    use crate::files::FileBinding;

    let t = crate::server::tests::TestCore::new();
    let turn = t.update(|cx| {
        let ed = cx.editor();
        let file = ed.create_buffer(BufferSpec::new("notes", BufferKind::File));
        ed.buffers.get_mut(file).expect("notes").file = Some(FileBinding::default());
        let recorder = ed.ext.get_or_default::<Recorder>();
        recorder.started = true;
        Rc::clone(&recorder.turn)
    });
    tokio::task::LocalSet::new().block_on(&t.rt, async {
        let locked = turn.lock().await;
        let mut before = std::pin::pin!(save_now(&t.core, None));
        assert!(futures_util::poll!(before.as_mut()).is_pending());
        let restoring = pause(&t.core).expect("no restart");
        drop(locked);
        assert!(!before.await.expect("restore started while waiting"));

        let locked = turn.lock().await;
        let mut kept = SessionDoc::default();
        let mut during = Box::pin(save_into(&t.core, None, &mut kept));
        assert!(futures_util::poll!(during.as_mut()).is_pending());
        drop(restoring);
        t.drain();
        drop(locked);
        assert!(!during.await.expect("captured during restore"));
        assert!(!kept.is_empty(), "restart still has the capture");
        assert!(save_now(&t.core, None).await.expect("fresh capture"));
    });
}

#[test]
fn a_dropped_entry_leaves_the_space_and_unrepresentable_snapshots_fail() {
    let mut doc = SessionDoc {
        buffers: vec![BufferEntry {
            name: "gone".into(),
            kind: "plugin".into(),
            props: None,
            data: Json::Null,
        }],
        spaces: vec![SpaceRecord {
            name: "main".into(),
            buffers: vec!["gone".into()],
            tabs: Vec::new(),
            selected_tab: 0,
            worktree: Some(ned_platform::test_tools::not_unicode("a", "b").into()),
        }],
        ..SessionDoc::default()
    };
    drop_entries(&mut doc, vec![0]);
    assert!(doc.spaces[0].buffers.is_empty());
    assert!(snapshot_bytes(&doc).is_err());
}
