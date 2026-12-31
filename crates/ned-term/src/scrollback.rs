// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Persist scrollback as plain text. Register after the terminal session recipe
//! so its save and restore callbacks can be wrapped.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use futures_util::FutureExt;
use futures_util::future::{LocalBoxFuture, Shared};
use ned_base::{BufferId, CancelToken, JobId, SubId, TermId, ViewId};
use ned_core::cx::AsyncCx;
use ned_core::event::bus::{Scope, Subscription};
use ned_core::event::kinds::EventKind;
use ned_core::option::opt;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::session::doc::{DOC, SessionDoc};
use ned_core::session::recipe::{self, BufferRecipe, RestoreFn, Restoring, SaveFn, Saver};
use ned_core::session::record;
use ned_core::value::{Callback, Value};
use ned_core::{CmdError, Cx, Editor};
use ned_platform::fs::SaveRequest;
use ned_vt::{Screen, TerminalBackend};
use parking_lot::Mutex;
use serde_json::Value as Json;
use tokio::sync::oneshot;

use crate::manager;
use crate::record::TerminalShared;
use crate::session;
use crate::span::{self, Hold, Span};

ned_core::declare_options! {
    /// Whether the session keeps each terminal's history: on, a restored terminal shows the last rows its
    /// programs printed (5,000 at most) above its fresh shell, as plain text. Off by default, since the
    /// history holds whatever was printed, secrets included; it is kept in the state directory's
    /// `terminals/`, readable by the user alone, and an exit with the option off removes it.
    pub TERMINAL_SCROLLBACK: bool = "session.terminal_scrollback", default false, scopes GLOBAL,
        example true;
}

const DIR: &str = "terminals";

pub const MAX_ROWS: u32 = 5_000;

pub const MAX_BYTES: usize = 512 * 1024;

/// Keep protected histories even if they fall outside the newest files.
pub const KEPT_FILES: usize = 64;

pub const EXIT_WAIT: Duration = Duration::from_secs(2);

/// Restarts reset the sequence but keep the terminal ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Revision(JobId, u64);

/// A saved primary screen. An empty screen has a revision but no history to restore.
#[derive(Clone, Debug)]
struct Saved {
    seq: Revision,
    name: Option<Arc<str>>,
}

impl Saved {
    fn apply(self, data: &mut Json) {
        if let Json::Object(fields) = data {
            if let Some(name) = self.name {
                fields.insert("scrollback".into(), Json::String(name.to_string()));
            } else {
                fields.remove("scrollback");
            }
        }
    }
}

enum Job {
    Write {
        terminal: Arc<TerminalShared>,
        dir: PathBuf,
        guest: Option<Arc<record::Guest>>,
        name: Arc<str>,
        seq: Revision,
        saved: Arc<Mutex<Option<Saved>>>,
        done: oneshot::Sender<Result<Option<Saved>, String>>,
    },
    /// Wait for the last write. Only the owner also cleans up.
    Flush {
        state_dir: Option<PathBuf>,
        keep: usize,
        killed: Vec<Arc<str>>,
        protected: HashSet<Arc<str>>,
        done: Sender<std::io::Result<()>>,
    },
}

type HistoryWrite = Shared<LocalBoxFuture<'static, Result<Option<Saved>, String>>>;

struct Slot {
    name: Arc<str>,
    /// The file the terminal was restored from, which the session names until this run's is written.
    restored_from: Option<Arc<str>>,
    saved: Arc<Mutex<Option<Saved>>>,
    pending: Option<(Revision, HistoryWrite)>,
}

impl Slot {
    fn write_for(&self, seq: Revision) -> Option<HistoryWrite> {
        if let Some(saved) = self.saved.lock().as_ref().filter(|saved| saved.seq == seq) {
            return Some(
                futures_util::future::ready(Ok(Some(saved.clone())))
                    .boxed_local()
                    .shared(),
            );
        }
        let (pending, job) = self.pending.as_ref()?;
        (*pending == seq && job.peek().is_none()).then(|| job.clone())
    }

    fn named(&self) -> Option<Arc<str>> {
        self.saved
            .lock()
            .as_ref()
            .map_or_else(|| self.restored_from.clone(), |saved| saved.name.clone())
    }
}

#[derive(Default)]
struct Snapshots(RefCell<State>);

#[derive(Default)]
struct State {
    writer: Option<Sender<Job>>,
    files: HashMap<TermId, Slot>,
    run: Option<Arc<str>>,
    named: u64,
}

