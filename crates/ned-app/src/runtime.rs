// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! GUI core thread startup and shutdown. Signal-driven exits skip interactive prompts.

use std::future::Future;
use std::io;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use futures_util::FutureExt;
use futures_util::future::{LocalBoxFuture, join_all};
use ned_base::trace::{self, PanicReport};
use ned_base::{BufferId, CancelToken, ErrorKind, InterruptState, Kinded, Role, ViewId, spawn_named};
use ned_core::AsyncCx;
use ned_core::buffer::lifecycle::{Unsaved, keep_all_unsaved};
use ned_core::command::args::cancellable;
use ned_core::command::{
    ArgSpec, ArgValue, Args, CmdError, CmdFlags, CmdResult, CommandDef, Handler, Invocation, InvokeOrigin,
};
use ned_core::cx::Cx;
use ned_core::edit_session::go_to;
use ned_core::editor::Editor;
use ned_core::event::{self, EventKind};
use ned_core::files::save::{save_some, writes_ended, writing};
use ned_core::files::{marks, recover, visit};
use ned_core::keymap::KeySeq;
use ned_core::list::editable;
use ned_core::option::opt;
use ned_core::prompt::Asker;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::{CoreSender, EXIT_COMMAND, TaskScope};
use ned_core::server::{self, End};
use ned_core::session;
use ned_core::syntax::barrier::await_first_highlight;
use ned_core::syntax::languages::{languages, prepare};
use ned_core::value::Value;
use ned_core::view::Dedication;
use ned_core::view::frame::FIRST_FRAME_DEADLINE_MS;
use ned_display::{CorePhase, InputSender, LifecycleEvent, QuitSource, Rgba, UiMsg, WeakInputSender};
use ned_layout::Top;
use ned_lua::unit::{self, UnitOptions, UnitReport};
use ned_platform::proc::{Termination, TerminationSignal, die_of};
use ned_platform::watch::DEFAULT_MAX_WATCHES;
use ned_proc::Jobs;
use ned_text::Selection;
use tokio::runtime::Runtime;
use tokio::task::LocalSet;

use crate::assemble::{self, AssembleError, CoreParts};
use crate::features::FEATURES;
use crate::server::{self as srv, Ending};

/// Recovery writes and service shutdown share this deadline.
pub const EXIT_DEADLINE: Duration = Duration::from_secs(2);

/// Runaway Lua cannot read the exit request until interrupted.
pub const INTERRUPT_EVERY: Duration = Duration::from_millis(100);

pub const SERVICE_WORKERS: usize = 4;

/// Benchmarks and core thread tests use the GUI's worker count.
pub fn services_runtime() -> io::Result<Runtime> {
    services_runtime_with(SERVICE_WORKERS)
}

/// The harness runs many editors at once with smaller worker pools.
pub fn services_runtime_with(workers: usize) -> io::Result<Runtime> {
    let next = AtomicUsize::new(0);
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .thread_stack_size(ned_base::thread::STACK_SIZE)
        .thread_name_fn(move || format!("ned-io-{}", next.fetch_add(1, Ordering::Relaxed)))
        .enable_all()
        .build()
}