impl State {
    fn run(&mut self) -> Arc<str> {
        Arc::clone(self.run.get_or_insert_with(|| {
            let ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_millis());
            Arc::from(format!("{ms}-{}", std::process::id()))
        }))
    }

    fn slot(&mut self, restored_from: Option<Arc<str>>) -> Slot {
        let run = self.run();
        self.named += 1;
        Slot {
            name: Arc::from(format!("{run}-{}.txt", self.named)),
            restored_from,
            saved: Arc::default(),
            pending: None,
        }
    }

    /// A killed terminal's first write may still be queued when we collect files to remove.
    fn forget_killed(&mut self, live: &[TermId]) -> Vec<Arc<str>> {
        let mut gone = Vec::new();
        self.files.retain(|id, slot| {
            let alive = live.contains(id);
            if !alive && (slot.pending.is_some() || slot.saved.lock().is_some()) {
                gone.push(slot.name.clone());
            }
            alive
        });
        gone
    }

    fn send(&mut self, job: Job) {
        if self.writer.is_none() {
            let (tx, rx) = mpsc::channel();
            let spawned = ned_base::thread::builder()
                .name("ned-scrollback".into())
                .spawn(move || write_all(&rx));
            match spawned {
                Ok(_) => self.writer = Some(tx),
                Err(err) => tracing::warn!(target: "ned_term", "no terminal history writer: {err}"),
            }
        }
        if self.writer.as_ref().is_some_and(|tx| tx.send(job).is_err()) {
            self.writer = None;
        }
    }
}

fn enabled(ed: &Editor) -> bool {
    opt(ed, TERMINAL_SCROLLBACK, BufferId::default(), ViewId::default())
}

fn dir(ed: &Editor) -> Option<PathBuf> {
    ed.state_dir().map(|state| state.join(DIR))
}

/// A saved recipe must never select a path outside the history directory.
fn is_file_name(name: &str) -> bool {
    name.strip_suffix(".txt").is_some_and(|stem| {
        stem.bytes().next().is_some_and(|c| c.is_ascii_digit())
            && stem.bytes().all(|c| c.is_ascii_digit() || c == b'-')
    })
}

fn live(ed: &Editor) -> Vec<TermId> {
    manager::terminals(ed).iter().map(|(_, t)| t.id()).collect()
}

/// The buffer has its ID even while project trust holds up the launch and its manager entry.
fn terminal_id(ed: &Editor, b: BufferId) -> Option<TermId> {
    match ed.buffers.get(b)?.kind {
        ned_core::buffer::BufferKind::Terminal(id) => Some(id),
        _ => None,
    }
}

fn named(ed: &Editor, b: BufferId) -> Option<Arc<str>> {
    let id = terminal_id(ed, b)?;
    ed.ext.get::<Snapshots>()?.0.borrow().files.get(&id)?.named()
}

fn prepare(ed: &Editor, b: BufferId, mut data: Json) -> LocalBoxFuture<'static, Result<Json, String>> {
    let job = enabled(ed).then(|| schedule(ed, b)).flatten();
    async move {
        if let Some(job) = job
            && let Some(saved) = job.await?
        {
            saved.apply(&mut data);
        }
        Ok(data)
    }
    .boxed_local()
}

/// Share pending writes, but retry a failed write even if the output has not changed.
fn schedule(ed: &Editor, b: BufferId) -> Option<HistoryWrite> {
    let dir = dir(ed)?;
    let terminal = manager::terminal(ed, b)?;
    let mut state = ed.ext.get::<Snapshots>()?.0.borrow_mut();
    if !state.files.contains_key(&terminal.id()) {
        let slot = state.slot(None);
        state.files.insert(terminal.id(), slot);
    }
    let seq = Revision(terminal.job(), terminal.content_seq());
    let slot = state.files.get_mut(&terminal.id())?;
    if let Some(job) = slot.write_for(seq) {
        return Some(job);
    }
    let saved = Arc::clone(&slot.saved);
    let (done, result) = oneshot::channel();
    let name = slot.name.clone();
    let job = async move {
        result
            .await
            .map_err(|_| "The terminal history writer stopped".to_owned())?
    }
    .boxed_local()
    .shared();
    slot.pending = Some((seq, job.clone()));
    state.send(Job::Write {
        terminal,
        dir,
        guest: record::guest(ed),
        name,
        seq,
        saved,
        done,
    });
    Some(job)
}

#[expect(
    clippy::disallowed_methods,
    reason = "the writer's own thread waits for jobs, never the core or the UI"
)]
fn write_all(jobs: &Receiver<Job>) {
    jobs.iter().for_each(run_job);
}

fn run_job(job: Job) {
    match job {
        Job::Write {
            terminal,
            dir,
            guest,
            name,
            seq,
            saved,
            done,
        } => {
            let history = read_history(&terminal, MAX_ROWS);
            crate::pty_handler::after_reads(&terminal);
            let result = history.and_then(|text| {
                let Some(text) = text else {
                    return Ok(None);
                };
                // Older recipes may still name this run's file. A clear must empty it too.
                if !text.is_empty() || saved.lock().as_ref().is_some_and(|old| old.name.is_some()) {
                    let file = dir.join(&*name);
                    let failed = |err| format!("Cannot save terminal history {}: {err}", file.display());
                    if let (Some(guest), Some(state)) = (guest, dir.parent()) {
                        guest.protect_histories(state).map_err(failed)?;
                    }
                    let request = SaveRequest {
                        create_parents: true,
                        new_file_mode: Some(0o600),
                        replace_protected: true,
                        ..SaveRequest::default()
                    };
                    ned_platform::fs::atomic::save_named(&file, text.as_bytes(), &request).map_err(failed)?;
                }
                let revision = Saved {
                    seq,
                    name: (!text.is_empty()).then_some(name),
                };
                *saved.lock() = Some(revision.clone());
                Ok(Some(revision))
            });
            let _ = done.send(result);
        }
        Job::Flush {
            state_dir,
            keep,
            killed,
            protected,
            done,
        } => {
            let result = state_dir.map_or(Ok(()), |state| cleanup(&state, keep, killed, protected));
            let _ = done.send(result);
        }
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "runs on the writer's thread, never on the core"
)]
fn remove(file: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(file) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

/// Only scan guests if there is output to delete. A slow scan holds no session writer lock.
/// Check the guest list and the shared session again under that lock before removing anything.
#[expect(clippy::disallowed_methods, reason = "runs on the history writer")]
fn cleanup(
    state: &Path,
    keep: usize,
    killed: Vec<Arc<str>>,
    mut protected: HashSet<Arc<str>>,
) -> std::io::Result<()> {
    let since = Instant::now();
    let dir = state.join(DIR);
    let mut entries = Vec::new();
    for entry in ned_platform::fs::if_present(std::fs::read_dir(&dir))?
        .into_iter()
        .flatten()
    {
        let entry = entry?;
        if let Some(name) = entry.file_name().to_str().filter(|s| is_file_name(s)) {
            entries.push((entry, name.to_owned()));
        }
    }
    if entries.len() <= keep && killed.is_empty() {
        return Ok(());
    }
    let sort = keep > 0 && entries.len() > keep;
    let mut files = Vec::with_capacity(entries.len());
    for (entry, name) in entries {
        let at = if sort {
            entry.metadata()?.modified()?
        } else {
            UNIX_EPOCH
        };
        files.push((at, name));
    }
    if sort {
        files.sort_by_key(|(at, _)| std::cmp::Reverse(*at));
    }
    let killed: HashSet<_> = killed.into_iter().collect();
    let mut status = Ok(());
    let mut check = |scanned: Option<&HashSet<PathBuf>>, protected: &mut HashSet<Arc<str>>| {
        if since.elapsed() >= EXIT_WAIT {
            return None;
        }
        SessionDoc::with_saved(state, |recorded| {
            if ned_core::session::restore::other_running(recorded) {
                return None;
            }
            // Turning history off clears our own output. Another ned may still need its files.
            if keep > 0 || recorded.pid != std::process::id() {
                protect_histories(recorded, protected);
            }
            if !files.iter().enumerate().any(|(i, (_, name))| {
                (i >= keep || killed.contains(name.as_str())) && !protected.contains(name.as_str())
            }) {
                return None;
            }
            let locks = record::guest_locks(state).ok()?;
            if !locks.is_empty() && scanned.is_none() {
                return Some(locks);
            }
            if scanned.is_some_and(|seen| !locks.is_subset(seen)) {
                return None;
            }
            status = prune(&dir, &files, keep, &killed, protected, since);
            None
        })
        .flatten()
    };
    if let Some(locks) = check(None, &mut protected) {
        let mut held = Vec::new();
        for lock in &locks {
            let Ok(guard) = record::guest_histories(lock, |name| {
                protected.insert(Arc::from(name));
            }) else {
                return Ok(());
            };
            held.push(guard);
            if since.elapsed() >= EXIT_WAIT {
                return Ok(());
            }
        }
        let _ = check(Some(&locks), &mut protected);
    }
    status
}

/// A killed terminal counts towards the limit only if its output is still needed.
fn prune(
    dir: &Path,
    files: &[(SystemTime, String)],
    mut keep: usize,
    killed: &HashSet<Arc<str>>,
    protected: &HashSet<Arc<str>>,
    since: Instant,
) -> std::io::Result<()> {
    let mut status = Ok(());
    for (_, name) in files {
        if since.elapsed() >= EXIT_WAIT {
            break;
        }
        let killed = killed.contains(name.as_str());
        if protected.contains(name.as_str()) || (keep > 0 && !killed) {
            keep = keep.saturating_sub(1);
        } else if let Err(err) = remove(&dir.join(name)) {
            if killed {
                tracing::warn!(target: "ned_term", "a terminal's history stays: {err}");
            } else {
                status = Err(err);
            }
        }
    }
    status
}

/// An alternate screen must leave the saved history intact, even if the read restarts.
fn read_history(engine: &impl Hold, max_rows: u32) -> Result<Option<String>, String> {
    let text = span::read(engine, &CancelToken::never(), |vt| {
        let end = crate::text::clamp_row(vt.scrollbar().total);
        (vt.screen() == Screen::Primary).then(|| Span {
            rows: end.saturating_sub(max_rows)..end,
            cells: None,
            unwrap: true,
        })
    })
    .map_err(|err| err.to_string())?;
    Ok(text.map(|mut text| {
        text.truncate(text.trim_end().len());
        keep_tail(&mut text, MAX_BYTES);
        text
    }))
}

/// The cut can split a UTF-8 character. Resume only after a newline.
fn keep_tail(text: &mut String, max: usize) {
    if text.len() <= max {
        return;
    }
    let cut = text.len() - max;
    let start = text.as_bytes()[cut - 1..]
        .iter()
        .position(|&b| b == b'\n')
        .map_or(text.len(), |at| cut + at);
    text.drain(..start);
}

/// Strip controls so saved text cannot issue terminal commands.
fn history_bytes(text: &str) -> Vec<u8> {
    let mut rows = String::with_capacity(text.len() + text.len() / 32);
    for line in text.lines() {
        rows.extend(line.chars().filter(|c| *c == '\t' || !c.is_control()));
        rows.push_str("\r\n");
    }
    rows.into_bytes()
}

fn saved_name(data: &Json) -> Option<&str> {
    recipe::text_field(data, "scrollback").filter(|n| is_file_name(n))
}

fn protect_histories(recorded: &SessionDoc, protected: &mut HashSet<Arc<str>>) {
    for entry in &recorded.buffers {
        if let Some(name) = saved_name(&entry.data) {
            protected.insert(Arc::from(name));
        }
    }
}

pub(crate) async fn restored_rows(core: &AsyncCx, data: &Json) -> Option<Vec<u8>> {
    let name = saved_name(data)?;
    let dir = core
        .read(|r| enabled(r.editor()).then(|| dir(r.editor())).flatten())
        .ok()
        .flatten()?;
    let limit = u64::try_from(2 * MAX_BYTES).unwrap_or(u64::MAX);
    let bytes = match core.services().vfs.read_max(&dir.join(name), limit).await {
        Ok(bytes) => bytes,
        Err(err) => {
            let _ = core.update(|cx| {
                cx.editor()
                    .message(format!("Could not restore terminal history {name}: {err}"))
            });
            return None;
        }
    };
    Some(history_bytes(&String::from_utf8_lossy(&bytes)))
}

fn save_with_history(save: SaveFn) -> SaveFn {
    Rc::new(move |ed, b| {
        let mut data = save(ed, b)?;
        if enabled(ed)
            && let Some(name) = named(ed, b)
            && let Json::Object(fields) = &mut data
        {
            fields.insert("scrollback".into(), Json::String(name.to_string()));
        }
        Some(data)
    })
}

fn remember_history(ed: &Editor, b: BufferId, name: Arc<str>) {
    if let Some(id) = terminal_id(ed, b)
        && let Some(snapshots) = ed.ext.get::<Snapshots>()
    {
        let mut state = snapshots.0.borrow_mut();
        let slot = state.slot(Some(name));
        state.files.insert(id, slot);
    }
}

fn restore_with_history(restore: RestoreFn) -> RestoreFn {
    Rc::new(move |core: AsyncCx, what: Restoring| {
        let restore = Rc::clone(&restore);
        Box::pin(async move {
            let name: Option<Arc<str>> = saved_name(&what.data).map(Arc::from);
            let b = restore(core.clone(), what).await?;
            if let Some(name) = name {
                let _ = core.update(|cx| {
                    let ed = cx.editor();
                    if enabled(ed) {
                        remember_history(ed, b, name);
                    }
                });
            }
            Ok(b)
        })
    })
}

/// An editor sharing the directory with a running ned leaves pruning to that instance.
fn at_exit(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    let store = cx.services().store.document::<SessionDoc>(DOC);
    let ed = cx.editor();
    let Some(state_dir) = ed.state_dir().map(Path::to_path_buf) else {
        return Ok(Value::Nil);
    };
    let on = enabled(ed);
    if on {
        for (b, _) in manager::terminals(ed) {
            if recipe::recipe_for(ed, b).is_some_and(|r| r.kind.as_ref() == session::KIND) {
                drop(schedule(ed, b));
            }
        }
    }
    let Some(mut state) = ed.ext.get::<Snapshots>().map(|s| s.0.borrow_mut()) else {
        return Ok(Value::Nil);
    };
    let cleanup = !record::is_guest(ed);
    if !cleanup && state.writer.is_none() {
        return Ok(Value::Nil);
    }
    let mut protected = HashSet::new();
    let (keep, killed) = if on && cleanup {
        if state.writer.is_none() {
            return Ok(Value::Nil);
        }
        // A save may still be queued. A restored terminal can still name its older history.
        protect_histories(&store.get(), &mut protected);
        let live = live(ed);
        for id in &live {
            if let Some(slot) = state.files.get(id) {
                protected.insert(slot.name.clone());
                protected.extend(slot.named());
            }
        }
        (KEPT_FILES, state.forget_killed(&live))
    } else {
        (0, Vec::new())
    };
    let (done, finished) = mpsc::channel();
    state.send(Job::Flush {
        state_dir: cleanup.then_some(state_dir),
        keep,
        killed,
        protected,
        done,
    });
    drop(state);
    wait_for_writer(&finished)
        .map_err(|err| CmdError::user(format!("Terminal history cleanup incomplete: {err}")))?;
    Ok(Value::Nil)
}

#[expect(
    clippy::disallowed_methods,
    reason = "the exit waits for the last history writes as the stores' exit flush does, bounded"
)]
fn wait_for_writer(finished: &Receiver<std::io::Result<()>>) -> Result<(), String> {
    finished
        .recv_timeout(EXIT_WAIT)
        .map_err(|err| err.to_string())?
        .map_err(|err| err.to_string())
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    reg.editor().ext.get_or_default::<Snapshots>();
    if let Some(terminals) = recipe::by_kind(reg.editor(), session::KIND)
        && let Saver::Rust(save) = &terminals.save
    {
        let save = save_with_history(Rc::clone(save));
        let restore = restore_with_history(Rc::clone(&terminals.restore));
        recipe::define(
            reg,
            BufferRecipe {
                save: Saver::WithFiles {
                    current: save,
                    prepare,
                },
                restore,
                ..terminals
            },
        );
    }
    let owner = reg.unit();
    reg.on(Subscription {
        id: SubId::default(),
        kind: EventKind::Exit,
        // Finish the history files before the session captures their names.
        priority: 1,
        scope: Scope::Global,
        once: false,
        is_async: false,
        callback: Callback::Rust(Rc::new(at_exit)),
        owner,
    });
    Ok(())
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "the tests write and prune a scratch directory"
)]
mod tests {
    use super::*;