pub use ned_core::editor::StartupInfo;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StartupPlan {
    pub info: StartupInfo,
    /// Visit absolute paths in order. Startup errors can replace the last file with `Messages`.
    pub files: Vec<StartupFile>,
    pub notice: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartupFile {
    pub path: PathBuf,
    /// The 0-based line and UTF-16 column of its point; `None` keeps the point a visit gives it.
    pub at: Option<(u32, u32)>,
}

impl From<PathBuf> for StartupFile {
    fn from(path: PathBuf) -> StartupFile {
        StartupFile { path, at: None }
    }
}

#[derive(Debug)]
pub struct StartupReport {
    pub units: Vec<UnitReport>,
    /// From the core thread's start to `startup.done`.
    pub elapsed: Duration,
}

impl StartupReport {
    pub fn ok(&self) -> bool {
        self.units.iter().all(UnitReport::ok)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CoreFailure {
    #[error("cannot start the core's runtime: {0}")]
    Runtime(#[source] io::Error),
    #[error("cannot assemble the editor: {0}")]
    Assemble(#[from] AssembleError),
    #[error("the core thread panicked: {0}")]
    Panicked(PanicReport),
}

impl Kinded for CoreFailure {
    fn kind(&self) -> ErrorKind {
        match self {
            CoreFailure::Runtime(err) => ErrorKind::of_io(err),
            CoreFailure::Assemble(err) => err.kind(),
            CoreFailure::Panicked(_) => ErrorKind::Internal,
        }
    }
}

/// Load `settings.toml` before window creation even in safe mode. Only `-Q` skips it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct EarlyOptions {
    pub values: Vec<(Arc<str>, Value)>,
    /// The theme's default background, which the window clears to before the first frame.
    pub background: Option<Rgba>,
}

impl EarlyOptions {
    pub fn get(&self, name: &str) -> Option<&Value> {
        self.values.iter().find(|(n, _)| &**n == name).map(|(_, v)| v)
    }
}

/// Callbacks to the binary, each called at most once on the core thread.
pub struct CoreHooks {
    /// The early configuration is known: the UI may create its window with it.
    pub early: Box<dyn FnOnce(&EarlyOptions) + Send>,
    /// `startup.done`: the startup files ran and the command line's files were visited.
    pub started: Box<dyn FnOnce(&StartupReport) + Send>,
    /// Called even after a panic so the UI can exit or offer rescue copies.
    pub exited: Box<dyn FnOnce(Result<(), CoreFailure>) + Send>,
}

impl std::fmt::Debug for CoreHooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CoreHooks").finish_non_exhaustive()
    }
}

#[derive(Debug)]
pub struct CoreInit {
    pub parts: CoreParts,
    pub startup: StartupPlan,
    pub hooks: CoreHooks,
}

pub fn spawn_core(init: CoreInit) -> io::Result<JoinHandle<()>> {
    spawn_named("ned-core".to_owned(), Role::Core, move || {
        let CoreInit {
            parts,
            startup,
            hooks:
                CoreHooks {
                    early,
                    started,
                    exited,
                },
        } = init;
        let ended = trace::catch(|| run_core(parts, startup, early, started))
            .unwrap_or_else(|panic| Err(CoreFailure::Panicked(panic)));
        if let Err(failure) = &ended {
            tracing::error!(target: "ned_app", "{failure}");
        }
        exited(ended);
    })
}

fn run_core(
    parts: CoreParts,
    startup: StartupPlan,
    early: Box<dyn FnOnce(&EarlyOptions) + Send>,
    started: Box<dyn FnOnce(&StartupReport) + Send>,
) -> Result<(), CoreFailure> {
    let since = Instant::now();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(CoreFailure::Runtime)?;
    let config = parts.dirs.config().to_path_buf();
    let local = LocalSet::new();
    let core_loop = local.block_on(&rt, async { assemble::build_core(parts) })?;
    let core = core_loop.core().clone();
    let _ = core.update(|cx| cx.editor().ext.insert(startup.info));
    // Before the first publish: a daemon's first snapshot is already windowless.
    let _ = core.update(srv::at_start);
    // Pause before the first command so a restart waits for restored buffers and unsaved text.
    let restoring = (!startup.info.bare)
        .then(|| core.update(session::record::pause_now).ok())
        .flatten();
    let early_units = local.block_on(&rt, early_config(&core, startup.info, &config));
    early(&early_options(&core));
    // `core.spawn` needs the core's LocalSet to be active.
    local.block_on(&rt, async {
        core.spawn(
            TaskScope::Detached,
            "startup",
            run_startup(
                core.clone(),
                startup,
                config,
                since,
                early_units,
                started,
                restoring,
            ),
        );
        core_loop.run().await;
        let _ = core.update(|cx| {
            decide_end(cx);
            server::exit_begun(cx);
        });
        exit_sequence(&core).await;
    });
    Ok(())
}

async fn run_startup(
    core: AsyncCx,
    plan: StartupPlan,
    config: PathBuf,
    since: Instant,
    mut units: Vec<UnitReport>,
    started: Box<dyn FnOnce(&StartupReport) + Send>,
    restoring: Option<session::record::Paused>,
) {
    prepare_languages(&core, &plan.files);
    startup_lua(&core, plan.info, &config, &mut units).await;
    unit::finish_startup_keymaps(&core, &mut units).await;
    if !plan.files.is_empty() {
        let listening = core.update(ned_api::server::before_visits);
        // The listener exports SSH_ASKPASS before it reports readiness.
        if plan
            .files
            .iter()
            .any(|file| ned_platform::fs::ssh::is_remote(&file.path))
            && let Ok(Ok(Some(api))) = listening
        {
            let _ = api.ready().await;
        }
    }
    visit_startup_files(&core, &plan.files).await;
    let deadline = core
        .read(|r| {
            opt(
                r.editor(),
                FIRST_FRAME_DEADLINE_MS,
                BufferId::default(),
                ViewId::default(),
            )
        })
        .unwrap_or(400);
    let left = Duration::from_millis(u64::from(deadline)).saturating_sub(since.elapsed());
    await_first_highlight(&core, left).await;
    if !units.iter().all(UnitReport::ok) {
        show_first_error(&core);
    }
    // No task holds an editor borrow between polls, so this update cannot conflict.
    let _ = core.update(|cx| {
        if let Some(notice) = plan.notice {
            cx.editor().message(notice);
        }
        // The UI waits for the configured editor's first snapshot unless its deadline passes first.
        cx.editor().set_phase(CorePhase::Running);
        srv::reconcile_autostart(cx);
        cx.emit(EventKind::StartupDone, None, Vec::new());
    });
    started(&StartupReport {
        units,
        elapsed: since.elapsed(),
    });
    core.idle().await;
    let _ = core.update(|cx| cx.emit(EventKind::StartupIdle, None, Vec::new()));
    core.spawn(TaskScope::Detached, "stores", load_stores(core.clone()));
    core.spawn(
        TaskScope::Detached,
        "store problems",
        say_store_problems(core.clone()),
    );
    core.spawn(
        TaskScope::Detached,
        "server.recover",
        srv::after_start(core.clone(), restoring),
    );
}

/// Compile queries alongside startup files so the first frame can show highlights.
fn prepare_languages(core: &AsyncCx, files: &[StartupFile]) {
    let mut ids = core
        .read(|r| {
            let known = languages(r.editor());
            files
                .iter()
                .filter_map(|file| known.for_file(&file.path, ""))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    ids.sort_unstable();
    ids.dedup();
    for id in ids {
        let task = core.clone();
        core.spawn(TaskScope::Detached, "startup.prepare_language", async move {
            // A grammar that cannot load says so when its buffer parses.
            let _ = prepare(&task, id).await;
        });
    }
}

pub(crate) async fn early_config(core: &AsyncCx, info: StartupInfo, config: &Path) -> Vec<UnitReport> {
    if info.bare {
        Vec::new()
    } else {
        unit::run_settings(core, config).await.into_iter().collect()
    }
}

/// Run the scheme chosen by settings before user code can change it. Both the GUI and
/// `--check-config` finish keymap checks afterwards. Only the checker waits for package loaders.
pub(crate) async fn startup_lua(
    core: &AsyncCx,
    info: StartupInfo,
    config: &Path,
    units: &mut Vec<UnitReport>,
) {
    let _ = core.update(|cx| unit::defer_keymap_checks(cx.editor()));
    units.extend(unit::run_scheme(core, info.user_code()));
    if info.user_code() {
        units.extend(unit::run_init(core, config, &UnitOptions::startup()).await);
    }
    unit::finish_command_settings(core, units);
}

/// Use the previous background while the window loads the cached theme.
fn early_options(core: &AsyncCx) -> EarlyOptions {
    core.read(|r| {
        let ed = r.editor();
        EarlyOptions {
            values: unit::early_options(ed),
            background: ned_core::view::frame::first_background(ed),
        }
    })
    .unwrap_or_default()
}

const WARNING_TAG: &str = "[ned][warning]";

/// Defer large histories until idle unless first use triggers an earlier load.
async fn load_stores(core: AsyncCx) {
    let store = core.services().store.clone();
    let loaded = store.load_all().await;
    let warnings: Vec<String> = loaded
        .read_only
        .iter()
        .map(|file| format!("{WARNING_TAG} {file} is from a newer ned; changes will not be saved"))
        .chain(loaded.renamed_corrupt.iter().map(|aside| {
            format!(
                "{WARNING_TAG} a corrupt state file was kept aside as {}",
                aside.display()
            )
        }))
        .collect();
    if warnings.is_empty() {
        return;
    }
    let _ = core.update(|cx| {
        for warning in warnings {
            cx.editor().message(warning);
        }
    });
}

/// Report a persistent store error only once, until the next success.
async fn say_store_problems(core: AsyncCx) {
    let store = core.services().store.clone();
    loop {
        let problems = store.problems().await;
        let said = core.update(|cx| {
            for problem in problems {
                cx.editor().message(format!("{WARNING_TAG} {problem}"));
            }
        });
        if said.is_err() {
            return;
        }
    }
}

/// Apply the command line last, before queued keys can edit the restored window.
pub(crate) async fn visit_startup_files(core: &AsyncCx, files: &[StartupFile]) {
    if files.is_empty() {
        return;
    }
    let _input = session::restore::before_startup_files(core).await;
    for file in files {
        if let Err(err) = visit_file(core, file).await {
            let _ = core.update(|cx| {
                let ed = cx.editor();
                ed.ext.insert(ned_api::server::StartupFilesFailed);
                ed.report_error(&file.path.display().to_string(), &err);
            });
        }
    }
}

async fn visit_file(core: &AsyncCx, file: &StartupFile) -> Result<(), CmdError> {
    let path = file.path.as_path();
    let view = core
        .read(|r| session::restore::startup_window(r.editor()))?
        .ok_or(CmdError::Cancelled)?;
    let cancel = CancelToken::quit_scoped(&core.services().interrupt.quit);
    let Some((line, col)) = file.at else {
        return visit::find_named(core, view, path, &cancel).await.map(drop);
    };
    let (file, _) = ned_core::files::location::resolve(core, path, &cancel).await?;
    let (buffer, shown) = visit::find_shown(core, view, file, &cancel).await?;
    visit::wait_loaded(core, buffer, &cancel).await?;
    core.update(|cx| go_to(cx.editor(), shown, buffer, line, col))?;
    Ok(())
}

const ERROR_TAG: &str = "[ned][error]";

fn show_first_error(core: &AsyncCx) {
    ned_core::runtime::CoreLoop::sync_messages(core);
    let _ = core.update(|cx| {
        let ed = cx.editor();
        let (Some(messages), Some(view)) = (
            ed.messages.buffer,
            ed.focused_frame()
                .and_then(|frame| ed.frames.get(frame)?.tab().map(|tab| tab.selected)),
        ) else {
            return;
        };
        let view = ed.show_buffer(view, messages);
        let line = first_error(ed).map_or(0, |(_, line)| line);
        let Some(at) = ed.buffers.get(messages).map(|b| b.text().line_range(line).start) else {
            return;
        };
        if let Some(window) = ed.views.get_mut(view) {
            window.dedicated = Dedication::None;
            window.sels.set(0, Selection::at(at));
            window.layout.set_top(Top {
                block: line,
                row: 0,
                px: 0,
            });
        }
    });
}

fn first_error(ed: &Editor) -> Option<(BufferId, u32)> {
    let messages = ed.messages.buffer?;
    let text = ed.buffers.get(messages)?.text();
    let line = (0..text.line_count())
        .find(|line| text.slice(text.line_range(*line)).to_cow().starts_with(ERROR_TAG))?;
    Some((messages, line))
}

/// A restart and a windowless client exit already secured their recovery copies.
pub(crate) async fn exit_sequence(core: &AsyncCx) {
    let since = Instant::now();
    let ending = core
        .update(|cx| cx.editor().ext.remove::<Ending>())
        .ok()
        .flatten()
        .unwrap_or_default();
    // Signals bypass the normal wait for saves. Give pending writes a bounded head start.
    if !ending.recovered {
        let _ = tokio::time::timeout(EXIT_DEADLINE / 4, writes_ended(core)).await;
    }
    // -Q reads and writes no state: its unsaved text is not kept either.
    let bare = srv::bare(core);
    if let Some(mut restart) = ending.restart {
        if !bare {
            restart.kept = session_for_restart(core, restart.kept).await;
            restart.guest = core.read(|r| session::record::guest(r.editor())).ok().flatten();
        }
        srv::request_restart(restart);
    }
    let needs_copies = !ending.asked && !ending.recovered && !bare;
    if needs_copies {
        // Let a stopped restart finish before taking the final snapshot.
        let _ = tokio::time::timeout(EXIT_DEADLINE / 4, server::recovery_write_ended(core)).await;
    }
    let copies = async {
        if needs_copies {
            let left = EXIT_DEADLINE.saturating_sub(since.elapsed());
            if let Err(err) = recover::write_now(core, left, &CancelToken::never()).await {
                tracing::error!(target: "ned_app", "{err}");
                return;
            }
        }
        if !bare {
            let left = EXIT_DEADLINE.saturating_sub(since.elapsed());
            let _ = tokio::time::timeout(left, recover::release_on_exit(core)).await;
        }
    };
    futures_util::future::join(copies, shut_services_down(core, since)).await;
    // Windows drive mappings for network folders would otherwise outlive ned in the logon session.
    // A cmd job that outlasts the wait loses its working directory when we release the drive.
    let left = EXIT_DEADLINE.saturating_sub(since.elapsed());
    let _ = tokio::time::timeout(left, ned_platform::proc::share_drive::release_all()).await;
}

async fn shut_services_down(core: &AsyncCx, since: Instant) {
    let mut shutdowns = collect_shutdowns(core, FEATURES);
    if let Ok(Some(api)) = core.read(|r| ned_api::server::server(r.editor())) {
        shutdowns.push(Box::pin(api.finish_edits()));
    }
    let (store, jobs) = (core.services().store.clone(), core.services().jobs.clone());
    shut_down_within(EXIT_DEADLINE.saturating_sub(since.elapsed()), shutdowns, |left| {
        // Let features stop their own jobs before applying kill policies to the rest.
        jobs.kill_all();
        async move {
            futures_util::future::join(store.flush(left), session::record::flush_guest_exit(core)).await;
        }
    })
    .await;
    jobs_ended(&jobs, EXIT_DEADLINE.saturating_sub(since.elapsed())).await;
}

fn collect_shutdowns(
    core: &AsyncCx,
    features: &[&dyn ned_core::registry::Feature],
) -> Vec<LocalBoxFuture<'static, ()>> {
    features
        .iter()
        .filter_map(|feature| {
            match trace::catch(|| core.update(|cx| feature.shutdown(cx))) {
                Ok(Ok(future)) => return Some(future),
                Ok(Err(err)) => {
                    tracing::error!(target: "ned_app", "cannot shut {} down: {err}", feature.name())
                }
                Err(panic) => {
                    tracing::error!(target: "ned_app", "{} shutdown panicked: {panic}", feature.name())
                }
            }
            None
        })
        .collect()
}

/// Keep the session saved before shutdown if the final save fails.
/// Without either save, the restart carries what it can in [`Kept::Frames`](srv::Kept::Frames).
pub(crate) async fn session_for_restart(core: &AsyncCx, secured: srv::Kept) -> srv::Kept {
    let mut doc = session::doc::SessionDoc::default();
    let written = matches!(
        tokio::time::timeout(
            EXIT_DEADLINE / 8,
            session::record::save_into(core, None, &mut doc)
        )
        .await,
        Ok(Ok(true))
    );
    if written {
        srv::Kept::Session
    } else if secured != srv::Kept::Nothing {
        secured
    } else {
        srv::Kept::frames_of(&doc)
    }
}

/// On runtime shutdown, dropping an unreaped child requests a kill of its process group.
pub(crate) async fn jobs_ended(jobs: &Jobs, limit: Duration) {
    if tokio::time::timeout(limit, jobs.wait_empty()).await.is_err() {
        tracing::warn!(
            target: "ned_app",
            "{} job(s) outlived the exit sequence",
            jobs.list().len()
        );
    }
}

/// Reserve half the deadline for flushing even if a shutdown stalls.
async fn shut_down_within<F, Flush>(deadline: Duration, shutdowns: Vec<LocalBoxFuture<'static, ()>>, flush: F)
where
    F: FnOnce(Duration) -> Flush,
    Flush: Future<Output = ()>,
{
    let start = tokio::time::Instant::now();
    let contained = shutdowns
        .into_iter()
        .map(|shutdown| AssertUnwindSafe(shutdown).catch_unwind());
    match tokio::time::timeout(deadline / 2, join_all(contained)).await {
        Ok(ended) => {
            for panic in ended.iter().filter_map(|ended| ended.as_ref().err()) {
                let panic = trace::report(&**panic);
                tracing::error!(target: "ned_app", "a feature's shutdown panicked: {panic}");
            }
        }
        Err(_) => tracing::warn!(
            target: "ned_app",
            "the features did not shut down within {} ms; flushing the stores anyway",
            (deadline / 2).as_millis()
        ),
    }
    let left = deadline.saturating_sub(start.elapsed());
    if tokio::time::timeout(left, flush(left)).await.is_err() {
        tracing::warn!(
            target: "ned_app",
            "the stores did not flush within {} ms; exiting anyway",
            left.as_millis()
        );
    }
}

/// Quit bypasses the input gate. Hold the lane weakly so it closes when the UI drops its senders.
#[derive(Clone, Debug)]
pub struct ExitRequest(WeakInputSender);

impl ExitRequest {
    pub fn new(lane: &InputSender) -> ExitRequest {
        ExitRequest(lane.downgrade())
    }

    pub fn send(&self) {
        if let Some(lane) = self.0.upgrade() {
            lane.send(UiMsg::Lifecycle(LifecycleEvent::QuitRequested {
                source: QuitSource::Ended,
            }));
        }
    }
}

/// A persistent server parks its last frame instead of exiting.
fn exit(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let closes_frame = core.read(|r| {
            let ed = r.editor();
            !server::exiting(ed)
                && (server::persistent(ed)
                    || (closing_window(&inv) && server::has_other_window(ed, inv.frame)))
        })?;
        if !closes_frame {
            return ask_and_exit(core, inv, args).await;
        }
        core.update(|cx| server::detach(cx, inv.frame))?;
        Ok(())
    })
}

/// The core represents a window close as a mouse invocation without keys.
fn closing_window(inv: &Invocation) -> bool {
    inv.origin == InvokeOrigin::Mouse && matches!(&inv.keys, KeySeq::Keys(keys) if keys.is_empty())
}

/// Wait for writes before asking so the answers cover failed saves and intervening edits.
/// A new save during the questions can invalidate those answers.
/// After confirmation, shutdown skips writing recovery copies.
pub(crate) fn ask_and_exit(
    core: AsyncCx,
    inv: Invocation,
    _args: Args,
) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        if core.update(|cx| server::return_to_exit(cx.editor()))? {
            return Ok(());
        }
        let exit = ExitAsked::begin(&core)?;
        loop {
            // A command that waits this long leaves the foreground, and its own token stops hearing the key.
            let quit = CancelToken::quit_scoped(&core.services().interrupt.quit);
            cancellable(&quit, writes_ended(&core)).await??;
            let lists = core.update(|cx| editable::unwritten_lists(cx.editor()))?;
            let questions = leave_agreed(&core, &inv, &lists);
            let Some((accepted, jobs)) = ned_core::prompt::exit_questions(questions).await? else {
                return Ok(());
            };
            let left = core.update(|cx| {
                if cx.editor().ending() {
                    return Err(CmdError::Cancelled);
                }
                if !ready_to_leave(cx.editor(), &accepted)
                    || editable::unwritten_lists(cx.editor()) != lists
                    || !srv::jobs_covered(&core, cx.editor(), &jobs)
                {
                    return Ok(false);
                }
                leave(cx)?;
                cx.editor().ext.get_or_default::<Ending>().asked = true;
                Ok(true)
            })??;
            if left {
                exit.answered_yes();
                return Ok(());
            }
        }
    })
}