    #[test]
    fn file_names_stay_in_the_directory() {
        assert!(is_file_name("1763380000000-4242-3.txt"));
        for name in ["../x.txt", "a/1.txt", "1.json", ".txt", "-1.txt", "x-1.txt"] {
            assert!(!is_file_name(name), "{name}");
        }
    }

    #[test]
    fn the_session_names_the_restored_file_until_this_runs_is_written() {
        let mut slot = Slot {
            name: Arc::from("2-2-1.txt"),
            restored_from: Some(Arc::from("1-1-1.txt")),
            saved: Arc::default(),
            pending: None,
        };
        assert_eq!(
            slot.named().as_deref(),
            Some("1-1-1.txt"),
            "a full-screen program at the save"
        );
        let pending = futures_util::future::ready(Err("write failed".to_owned()))
            .boxed_local()
            .shared();
        slot.pending = Some((Revision(JobId::default(), 7), pending));
        assert_eq!(
            slot.named().as_deref(),
            Some("1-1-1.txt"),
            "queued or failed writes keep the restored history"
        );
        *slot.saved.lock() = Some(Saved {
            seq: Revision(JobId::default(), 7),
            name: Some(slot.name.clone()),
        });
        assert_eq!(slot.named().as_deref(), Some("2-2-1.txt"));
        slot.restored_from = None;
        *slot.saved.lock() = None;
        assert_eq!(
            slot.named(),
            None,
            "a new terminal names no file before its first write"
        );
    }