/// Check in the same update as `leave`. A running save can still move the saved revision.
pub(crate) fn ready_to_leave(ed: &mut Editor, covered: &[Unsaved]) -> bool {
    !ed.ending() && !writing(ed) && keep_all_unsaved(ed) == covered
}

/// Block restarts during exit questions. Dropping the guard before acceptance declines exit.
struct ExitAsked(Option<CoreSender>);

impl ExitAsked {
    fn begin(core: &AsyncCx) -> Result<Self, CmdError> {
        core.update(server::exit_begun)?;
        Ok(Self(Some(core.services().core.clone())))
    }

    fn answered_yes(mut self) {
        self.0 = None;
    }
}

impl Drop for ExitAsked {
    fn drop(&mut self) {
        if let Some(core) = self.0.take() {
            core.apply("exit declined", server::exit_declined);
        }
    }
}

/// Return the documents and jobs covered by the exit answers, or `None` if the user declined.
async fn leave_agreed(
    core: &AsyncCx,
    inv: &Invocation,
    lists: &[(BufferId, ned_text::Text)],
) -> Result<Option<(Vec<Unsaved>, server::StopApproval)>, CmdError> {
    let drafts = core.update(|cx| {
        let ed = cx.editor();
        keep_all_unsaved(ed);
        ed.buffers
            .iter()
            .filter(|(_, b)| b.untouched_copy())
            .map(|(id, _)| id)
            .collect::<Vec<_>>()
    })?;
    save_some(core, Asker::of(inv), !inv.prefix.is_given()).await?;
    let (accepted, unsaved, resolver) = core.update(|cx| {
        let ed = cx.editor();
        (
            keep_all_unsaved(ed),
            unsaved_question(ed, &drafts),
            ed.reg.hooks.dispatch.args.clone(),
        )
    })?;
    let asked_unsaved = unsaved.is_some();
    let yes = |prompt: Arc<str>| {
        let (core, inv, resolver) = (core.clone(), inv.clone(), resolver.clone());
        async move {
            let resolver =
                resolver.ok_or_else(|| CmdError::user("This editor cannot ask before it exits"))?;
            let question = ArgSpec::YesNo { prompt };
            resolver
                .resolve(core, inv, question)
                .await
                .map(|answer| answer == ArgValue::Bool(true))
        }
    };
    if let Some(question) = unsaved
        && !yes(question).await?
    {
        return Ok(None);
    }
    // A list discard or a subscriber's question also counts as exit confirmation.
    let opened = core.read(|r| prompts_opened(r.editor(), inv))?;
    for (buffer, _) in lists {
        if !editable::confirm_discard(core, &Asker::of(inv), *buffer).await? {
            return Ok(None);
        }
    }
    // A subscriber explains its own refusal, so the command ends silently.
    event::query(core, EventKind::ExitQuery, None, Vec::new()).await?;
    // More work can start during another subscriber's question.
    let Some(jobs) = srv::confirm_exit_jobs(core, inv).await? else {
        return Ok(None);
    };
    let (asked, confirm) = core.read(|r| {
        let ed = r.editor();
        let asked = asked_unsaved || prompts_opened(ed, inv) != opened;
        (asked, opt(ed, CONFIRM, inv.buffer, inv.view))
    })?;
    if confirm && !asked && !yes(Arc::from(format!("Really exit {}? ", ned_platform::PRODUCT_NAME))).await? {
        return Ok(None);
    }
    Ok(Some((accepted, jobs)))
}

fn prompts_opened(ed: &Editor, inv: &Invocation) -> u64 {
    ed.frames.get(inv.frame).map_or(0, |f| f.echo.opened)
}

/// Stop directory writes before the final session save can yield to the runner.
fn decide_end(cx: &mut Cx<'_>) {
    server::decide_end(cx);
    ned_dir::ops::cancel_writes(cx.editor());
}

/// Deliver `exit` in this turn before the loop takes the quit request.
pub(crate) fn leave(cx: &mut Cx<'_>) -> Result<(), CmdError> {
    let exit = cx
        .editor()
        .ext
        .get::<ExitRequest>()
        .cloned()
        .ok_or_else(|| CmdError::user("This editor cannot exit by itself"))?;
    decide_end(cx);
    ned_core::edit_session::end_waits(cx);
    cx.emit(EventKind::Exit, None, Vec::new());
    // The newest kill must reach the clipboard before exit can hand it to the clipboard keeper.
    ned_core::clipboard::flush(cx);
    exit.send();
    Ok(())
}

/// Signals skip prompts because nobody may be there to answer. Repeating the first signal
/// forces immediate exit. A different signal can be part of the same logout (`SIGHUP`, `SIGTERM`).
pub fn exit_on_termination(
    rt: &tokio::runtime::Handle,
    core: CoreSender,
    interrupt: Arc<InterruptState>,
) -> io::Result<()> {
    exit_on_termination_as(rt, core, interrupt, Hangup::Ends)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hangup {
    Ends,
    /// A detached server has no terminal, so a stray hang-up must not end it.
    Ignored,
}

pub fn exit_on_termination_as(
    rt: &tokio::runtime::Handle,
    core: CoreSender,
    interrupt: Arc<InterruptState>,
    hangup: Hangup,
) -> io::Result<()> {
    let mut termination = {
        // The signal streams register with the current runtime's driver.
        let _entered = rt.enter();
        Termination::listen()?
    };
    rt.spawn(async move {
        let signal = loop {
            let signal = termination.recv().await;
            if signal == TerminationSignal::HangUp && hangup == Hangup::Ignored {
                tracing::info!(target: "ned_app", "SIGHUP: a detached server goes on");
                continue;
            }
            break signal;
        };
        tracing::info!(target: "ned_app", "{}: exiting", signal_name(signal));
        // Stop interrupting once the core acknowledges the request.
        let taken = core.call("termination", move |cx| {
            if !server::end(cx, End::Unasked(signal_name(signal))) {
                tracing::error!(
                    target: "ned_app",
                    "cannot exit on a termination signal: this editor cannot end by itself"
                );
            }
        });
        // Keep listening for a repeat even if shutdown stalls after the core acknowledges exit.
        tokio::join!(
            interrupt_until(taken, &interrupt),
            die_on_repeat(&mut termination, signal)
        );
    });
    Ok(())
}

async fn die_on_repeat(termination: &mut Termination, first: TerminationSignal) {
    loop {
        let next = termination.recv().await;
        if next == first {
            tracing::warn!(target: "ned_app", "{} again: ending at once", signal_name(next));
            die_of(next);
        }
        tracing::info!(target: "ned_app", "{}: already exiting", signal_name(next));
    }
}

fn signal_name(signal: TerminationSignal) -> &'static str {
    match signal {
        TerminationSignal::Terminate => "SIGTERM",
        TerminationSignal::HangUp => "SIGHUP",
        TerminationSignal::Interrupt => "SIGINT",
    }
}