    #[test]
    fn a_restart_with_the_same_counter_needs_its_own_write() {
        let mut jobs = slotmap::SlotMap::<JobId, ()>::with_key();
        let a = Revision(jobs.insert(()), 4);
        let b = Revision(jobs.insert(()), 4);
        let mut slot = State::default().slot(None);
        slot.pending = Some((a, futures_util::future::pending().boxed_local().shared()));
        assert!(slot.write_for(a).is_some());
        assert!(slot.write_for(b).is_none());
        *slot.saved.lock() = Some(Saved {
            seq: a,
            name: Some(slot.name.clone()),
        });
        assert_ne!(slot.saved.lock().as_ref().map(|s| s.seq), Some(b));
        assert_eq!(
            slot.named(),
            Some(slot.name.clone()),
            "the old history stays available"
        );
    }

    #[test]
    fn a_disconnected_history_writer_is_not_a_completed_flush() {
        let (tx, rx) = mpsc::channel();
        drop(tx);
        assert!(wait_for_writer(&rx).is_err());
    }

    // Another test's child can hold the lock for a moment. Cleanup then skips and runs again later.
    fn until_gone(file: &Path, mut clean: impl FnMut()) {
        let start = std::time::Instant::now();
        while file.exists() && start.elapsed() < Duration::from_secs(5) {
            clean();
            std::thread::yield_now();
        }
    }

    #[test]
    fn cleanup_checks_the_session_after_the_last_write_before_removing_any_file() {
        let state = ned_platform::test_tools::Scratch::new("scrollback-session").unwrap();
        let session = state.join(DOC).with_extension("json");
        std::fs::create_dir_all(session.parent().unwrap()).unwrap();
        let dir = state.join(DIR);
        std::fs::create_dir(&dir).unwrap();
        let saved = dir.join("1-1-1.txt");
        let unused = dir.join("1-1-2.txt");
        let killed = || vec![Arc::from("1-1-1.txt"), Arc::from("1-1-2.txt")];
        for file in [&saved, &unused] {
            std::fs::write(file, "output").unwrap();
        }
        cleanup(&state, KEPT_FILES, killed(), HashSet::new()).unwrap();
        assert!(saved.exists() && unused.exists(), "missing session");
        std::fs::write(&session, "{").unwrap();
        cleanup(&state, 0, Vec::new(), HashSet::new()).unwrap();
        assert!(saved.exists() && unused.exists(), "unreadable session");
        assert_eq!(std::fs::read_to_string(&session).unwrap(), "{");

        let flush = || {
            let (done, finished) = mpsc::channel();
            let job = Job::Flush {
                state_dir: Some(state.to_path_buf()),
                keep: KEPT_FILES,
                killed: killed(),
                protected: HashSet::new(),
                done,
            };
            (job, finished)
        };
        let mut queued = Some(flush());
        let mut newer = serde_json::json!({
            "format": "ned.session", "version": 1, "clean": true, "pid": std::process::id() + 1,
            "buffers": [{"kind": "terminal", "name": "shell", "data": {"scrollback": "1-1-1.txt"}}]
        });
        std::fs::write(&session, newer.to_string()).unwrap();
        until_gone(&unused, || {
            let (job, finished) = queued.take().unwrap_or_else(flush);
            run_job(job);
            wait_for_writer(&finished).unwrap();
        });
        assert!(saved.exists() && !unused.exists(), "killed terminals");
        std::fs::write(&unused, "output").unwrap();
        let prune_all = || cleanup(&state, 0, Vec::new(), HashSet::new()).unwrap();
        until_gone(&unused, prune_all);
        assert!(saved.exists() && !unused.exists(), "pruning with the option off");
        newer["pid"] = std::process::id().into();
        std::fs::write(&session, newer.to_string()).unwrap();
        until_gone(&saved, prune_all);
        assert!(!saved.exists(), "turning history off clears our own output");
    }