async fn interrupt_until(taken: impl Future, interrupt: &InterruptState) {
    let deadline = Instant::now() + EXIT_DEADLINE;
    let mut taken = std::pin::pin!(taken);
    while Instant::now() < deadline {
        tokio::select! {
            biased;
            _ = &mut taken => return,
            () = tokio::time::sleep(INTERRUPT_EVERY) => {
                if interrupt.busy_for().is_some() {
                    interrupt.on_quit_key();
                }
            }
        }
    }
    taken.await;
}

const NAMED_UNSAVED: usize = 3;

/// A source can make a fresh draft when its copy becomes a file. Keep it in the final revision
/// check, but don't ask twice about the same text saved during this round of questions.
fn unsaved_question(ed: &Editor, drafts: &[BufferId]) -> Option<Arc<str>> {
    let mut unsaved = marks::unsaved(ed);
    unsaved.retain(|&id| {
        ed.buffers.get(id).is_some_and(|b| {
            !drafts
                .iter()
                .filter_map(|&old| ed.buffers.get(old))
                .any(|old| b.saved_in_copy(old))
        })
    });
    if unsaved.is_empty() {
        return None;
    }
    let mut names: Vec<&str> = unsaved
        .iter()
        .take(NAMED_UNSAVED)
        .filter_map(|&b| Some(&**ed.buffers.get(b)?.name()))
        .collect();
    if unsaved.len() > NAMED_UNSAVED {
        names.push("…");
    }
    Some(Arc::from(format!(
        "{} unsaved ({}); exit anyway? ",
        unsaved.len(),
        names.join(", ")
    )))
}