    #[test]
    fn cleanup_keeps_guest_output_before_and_after_its_snapshot_is_published() {
        let state = ned_platform::test_tools::Scratch::new("scrollback-guest").unwrap();
        let guest = record::Guest::default();
        guest.protect_histories(&state).unwrap();
        let shared = serde_json::json!({"format": "ned.session", "version": 1, "clean": true});
        std::fs::write(state.join(DOC).with_extension("json"), shared.to_string()).unwrap();
        let dir = state.join(DIR);
        std::fs::create_dir(&dir).unwrap();
        let output = dir.join("1-2-3.txt");
        std::fs::write(&output, "guest output").unwrap();
        let clean = || cleanup(&state, 0, Vec::new(), HashSet::new()).unwrap();
        clean();
        assert!(output.exists(), "the first recording is still in progress");
        let lock = std::fs::read_dir(state.join(record::SNAPSHOT_DIR))
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        let path = lock.path().with_extension("json");
        let doc = serde_json::json!({
            "buffers": [{"name": "shell", "kind": "terminal", "data": {"scrollback": "1-2-3.txt"}}]
        });
        std::fs::write(&path, doc.to_string()).unwrap();
        drop(guest);
        // Taking the guest lock consumes a stale handoff. With no candidates it stays untouched.
        let stale = path.with_extension("starting");
        std::fs::write(&stale, u32::MAX.to_string()).unwrap();
        cleanup(&state, KEPT_FILES, Vec::new(), HashSet::new()).unwrap();
        assert!(stale.exists());
        let unused = dir.join("1-2-4.txt");
        std::fs::write(&unused, "old output").unwrap();
        until_gone(&unused, clean);
        assert!(output.exists() && !unused.exists());
        assert!(!stale.exists());
        std::fs::write(&path, "{").unwrap();
        clean();
        assert!(output.exists(), "an incomplete list cannot justify deletion");
    }

    #[test]
    fn a_long_history_keeps_whole_last_lines_of_any_characters() {
        let line = "─".repeat(40);
        let mut text = vec![line.as_str(); 5_000].join("\n");
        keep_tail(&mut text, MAX_BYTES);
        assert!(text.len() <= MAX_BYTES && text.len() > MAX_BYTES - line.len() - 1);
        assert!(
            text.starts_with('─') && text.lines().all(|l| l == line),
            "whole lines"
        );
        let mut exact = String::from("a\nxyz");
        keep_tail(&mut exact, 3);
        assert_eq!(exact, "xyz");
        let mut short = String::from("é\nà");
        keep_tail(&mut short, 4);
        assert_eq!(short, "à", "a cut inside a character moves to the next line");
    }

    #[cfg(feature = "ghostty")]
    mod engine {
        use ned_vt::{Backend, Effects};

        use super::*;

        impl Hold for RefCell<Backend> {
            fn hold<R>(&self, f: impl FnOnce(&mut Backend) -> R) -> R {
                f(&mut self.borrow_mut())
            }
        }

        fn engine() -> RefCell<Backend> {
            RefCell::new(Backend::new(&ned_vt::TermConfig::default()).expect("an engine"))
        }

        fn print(engine: &RefCell<Backend>, text: &str) {
            engine.hold(|vt| vt.feed(text.as_bytes(), &mut Effects::default()));
        }

        fn feed_history(engine: &RefCell<Backend>, text: &str) {
            let rows = history_bytes(text);
            engine.hold(|vt| vt.feed(&rows, &mut Effects::default()));
        }

        struct Printing {
            engine: RefCell<Backend>,
            printed: std::cell::Cell<u32>,
            per_hold: u32,
        }

        impl Printing {
            fn print(&self, rows: u32) {
                let from = self.printed.get();
                self.printed.set(from + rows);
                let text: String = (from..from + rows).map(|n| format!("{n}\r\n")).collect();
                print(&self.engine, &text);
            }
        }