/// Stay unresponsive past the UI's two-second threshold for offering rescue copies.
#[cfg(feature = "test-hooks")]
const WEDGE: Duration = Duration::from_secs(5);

#[cfg(feature = "test-hooks")]
fn wedge(_cx: &mut Cx<'_>, _inv: &Invocation, _args: &Args) -> CmdResult {
    let until = Instant::now() + WEDGE;
    while Instant::now() < until {
        std::hint::spin_loop();
    }
    Ok(())
}

ned_core::declare_options! {
    /// Ask for final confirmation before `editor.exit` closes ned. On by default.
    /// The question is skipped if you already confirmed leaving unsaved changes or an `exit.query`
    /// handler opened a prompt in this frame. A save prompt alone still leaves the final question.
    /// Set `ned.opt.exit.confirm = false` in `init.lua` or `confirm = false` under `[exit]` in `settings.toml`
    /// to skip this question.
    pub CONFIRM: bool = "exit.confirm", default true, scopes GLOBAL;
    /// How many directories the watch hub watches at most before it polls the rest; past the kernel's
    /// own limit it polls anyway.
    pub MAX_WATCHES: u32 = "watch.max_watches", default u32::try_from(DEFAULT_MAX_WATCHES).unwrap_or(u32::MAX),
        scopes GLOBAL, type ned_core::option::OptType::Int { min: 1, max: 1 << 24 }, apply apply_max_watches;
}