        impl Hold for Printing {
            fn hold<R>(&self, f: impl FnOnce(&mut Backend) -> R) -> R {
                let result = self.engine.hold(f);
                self.print(self.per_hold);
                result
            }
        }

        #[test]
        fn output_that_prunes_during_a_read_leaves_no_gap() {
            let config = ned_vt::TermConfig {
                scrollback_bytes: 262_144,
                ..ned_vt::TermConfig::default()
            };
            // The slowest leaves the read alone, the next prunes rows it has not reached, the last all of them.
            for per_hold in [1, 200, 3_000] {
                let program = Printing {
                    engine: RefCell::new(Backend::new(&config).expect("an engine")),
                    printed: std::cell::Cell::default(),
                    per_hold,
                };
                program.print(20_000);
                let text = read_history(&program, MAX_ROWS).expect("read").expect("text");
                let rows: Vec<u32> = text.lines().map(|line| line.parse().expect("a number")).collect();
                assert!(rows.len() > 100, "{} rows", rows.len());
                assert!(
                    rows.windows(2).all(|pair| pair[1] == pair[0] + 1),
                    "{per_hold} rows printed per hold leave a gap"
                );
                assert!(rows.last() >= Some(&19_999), "to the last row there was");
            }
        }

        #[test]
        fn a_cleared_terminal_is_saved_as_empty() {
            let h = ned_app::headless::Harness::new(Default::default()).expect("an editor");
            let terminal = crate::record::tests::terminal(
                h.core().services().rt.clone(),
                ned_core::term::TermWaker::inert(),
            );
            let dir = h.path("histories");
            let mut slot = State::default().slot(None);
            let file = dir.join(&*slot.name);
            let save = |slot: &Slot, n| {
                let (done, mut result) = oneshot::channel();
                run_job(Job::Write {
                    terminal: Arc::clone(&terminal),
                    dir: dir.clone(),
                    guest: None,
                    name: slot.name.clone(),
                    seq: Revision(JobId::default(), n),
                    saved: Arc::clone(&slot.saved),
                    done,
                });
                result.try_recv().expect("an answer").expect("saved")
            };
            let feed =
                |text: &str| terminal.with_backend(|vt| vt.feed(text.as_bytes(), &mut Effects::default()));
            let blank = save(&slot, 1).expect("an empty primary screen");
            assert!(blank.name.is_none());
            assert!(!file.exists() && slot.named().is_none());
            feed("a secret\r\n");
            let mut recipe = serde_json::json!({});
            save(&slot, 2).expect("a history").apply(&mut recipe);
            assert_eq!(saved_name(&recipe), Some(&*slot.name));
            assert_eq!(std::fs::read_to_string(&file).expect("the file"), "a secret");
            feed("\x1b[?1049hfull screen");
            assert!(
                save(&slot, 3).is_none(),
                "a full-screen program keeps the history saved so far"
            );
            assert_eq!(std::fs::read_to_string(&file).expect("the file"), "a secret");
            feed("\x1b[?1049l\x1b[2J\x1b[3J\x1b[H");
            let cleared = save(&slot, 4).expect("the clear is saved");
            assert_eq!(cleared.seq, Revision(JobId::default(), 4));
            // The writer can finish between taking the recipe and preparing it for disk.
            let completed = slot
                .write_for(cleared.seq)
                .expect("the writer recorded this revision");
            let Some(Ok(Some(saved))) = completed.now_or_never() else {
                panic!("the cleared revision must be available at once");
            };
            saved.apply(&mut recipe);
            assert_eq!(saved_name(&recipe), None);
            assert_eq!(std::fs::read_to_string(&file).expect("the file"), "");
            assert_eq!(slot.named(), None, "the next recipe omits the cleared history");
            slot = State::default().slot(Some(Arc::from("1-1-1.txt")));
            assert!(save(&slot, 5).expect("a clear").name.is_none());
            assert_eq!(slot.named(), None);
        }

        #[test]
        fn a_file_never_feeds_sequences() {
            let new = engine();
            feed_history(&new, "plain\n\x1b]52;c;c2VjcmV0\x07evil\x1b[2J\ttab");
            let text = read_history(&new, MAX_ROWS).expect("read").expect("the text");
            assert!(text.starts_with("plain\n]52;c;c2VjcmV0evil[2J"), "{text:?}");
            assert!(text.ends_with("tab"), "{text:?}");
        }
    }
}