fn apply_max_watches(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let budget = args
        .first()
        .and_then(Value::as_int)
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(DEFAULT_MAX_WATCHES);
    cx.services().watch.set_max_watches(budget);
    Ok(Value::Nil)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    reg.command(
        CommandDef::anywhere(
            EXIT_COMMAND,
            "Close this window when the server runs without windows (server.persistent). Otherwise offer to \
             save modified files, ask about leaving them and about running processes, then exit.",
            Handler::Async(exit),
        )
        .with_flags(CmdFlags::NO_REPEAT),
    )?;
    crate::server::install(reg)?;
    #[cfg(feature = "test-hooks")]
    reg.command(
        CommandDef::anywhere(
            "test.wedge",
            "Hold the core without polling \\[keyboard.quit_dwim] (test-hooks builds: the rescue check).",
            Handler::Sync(wedge),
        )
        .with_flags(CmdFlags::NO_REPEAT),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods, reason = "each test owns its Tokio runtime")]

    use std::cell::Cell;
    use std::rc::Rc;

    use super::*;

    #[test]
    fn command_future_sizes() {
        // One future can pass through several poll frames and moves in a debug build.
        const LIMIT: usize = 16 * 1024;

        let harness = crate::headless::Harness::new(Default::default()).unwrap();
        let core = harness.core();
        core.read(|r| {
            let ed = r.editor();
            let frame = ed.focused_frame().unwrap();
            let view = ed.focused_view(frame).unwrap();
            let mut large = Vec::new();
            for feature in ["git", "dir", "agents"] {
                let (owner, _) = ed.units.iter().find(|(_, u)| &*u.name == feature).unwrap();
                let mut sizes = Vec::new();
                for (command, def) in ed.reg.commands.iter().filter(|(_, d)| d.owner == owner) {
                    let Handler::Async(start) = &def.handler else {
                        continue;
                    };
                    let inv = Invocation {
                        id: Default::default(),
                        command,
                        frame,
                        view,
                        buffer: ed.views[view].buffer,
                        prompt: None,
                        prefix: Default::default(),
                        keys: KeySeq::Keys(Default::default()),
                        origin: InvokeOrigin::Lua,
                        last: None,
                        shift_translated: false,
                        cancel: CancelToken::detached(),
                        press: None,
                        typed: false,
                    };
                    // Measure the concrete future behind the box. Never poll it.
                    let future = start(core.clone(), inv, Args::default());
                    let bytes = std::mem::size_of_val(&*future);
                    sizes.push((bytes, &*def.name));
                    if bytes > LIMIT {
                        large.push((&*def.name, bytes));
                    }
                }
                assert!(!sizes.is_empty(), "no async commands for {feature}");
                sizes.sort_unstable();
                for (bytes, name) in sizes {
                    eprintln!("{feature} {name} {bytes} bytes");
                }
            }
            assert!(large.is_empty(), "command futures over {LIMIT} bytes: {large:?}");
        })
        .unwrap();
    }

    #[test]
    fn startup_reports_a_missing_location_even_when_the_next_file_opens() {
        use ned_api_proto::handoff::Startup;
        use ned_api_proto::methods::Method;

        use crate::headless::{Harness, HarnessOpts, ext::api};

        let mut h = Harness::new(HarnessOpts {
            services: api::services(),
            files: vec![("next.txt".into(), "opened".into())],
            ..Default::default()
        })
        .unwrap();
        let files = [
            StartupFile::from(h.path("missing.txt:42")),
            StartupFile::from(h.path("next.txt")),
        ];
        h.update(ned_api::server::before_visits)
            .unwrap()
            .expect("listener");
        api::call(&mut h, "start", Vec::new()).unwrap();
        let client = api::call(&mut h, "client", Vec::new()).unwrap();
        let request = vec![client, Value::from(Startup::NAME)];
        let pending = api::call(&mut h, "send", request).unwrap();
        assert_eq!(
            api::call(&mut h, "poll", vec![pending.clone()]).unwrap(),
            Value::Nil
        );
        h.run("startup", move |core| async move {
            visit_startup_files(&core, &files).await;
        })
        .unwrap();
        assert_eq!(h.buffer("next.txt"), "opened");
        assert!(h.buffer("Messages").contains("No file for location"));

        api::call(&mut h, "startup_idle", Vec::new()).unwrap();
        let Value::Map(reply) = api::call(&mut h, "wait", vec![pending]).unwrap() else {
            panic!("missing startup reply");
        };
        let Value::Map(ack) = &reply["result"] else {
            panic!("missing startup result");
        };
        assert_eq!(ack["pid"], Value::Int(i64::from(std::process::id())));
        assert_eq!(ack["files_ok"], Value::Bool(false));
    }

    #[test]
    fn a_second_exit_keeps_the_first_question_visible() {
        let mut h = crate::headless::Harness::new(Default::default()).expect("editor");
        h.keys("C-x C-c").settle();
        h.keys("C-x C-c").settle();
        h.update(|cx| cx.editor().message("(New file)"));
        h.settle();
        assert_eq!(h.screen().matches("Really exit").count(), 1, "{}", h.screen());
        h.keys("n").settle();
        assert!(!h.screen().contains("Really exit"));
        assert!(!h.update(|cx| server::exiting(cx.editor())));
    }

    #[test]
    fn an_edit_made_during_the_exit_questions_stops_the_exit() {
        for (typed, question) in [("", "Really exit"), ("x", "1 unsaved (f)")] {
            let mut h = crate::headless::Harness::new(crate::headless::HarnessOpts {
                files: vec![("f".into(), "original".into())],
                ..Default::default()
            })
            .expect("editor");
            h.keys(&format!("C-x C-f f RET {typed}")).settle();
            h.keys("C-x C-c").settle();
            if !typed.is_empty() {
                h.keys("n").settle();
            }
            assert!(h.screen().contains(question), "{}", h.screen());
            h.update(|cx| {
                let file = cx.editor().buffers.by_name("f").expect("open");
                cx.edit(file).unwrap().replace(0..0, "late ").unwrap();
            });
            h.keys("y").settle();
            let ended = |h: &mut crate::headless::Harness| {
                h.update(|cx| cx.editor().ext.get::<srv::Ending>().is_some_and(|e| e.asked))
            };
            assert!(!ended(&mut h), "nobody was asked about the late edit");
            assert!(h.screen().contains("Save file"), "{}", h.screen());
            h.keys("n").settle();
            assert!(h.screen().contains("1 unsaved (f)"), "{}", h.screen());
            h.keys("n").settle();
            assert!(h.buffer("f").starts_with("late "));
            h.keys("C-x C-c").settle();
            h.keys("n").settle();
            h.keys("y").settle();
            assert!(ended(&mut h), "{}", h.screen());
            let root = h.update(|cx| recover::root(cx.editor()).expect("a state directory"));
            h.finish_exit().expect("ended");
            assert!(!root.exists(), "the user agreed to lose it");
        }
    }

    #[test]
    fn restart_keeps_frames_when_another_save_holds_the_turn() {
        use ned_core::registry::OwnerClass;
        use ned_core::session::recipe::{self, Saver};
        use ned_core::session::record;

        let mut h = crate::headless::Harness::new(crate::headless::HarnessOpts {
            files: vec![("notes".into(), "text".into())],
            ..Default::default()
        })
        .unwrap();
        h.keys("C-x C-f notes RET").settle();
        let slow = h.update(|cx| {
            let ed = cx.editor();
            let mut file = recipe::by_kind(ed, recipe::FILE).unwrap();
            let Saver::Rust(current) = file.save else {
                unreachable!()
            };
            file.save = Saver::WithFiles {
                current,
                prepare: |_, _, _| Box::pin(std::future::pending()),
            };
            let unit = ed.units.open("slow-save");
            recipe::define(&mut Registrar::new(ed, unit, OwnerClass::User), file)
        });
        let kept = h.run("restart", move |core| async move {
            record::start(&core).await;
            let mut saving = std::pin::pin!(record::record_now(&core));
            assert!(futures_util::poll!(saving.as_mut()).is_pending());
            // Only the first recording has a slow write. Restart must wait for its turn.
            core.update(|cx| {
                recipe::remove(cx.editor(), slow);
                server::open_new_frame(cx, server::Frontend::Gui, None).unwrap();
            })
            .unwrap();
            tokio::time::pause();
            let mut restart = std::pin::pin!(session_for_restart(&core, srv::Kept::Nothing));
            assert!(futures_util::poll!(restart.as_mut()).is_pending());
            tokio::time::advance(EXIT_DEADLINE).await;
            let kept = restart.await;
            tokio::time::resume();
            kept
        });
        let Some(srv::Kept::Frames(json)) = kept else {
            panic!("expected the current frames, got {kept:?}");
        };
        let doc: session::doc::SessionDoc = serde_json::from_str(&json).unwrap();
        assert_eq!(
            doc.frames.len(),
            2,
            "including the frame opened during the first save"
        );
    }

    #[test]
    fn synchronous_shutdown_panic_preserves_both_neighbours() {
        struct Stop(Option<Rc<Cell<usize>>>);
        impl ned_core::registry::Feature for Stop {
            fn name(&self) -> &'static str {
                "test"
            }
            fn register(&self, _: &mut Registrar<'_>) -> Result<(), RegisterError> {
                Ok(())
            }
            fn shutdown(&self, _: &mut Cx<'_>) -> LocalBoxFuture<'static, ()> {
                let ran = self.0.clone().expect("synchronous shutdown panic");
                Box::pin(async move { ran.set(ran.get() + 1) })
            }
        }
        let mut h = crate::headless::Harness::new(Default::default()).unwrap();
        let ran = Rc::new(Cell::new(0));
        let stop = Stop(Some(ran.clone()));
        let futures = collect_shutdowns(h.core(), &[&stop, &Stop(None), &stop]);
        h.run("stop", |_| join_all(futures)).expect("polled");
        assert_eq!(ran.get(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_feature_that_stalls_or_panics_still_leaves_the_stores_their_flush() {
        let deadline = Duration::from_millis(400);
        let flushed = Rc::new(Cell::new(None));
        let flush = Rc::clone(&flushed);
        let shutdowns: Vec<LocalBoxFuture<'static, ()>> = vec![
            Box::pin(std::future::pending()),
            Box::pin(async {
                panic!("a feature's shutdown fails");
            }),
            Box::pin(async {}),
        ];
        let start = tokio::time::Instant::now();
        shut_down_within(deadline, shutdowns, |left| async move {
            flush.set(Some(left));
        })
        .await;
        assert_eq!(start.elapsed(), deadline / 2, "the stalled feature times out");
        let left = flushed.get().expect("the stores flushed");
        assert_eq!(left, deadline / 2, "the flush keeps its half");
    }
}
