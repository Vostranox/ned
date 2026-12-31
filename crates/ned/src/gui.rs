// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Window and daemon startup. The main thread runs the UI.
//! Select the Vulkan driver before starting any threads, including the marker writer.

use std::env;
use std::ffi::OsString;
use std::fmt;
use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use ned_api_proto::errors::exit;
use ned_api_proto::handoff;
use ned_api_proto::methods::absolute_named_path;
use ned_app::assemble::{self, AssemblyConfig, ServiceContext, ServiceOverrides};
use ned_app::runtime::{
    self, CoreFailure, CoreHooks, CoreInit, EXIT_DEADLINE, EarlyOptions, INTERRUPT_EVERY, StartupFile,
    StartupInfo, StartupPlan,
};
use ned_app::server::{self, Role};
use ned_base::{CpuPool, FileLocation, InterruptState, PoolConfig, RealClock};
use ned_core::runtime::{FontFamilies, FontLister};
use ned_core::term::TermWaker;
use ned_core::value::Value;
use ned_core::view::frame::{WindowParam, WindowSink, logical_size};
use ned_display::keys::Key;
use ned_display::{
    Antialiasing, DisplayEvent, InputSender, KeyboardOpts, LifecycleEvent, MetricsTable, QuitSource,
    RenderBackend, SubpixelOrder, TextRendering, UiMsg,
};
use ned_platform::autostart;
use ned_platform::dirs::Dirs;
use ned_platform::fonts;
use ned_platform::gui::{keeper, lifecycle};
use ned_platform::ipc::{self, Endpoint, instance};
use ned_platform::proc;
use ned_platform::watch::WatchHub;
use ned_proc::Jobs;
use ned_render::GpuError;
use ned_store::{StoreConfig, StoreService};
use ned_ui::{
    CoreLinks, EarlyConfig, FontChange, FontSourceChoice, Ui, UiError, UiHandle, UiInit, UiOptions, UiStats,
};

use crate::cli::{GuiArgs, Windowless};
use crate::logging::{self, DriverCache};
use crate::marker::{self, Marker, MarkerWriter};
#[cfg(feature = "probes")]
use crate::probe;
use crate::vulkan;

/// Allow 120 × 40 cells of 8 × 20 px until the window reports its size.
const INITIAL_SIZE: (u32, u32) = (960, 800);

/// On Linux, growing the descriptor table after threads start can stall opens for an RCU
/// grace period. The window alone uses about 64 descriptors by its first frame.
const DESCRIPTOR_ROOM: usize = 1024;

const SERVICES_GRACE: Duration = Duration::from_secs(1);
const CORE_EXIT_LIMIT: Duration = Duration::from_secs(5);

const SAFE_BANNER: &str = "[ned] Safe mode: user code disabled (ned --safe)";

fn crash_loop_banner(report: &Path) -> String {
    format!(
        "[ned] Two consecutive starts failed; started in safe mode. Last report: {}",
        report.display()
    )
}

#[derive(Debug)]
enum Failure {
    Ui(UiError),
    Spawn {
        what: &'static str,
        err: io::Error,
    },
    /// `None` if the core timed out or died without reporting why.
    Core(Option<CoreFailure>),
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Failure::Ui(err) => write!(f, "{err}"),
            Failure::Spawn { what, err } => write!(f, "cannot start the {what}: {err}"),
            Failure::Core(Some(failure)) => write!(f, "{failure}"),
            Failure::Core(None) => f.write_str("the core thread died or did not end"),
        }
    }
}

pub fn run(mut args: GuiArgs, process_start: Instant) -> ExitCode {
    if let Err(err) = absolute(&mut args.files, ned_platform::dirs::launch_dir()) {
        return fail(err);
    }
    if args.windowless == Some(Windowless::Detach) && !autostart::detached() {
        return start_detached(args);
    }
    let restarted_in = env::var_os(server::RESTARTED_RUNTIME_ENV).map(PathBuf::from);
    let dirs = match Dirs::from_env().and_then(|dirs| match restarted_in {
        Some(runtime) => dirs.with_runtime(runtime),
        None => Ok(dirs),
    }) {
        Ok(dirs) => dirs,
        Err(err) => return fail(err),
    };
    // -Q writes no state, even when the process has no standard error.
    let log = || {
        (!args.bare)
            .then(|| ned_platform::gui::log_file(dirs.state()))
            .flatten()
    };
    // Standalone -Q and --safe instances must leave the primary socket free.
    let primary = if args.hands_off() || args.windowless.is_some() {
        let endpoint = primary_endpoint(&dirs);
        match autostart::Primary::acquire(&dirs, &endpoint) {
            Ok(Some(owner)) => Some(owner),
            Ok(None) if args.hands_off() => return hand_off(&endpoint, args.files),
            Ok(None) if args.files.is_empty() => return ExitCode::SUCCESS,
            Ok(None) => return duplicate_daemon(&endpoint, log()),
            Err(err) => return fail(err),
        }
    } else {
        None
    };
    if let Err(err) = proc::contain_editor() {
        return fail(err);
    }
    if let Err(err) = ned_platform::dirs::release_working_directory() {
        return fail(err);
    }
    serve_as(&args);
    let _ = ned_platform::raise_fd_limit(ned_platform::FD_LIMIT);
    // If reservation fails, the descriptor table can still grow on demand.
    let _ = ned_platform::reserve_descriptors(DESCRIPTOR_ROOM);
    // Read before threads start. macOS briefly sets the umask to read it.
    ned_platform::umask();
    // Set before the first window so Windows groups it with the Start menu entry.
    ned_platform::notify::adopt_app_id();
    if !args.bare {
        autostart::session_handoffs(&dirs);
        // Writers report any missing directories on first use.
        let _ = dirs.create_private();
    }
    let marker = (!args.bare && !server::restarted_guest())
        .then(|| Marker::open(dirs.state()))
        .flatten();
    let mut owners: Vec<_> = primary.into_iter().collect();
    owners.extend(marker.as_ref().map(|opened| opened.lock.clone()));
    let cached_driver = select_cached_driver(marker.as_ref());
    let failed_drivers = marker
        .as_ref()
        .map(|opened| opened.failed_drivers().iter().map(|f| f.glob.clone()).collect())
        .unwrap_or_default();
    let notice = notice(&args, marker.as_ref());
    let mut writer = match marker
        .map(|opened| opened.start(marker::RUNNING_AFTER))
        .transpose()
    {
        Ok(writer) => writer,
        Err(err) => {
            eprintln!("ned-editor: cannot start the startup marker: {err}");
            None
        }
    };
    logging::init(
        writer.as_ref().map(|writer| DriverCache {
            reporter: writer.reporter(),
            cached: cached_driver.clone(),
            failed: failed_drivers,
        }),
        log(),
    );
    assemble::init_process();
    // Desktop launchers may lack the login shell's PATH.
    assemble::import_login_environment();
    #[cfg(feature = "probes")]
    probe::install(process_start);
    let options = restart_args(&args, env::args_os().skip(1));
    let plan = StartupPlan {
        info: StartupInfo {
            safe: notice.is_some(),
            bare: args.bare,
        },
        files: args.files,
        notice,
    };
    let ended = window(&dirs, plan, args.bare, &mut writer, process_start);
    let status = finish_probes(conclude(ended, writer, cached_driver.as_deref(), &mut owners));
    match server::take_restart() {
        Some(restart) if status == ExitCode::SUCCESS => again_restarted(restart, &dirs, owners, options),
        _ => status,
    }
}

fn serve_as(args: &GuiArgs) {
    let role = match args.windowless {
        Some(Windowless::ClientFrame) => Role::ClientFrame,
        Some(Windowless::Detach | Windowless::Foreground) => Role::Daemon,
        None if args.bare || args.safe => Role::Secondary,
        None => Role::Window,
    };
    server::serve_as(role);
    // On Windows, prevent children from inheriting the restart pipe.
    proc::adopt_restart_role();
    for name in proc::RESTART_VARIABLES {
        if env::var_os(name).is_some() {
            assemble::keep_from_children(name, None);
        }
    }
    if autostart::detached() {
        assemble::keep_from_children(autostart::DETACHED_ENV, None);
    }
    if let Some(copies) = env::var_os(server::RESTARTED_ENV) {
        let session = env::var(server::RESTARTED_SESSION_ENV).unwrap_or_default();
        let guest = env::var(server::RESTARTED_GUEST_ENV)
            .ok()
            .and_then(|s| s.parse().ok());
        let frames = env::var(server::RESTARTED_FRAMES_ENV).unwrap_or_default();
        assemble::keep_from_children(server::RESTARTED_ENV, None);
        assemble::keep_from_children(server::RESTARTED_SESSION_ENV, None);
        assemble::keep_from_children(server::RESTARTED_GUEST_ENV, None);
        assemble::keep_from_children(server::RESTARTED_FRAMES_ENV, None);
        assemble::keep_from_children(server::RESTARTED_RUNTIME_ENV, None);
        let kept = server::Kept::from_vars(&session, frames);
        server::restarted_from((!copies.is_empty()).then(|| PathBuf::from(copies)), kept, guest);
    }
}

fn start_detached(mut args: GuiArgs) -> ExitCode {
    ned_platform::gui::attach_console();
    let dirs = match Dirs::from_env() {
        Ok(dirs) => dirs,
        Err(err) => return fail(err),
    };
    let endpoint = primary_endpoint(&dirs);
    if ipc::answers(&endpoint) {
        return fail(format_args!("a ned server already runs on {endpoint}"));
    }
    let gui = match autostart::own_program() {
        Ok(gui) => gui,
        Err(err) => return fail(format_args!("cannot find itself: {err}")),
    };
    args.windowless = Some(Windowless::Foreground);
    let mut rest = args.options();
    rest.extend(handoff::gui_args(&targets(args.files)));
    match autostart::start_and_wait(&gui, &rest, &dirs, &endpoint) {
        Ok(Some(_)) => ExitCode::SUCCESS,
        Ok(None) => fail(format_args!("a ned server already runs on {endpoint}")),
        Err(err) => fail(err),
    }
}

fn primary_endpoint(dirs: &Dirs) -> Endpoint {
    instance::endpoint(
        &instance::socket_dir(dirs.runtime(), dirs.app()),
        instance::PRIMARY,
    )
}

/// A service launcher needs an exit status even when nobody can dismiss a dialog.
fn duplicate_daemon(endpoint: &Endpoint, log: Option<File>) -> ExitCode {
    let message = format!("ned-editor: cannot open files because a ned server already runs on {endpoint}");
    if let Some(mut log) = log {
        let _ = writeln!(log, "{message}");
    } else {
        let _ = writeln!(io::stderr(), "{message}");
    }
    ExitCode::FAILURE
}

/// A detached `ned FILE` can reuse an open window even without a display.
fn hand_off(endpoint: &Endpoint, files: Vec<StartupFile>) -> ExitCode {
    // The window belongs to the server, so this client can safely attach to the console.
    ned_platform::gui::attach_console();
    let detached = autostart::detached();
    let documents = if detached {
        Vec::new()
    } else {
        match lifecycle::launch_files() {
            Ok(paths) => paths,
            Err(err) => return fail(err),
        }
    };
    match handoff::show(endpoint, &targets(files), &documents, detached, "ned-editor") {
        Ok(Some(asked)) if handoff::reported(&asked, detached) != exit::OK => ExitCode::FAILURE,
        Ok(Some(_)) => ExitCode::SUCCESS,
        Ok(None) => fail(format_args!("the ned on {endpoint} stopped answering")),
        Err(err) => fail(format_args!(
            "cannot open a window of the ned that runs on {endpoint}: {err}"
        )),
    }
}

fn select_cached_driver(marker: Option<&Marker>) -> Option<String> {
    let retrying = vulkan::retrying();
    if retrying {
        ned_platform::env::started_for_itself(vulkan::RETRY);
        if !vulkan::user_chose_drivers()
            && let Some(globs) = marker.and_then(|opened| vulkan::left_out(opened.failed_drivers()))
        {
            vulkan::disable(&globs);
        }
    }
    marker
        .and_then(Marker::cached_driver)
        .filter(|_| !retrying && !vulkan::user_chose_drivers())
        .filter(|glob| vulkan::select(glob))
        .map(str::to_owned)
}

fn notice(args: &GuiArgs, marker: Option<&Marker>) -> Option<String> {
    if args.safe {
        return Some(SAFE_BANNER.to_owned());
    }
    marker
        .filter(|opened| opened.crash_loop())
        .map(|opened| crash_loop_banner(&opened.path()))
}

fn conclude(
    ended: Result<(), Failure>,
    writer: Option<MarkerWriter>,
    cached_driver: Option<&str>,
    owners: &mut Vec<autostart::Primary>,
) -> ExitCode {
    match ended {
        Ok(()) => {
            if let Some(writer) = writer {
                writer.exited();
            }
            audits_status()
        }
        Err(Failure::Ui(UiError::Gpu(GpuError::NoAdapter(why)))) if cached_driver.is_some() => {
            eprintln!("ned-editor: the cached Vulkan driver gave no adapter ({why}); trying every driver");
            if let (Some(writer), Some(glob)) = (writer, cached_driver) {
                writer.forget_driver(glob);
            }
            // The run that follows writes the probe file anew.
            let _ = finish_probes(ExitCode::FAILURE);
            again_with_every_driver(std::mem::take(owners))
        }
        Err(failure @ (Failure::Ui(_) | Failure::Spawn { .. })) => {
            // UI and thread startup failures do not count toward safe mode.
            if let Some(writer) = writer {
                writer.exited();
            }
            fail(failure)
        }
        Err(failure @ Failure::Core(_)) => {
            if let Some(writer) = writer {
                writer.failed();
            }
            fail(failure)
        }
    }
}

fn absolute(files: &mut [StartupFile], cwd: io::Result<PathBuf>) -> io::Result<()> {
    // Remote names can lack a drive even when they are absolute.
    let relative = |file: &StartupFile| !ned_platform::fs::ssh::is_absolute(&file.path);
    if files.iter().any(relative) {
        let cwd = cwd?;
        for file in files.iter_mut().filter(|file| relative(file)) {
            // Only a one-letter file with a position (`x:2:3`) looks like a drive by mistake.
            // Keep `..` intact on real drive-relative paths and across links.
            file.path = if ned_platform::path::is_drive_relative(&file.path)
                && let Some((base, _)) = file.path.to_str().and_then(FileLocation::split)
                && base.len() == 1
            {
                absolute_named_path(&file.path, &cwd)
            } else {
                ned_platform::path::join_argument(&cwd, &file.path)
            };
        }
    }
    Ok(())
}

fn targets(files: Vec<StartupFile>) -> Vec<handoff::Target> {
    files
        .into_iter()
        .map(|file| handoff::Target {
            path: file.path,
            line: file.at.map(|(line, _)| line),
            col: file.at.map(|(_, col)| col),
        })
        .collect()
}

fn window(
    dirs: &Dirs,
    plan: StartupPlan,
    bare: bool,
    writer: &mut Option<MarkerWriter>,
    process_start: Instant,
) -> Result<(), Failure> {
    keeper::use_this_binary();
    let options = UiOptions {
        process_start,
        fonts: FontSourceChoice::System,
        #[cfg(feature = "probes")]
        present_timing: probe::installed(),
        #[cfg(not(feature = "probes"))]
        present_timing: false,
    };
    let windowless = server::role().windowless();
    let made = if windowless {
        Ui::windowless(options)
    } else {
        Ui::new(options)
    };
    let (ui, missing) = match made {
        Ok(ui) => (Some(ui), None),
        // A windowless server can still tell the client why it has no display.
        Err(UiError::NoDisplay(error)) if windowless => {
            tracing::warn!(target: "ned", "the server runs without its UI: {error}");
            (None, Some(no_display_reason(&error)))
        }
        Err(err) => return Err(Failure::Ui(err)),
    };
    let handle = ui.as_ref().map(Ui::handle);
    #[cfg(feature = "test-hooks")]
    if let Some(handle) = &handle {
        probe::feed_keys(handle);
    }
    let services = runtime::services_runtime().map_err(|err| Failure::Spawn {
        what: "services runtime",
        err,
    })?;
    let wake_ui: Arc<dyn Fn() + Send + Sync> = match &handle {
        Some(handle) => handle.snapshot_waker(),
        None => Arc::new(|| {}),
    };
    let (mut parts, ui_parts) = assemble::parts(AssemblyConfig {
        clock: Arc::new(RealClock),
        services_rt: services.handle().clone(),
        cpu: CpuPool::new(PoolConfig::for_machine()),
        dirs: dirs.clone(),
        cwd: ned_platform::dirs::launch_dir().unwrap_or_default(),
        size_px: INITIAL_SIZE,
        scale: 1.0,
        metrics: MetricsTable::default(),
        wake_ui,
        services: real_services(bare),
    });
    // A detached server has no terminal to hang up.
    let hangup = if autostart::detached() {
        runtime::Hangup::Ignored
    } else {
        runtime::Hangup::Ends
    };
    if let Err(err) = runtime::exit_on_termination_as(
        services.handle(),
        parts.services.core.clone(),
        Arc::clone(&ui_parts.interrupt),
        hangup,
    ) {
        tracing::warn!(target: "ned", "SIGTERM, SIGHUP and SIGINT end ned without its exit sequence: {err}");
    }
    if let Some(handle) = &handle {
        let windows = handle.clone();
        parts.window = Some(WindowSink(Arc::new(move |param| to_windows(&windows, param))));
        parts.term_waker = Some(TermWaker(handle.term_waker()));
    }
    #[cfg(feature = "offscreen")]
    {
        parts.screenshots = Some(screenshots(parts.services.cpu.clone()));
    }
    let stop = ui_parts.input.clone();
    if let Some(reason) = missing {
        stop.send(UiMsg::Display(DisplayEvent::Missing {
            reason: Arc::from(reason),
        }));
    }
    let interrupt = Arc::clone(&ui_parts.interrupt);
    let (early_ui, exit_ui) = (handle.clone(), handle);
    let reporter = writer.as_ref().map(MarkerWriter::reporter);
    let (ended_tx, ended_rx) = mpsc::channel();
    let core = runtime::spawn_core(CoreInit {
        parts,
        startup: plan,
        hooks: CoreHooks {
            early: Box::new(move |options| {
                #[cfg(feature = "probes")]
                probe::core_starting();
                if let Some(ui) = early_ui {
                    ui.send_early_config(early_config(options));
                }
            }),
            started: Box::new(move |report| {
                if let Some(reporter) = reporter {
                    reporter.started(report);
                }
                #[cfg(feature = "probes")]
                probe::startup_done(report.elapsed.as_secs_f64() * 1e3);
            }),
            exited: Box::new(move |ended| {
                match (&exit_ui, &ended) {
                    (Some(ui), Ok(())) => ui.exit(),
                    // Keep the UI alive to offer unsaved buffers in the rescue overlay.
                    (Some(ui), Err(_)) => ui.core_failed(),
                    (None, _) => {}
                }
                let _ = ended_tx.send(ended);
            }),
        },
    })
    .map_err(|err| Failure::Spawn {
        what: "core thread",
        err,
    })?;
    let shutdown = move || services.shutdown_timeout(SERVICES_GRACE);
    let Some(mut ui) = ui else {
        // Keep the input channel open while the headless core runs.
        let ended = ended_rx.recv().ok();
        let unsaved = ui_parts.rescue.load_full();
        drop(ui_parts);
        let rescue = move || ned_ui::rescue::write_unasked(unsaved, bare);
        return finish_core(core, ended, rescue, shutdown);
    };
    let rescue = || ned_ui::rescue::write_unasked(ui_parts.rescue.load_full(), bare);
    let run = || {
        ui.link_core(CoreLinks {
            route: ui_parts.route.clone(),
            rescue: Arc::clone(&ui_parts.rescue),
        });
        let (input, snapshots) = (ui_parts.input, ui_parts.snapshots);
        #[cfg(feature = "probes")]
        let (input, snapshots) = (probe::tap_input(input), probe::tap_snapshots(snapshots));
        ui.run(UiInit {
            input,
            snapshots,
            interrupt: ui_parts.interrupt,
            keyboard: KeyboardOpts::default(),
            // With -Q the defaults are known before the core starts.
            early: bare.then(EarlyConfig::default),
            bare,
        })
    };
    let wait = || wait_for_core(&ended_rx, &interrupt);
    run_ui(run, writer, stop, core, wait, rescue, shutdown)
}

/// Even if the UI panics, the core must finish writing recovery copies before the process ends.
fn run_ui(
    run: impl FnOnce() -> Result<UiStats, UiError>,
    writer: &mut Option<MarkerWriter>,
    stop: InputSender,
    core: std::thread::JoinHandle<()>,
    wait: impl FnOnce() -> Option<Result<(), CoreFailure>>,
    rescue: impl FnOnce(),
    shutdown: impl FnOnce(),
) -> Result<(), Failure> {
    let ran = ned_base::trace::catch(run);
    stop.send(UiMsg::Lifecycle(LifecycleEvent::QuitRequested {
        source: QuitSource::Ended,
    }));
    drop(stop);
    // A start that already failed must not reach `running` while we wait for the copies.
    if ran.is_err()
        && let Some(writer) = writer.take()
    {
        writer.failed();
    }
    let ended = wait();
    if ended.is_none() {
        tracing::error!(
            target: "ned",
            "the core thread did not end within {} s; exiting without it",
            CORE_EXIT_LIMIT.as_secs()
        );
    }
    let rescue_if_needed = || {
        // A working UI already offered the core's unsaved buffers in its rescue overlay.
        if !matches!(ran, Ok(Ok(_))) {
            rescue();
        }
    };
    let finished = finish_core(core, ended, rescue_if_needed, shutdown);
    let stats = ran
        .unwrap_or_else(|panic| std::panic::resume_unwind(Box::new(panic)))
        .map_err(Failure::Ui)?;
    finished?;
    #[cfg(feature = "probes")]
    probe::note(format!(
        "exit {} {:.1}",
        stats.frames,
        stats.first_frame.map_or(-1.0, |d| d.as_secs_f64() * 1e3)
    ));
    tracing::debug!(target: "ned", frames = stats.frames, first_frame = ?stats.first_frame, "exited");
    Ok(())
}

/// A failed core ran no exit sequence. Rescue its unsaved text before stopping the services.
fn finish_core(
    core: std::thread::JoinHandle<()>,
    ended: Option<Result<(), CoreFailure>>,
    rescue: impl FnOnce(),
    stop: impl FnOnce(),
) -> Result<(), Failure> {
    if !matches!(ended, Some(Ok(()))) {
        rescue();
    }
    let joined = ended.is_some() && core.join().is_ok();
    stop();
    match ended {
        Some(Ok(())) if joined => Ok(()),
        Some(Err(failure)) => Err(Failure::Core(Some(failure))),
        _ => Err(Failure::Core(None)),
    }
}

fn early_config(options: &EarlyOptions) -> EarlyConfig {
    let mut config = EarlyConfig::default();
    if let Some(background) = options.background {
        config.background = background;
    }
    let text = |name| options.get(name).and_then(Value::as_str);
    let flag = |name| options.get(name).and_then(Value::as_bool);
    let int = |name| options.get(name).and_then(Value::as_int);
    if let Some(family) = text("font.family") {
        config.font.family = family.to_owned();
    }
    if let Some(family) = text("font.prose_family") {
        config.font.prose_family = family.to_owned();
    }
    if let Some(lang) = text("font.fallback_lang").filter(|lang| !lang.is_empty()) {
        config.font.fallback_lang = Some(lang.to_owned());
    }
    config.font.text = text_rendering(options);
    if let Some((w, h)) = text("frame.size").and_then(logical_size) {
        config.window.inner_size = Some((f64::from(w), f64::from(h)));
    }
    if let Some(class) = text("frame.class").filter(|class| !class.is_empty()) {
        config.window.app_id = class.to_owned();
    }
    let padding = |name| int(name).and_then(|px| u16::try_from(px).ok());
    if let (Some(x), Some(y)) = (padding("frame.padding_x"), padding("frame.padding_y")) {
        config.window.padding = (x, y);
    }
    match options.get("font.size") {
        Some(Value::Num(points)) => config.font.size_pt = *points as f32,
        Some(Value::Int(points)) => config.font.size_pt = *points as f32,
        _ => {}
    }
    if let Some(on) = flag("frame.decorations") {
        config.window.decorations = on;
    }
    if let Some(percent) = int("frame.opacity") {
        config.window.opacity = percent.clamp(0, 100) as f32 / 100.0;
    }
    if let Some(name) = text("frame.backdrop") {
        config.window.backdrop = ned_display::Backdrop::from_name(name);
    }
    if let Some(radius) = options
        .get("frame.blur")
        .and_then(<f64 as ned_core::option::OptValue>::from_value)
    {
        config.window.blur = ned_display::BlurRadius::new(radius);
    }
    if let Some(on) = flag("frame.maximized") {
        config.window.maximized = on;
    }
    if let Some(title) = text("frame.title") {
        config.window.title = title.to_owned();
    }
    if let Some(ms) = int("startup.first_frame_deadline_ms").and_then(|ms| u64::try_from(ms).ok()) {
        config.first_frame_deadline = Duration::from_millis(ms);
    }
    if let Some(backend) = text("render.backend").and_then(RenderBackend::from_name) {
        config.backend = backend;
    }
    config
}

fn text_rendering(options: &EarlyOptions) -> TextRendering {
    let defaults = ned_render::default_text();
    let text = |name| options.get(name).and_then(Value::as_str);
    let flag = |name| options.get(name).and_then(Value::as_bool);
    let number = |name| match options.get(name) {
        Some(Value::Num(v)) => Some(*v as f32),
        Some(Value::Int(v)) => Some(*v as f32),
        _ => None,
    };
    TextRendering {
        antialiasing: text("font.antialiasing")
            .and_then(Antialiasing::from_name)
            .unwrap_or(defaults.antialiasing),
        subpixel_order: text("font.subpixel_order")
            .and_then(SubpixelOrder::from_name)
            .unwrap_or(defaults.subpixel_order),
        hinting: flag("font.hinting").unwrap_or(defaults.hinting),
        subpixel_positioning: flag("font.subpixel_positioning").unwrap_or(defaults.subpixel_positioning),
        gamma: number("font.gamma").unwrap_or(defaults.gamma),
        contrast: number("font.contrast").unwrap_or(defaults.contrast),
        subpixel_contrast: number("font.subpixel_contrast").unwrap_or(defaults.subpixel_contrast),
    }
}

#[cfg(feature = "offscreen")]
fn screenshots(cpu: CpuPool) -> ned_core::redisplay::shot::Screenshots {
    use ned_base::{CancelToken, Prio};
    use ned_render::{FaceLoading, FontBook};

    ned_core::redisplay::shot::Screenshots(Arc::new(move |snapshot, scale, font, path| {
        let config = shot_font(font);
        let draw = move |_: &CancelToken| {
            let fonts = ned_platform::fonts::system_source()
                .and_then(|source| FontBook::load(&*source, &config, FaceLoading::Inline))
                .map_err(io::Error::other)?;
            ned_app::render_cli::draw_png(&snapshot, fonts, scale, &path).map_err(io::Error::other)
        };
        // Waiting for the GPU should not consume the CPU budget.
        let job = cpu.run(Prio::Io, CancelToken::detached(), draw);
        Box::pin(async move {
            job.await
                .unwrap_or_else(|_| Err(io::Error::other("the screenshot was cancelled")))
        })
    }))
}

/// Use grayscale to avoid LCD fringes when scaling the PNG or viewing it on another display.
#[cfg(feature = "offscreen")]
fn shot_font(font: ned_core::view::frame::FontChoice) -> ned_render::FontConfig {
    use ned_render::FontConfig;

    let base = FontConfig {
        text: TextRendering {
            antialiasing: Antialiasing::Grayscale,
            ..ned_render::default_text()
        },
        ..FontConfig::default()
    };
    ned_app::render_cli::font_config(font, &base)
}

#[derive(Debug, PartialEq)]
enum UiChange {
    Text(TextRendering),
    Font(FontChange),
    FirstFrameDeadline(Duration),
    SmoothScroll(Duration),
    Tearing(bool),
    Backend(RenderBackend),
    QuickTerminalKey(Option<Key>),
}

fn ui_change(param: WindowParam) -> UiChange {
    match param {
        WindowParam::Text(text) => UiChange::Text(text),
        WindowParam::Font(font) => UiChange::Font(FontChange {
            family: font.family.to_string(),
            prose_family: font.prose_family.to_string(),
            size_pt: font.size_pt as f32,
            fallback_lang: font.fallback_lang.map(|lang| lang.to_string()),
        }),
        WindowParam::FirstFrameDeadline(ms) => {
            UiChange::FirstFrameDeadline(Duration::from_millis(u64::from(ms)))
        }
        WindowParam::SmoothScroll(ms) => UiChange::SmoothScroll(Duration::from_millis(u64::from(ms))),
        WindowParam::Tearing(on) => UiChange::Tearing(on),
        WindowParam::Backend(backend) => UiChange::Backend(backend),
        WindowParam::QuickTerminalKey(key) => UiChange::QuickTerminalKey(key),
    }
}

fn to_windows(ui: &UiHandle, param: WindowParam) {
    match ui_change(param) {
        UiChange::Text(text) => ui.set_text(text),
        UiChange::Font(font) => ui.set_font(font),
        UiChange::FirstFrameDeadline(wait) => ui.set_first_frame_deadline(wait),
        UiChange::SmoothScroll(glide) => ui.set_smooth_scroll(glide),
        UiChange::Tearing(on) => ui.set_tearing(on),
        UiChange::Backend(backend) => ui.set_backend(backend),
        UiChange::QuickTerminalKey(key) => ui.set_quick_terminal_key(key),
    }
}

fn real_services(bare: bool) -> ServiceOverrides {
    ServiceOverrides {
        jobs: Some(Arc::new(start_jobs)),
        inspector: Some(Arc::new(|_: &ServiceContext<'_>| proc::inspector())),
        watch: Some(Arc::new(start_watch_hub)),
        store: if bare { None } else { Some(Arc::new(open_stores)) },
        fonts: Some(Arc::new(|_: &ServiceContext<'_>| {
            Arc::new(SystemFonts) as Arc<dyn FontLister>
        })),
        ..ServiceOverrides::default()
    }
}

/// Read on each call to include newly installed fonts.
struct SystemFonts;

impl FontLister for SystemFonts {
    fn families(&self) -> Result<FontFamilies, String> {
        let source = fonts::system_source().map_err(|err| err.to_string())?;
        let names = |list: Vec<String>| list.into_iter().map(Arc::from).collect();
        Ok(FontFamilies {
            all: names(source.families().map_err(|err| err.to_string())?),
            monospace: names(source.monospace_families().map_err(|err| err.to_string())?),
        })
    }
}

fn start_jobs(cx: &ServiceContext<'_>) -> Jobs {
    Jobs::start(cx.rt.clone(), Arc::clone(cx.env)).unwrap_or_else(|err| {
        tracing::warn!(target: "ned", "no process can run: {err}");
        Jobs::null()
    })
}

fn start_watch_hub(cx: &ServiceContext<'_>) -> WatchHub {
    WatchHub::start(Arc::clone(cx.clock)).unwrap_or_else(|err| {
        tracing::warn!(target: "ned", "files are not watched: {err}");
        WatchHub::inert()
    })
}

/// Defer disk reads until `startup.done` or first use, whichever comes first.
fn open_stores(cx: &ServiceContext<'_>) -> StoreService {
    StoreService::open(StoreConfig {
        dir: cx.dirs.state().to_path_buf(),
        cpu: cx.cpu.clone(),
        clock: Arc::clone(cx.clock),
        rt: cx.rt.clone(),
    })
}

/// A core stuck in a Lua loop cannot read the quit request without an interrupt.
fn wait_for_core(
    ended: &mpsc::Receiver<Result<(), CoreFailure>>,
    interrupt: &InterruptState,
) -> Option<Result<(), CoreFailure>> {
    let start = Instant::now();
    loop {
        let left = CORE_EXIT_LIMIT.saturating_sub(start.elapsed());
        match ended.recv_timeout(left.min(INTERRUPT_EVERY)) {
            Ok(how) => return Some(how),
            Err(mpsc::RecvTimeoutError::Disconnected) => return None,
            Err(mpsc::RecvTimeoutError::Timeout) if left.is_zero() => return None,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if start.elapsed() < EXIT_DEADLINE && interrupt.busy_for().is_some() {
                    interrupt.on_quit_key();
                }
            }
        }
    }
}

/// Unix `exec` keeps the PID so signals still reach the editor. Windows starts a new process.
fn again_with_every_driver(owners: Vec<autostart::Primary>) -> ExitCode {
    let program = match autostart::own_program() {
        Ok(program) => program,
        Err(err) => return fail(format_args!("cannot run again: {err}")),
    };
    let mut again = Command::new(program);
    if let Ok(dir) = ned_platform::dirs::launch_dir()
        && dir.is_dir()
    {
        again.current_dir(dir);
    }
    again
        .args(env::args_os().skip(1))
        .env_remove(vulkan::SELECT)
        .env(vulkan::RETRY, "1");
    let err = proc::replace_process(again, owners);
    fail(format_args!("cannot run again: {err}"))
}

/// Strip the source location winit prefixes to its error.
fn no_display_reason(error: &str) -> String {
    let reason = error.rsplit(": ").next().unwrap_or(error);
    reason.trim().trim_end_matches(['.', ')']).to_owned()
}

/// Only a bare editor relies on its command line to reopen files. Visiting a closed file
/// again can recreate a directory the user removed.
fn restart_args(args: &GuiArgs, all: impl Iterator<Item = OsString>) -> Vec<OsString> {
    if args.bare { all.collect() } else { args.options() }
}

/// Restart from the original path to pick up a rebuilt binary. On Unix, `exec` preserves
/// the PID tracked by the service manager.
fn again_restarted(
    mut restart: server::Restart,
    dirs: &Dirs,
    mut owners: Vec<autostart::Primary>,
    options: Vec<OsString>,
) -> ExitCode {
    let program = match autostart::own_program() {
        Ok(program) => program,
        Err(err) => return fail(format_args!("cannot restart: {err}")),
    };
    let stamp = restart.session_handoff(&mut owners);
    let mut command = restarted_command(&program, restart, dirs, options);
    if let Some(stamp) = stamp {
        command.env(server::RESTARTED_GUEST_ENV, stamp.to_string());
    }
    let err = proc::replace_process(command, owners);
    fail(format_args!("cannot restart: {err}"))
}

fn restarted_command(
    program: &Path,
    restart: server::Restart,
    dirs: &Dirs,
    options: Vec<OsString>,
) -> Command {
    let mut again = Command::new(program);
    if let Ok(dir) = ned_platform::dirs::launch_dir()
        && dir.is_dir()
    {
        again.current_dir(dir);
    }
    again.args(options);
    for name in restart.dropped() {
        again.env_remove(name);
    }
    again
        .envs(restart.env)
        .env(
            server::RESTARTED_ENV,
            restart.recovered.map(PathBuf::into_os_string).unwrap_or_default(),
        )
        .env(server::RESTARTED_RUNTIME_ENV, dirs.runtime())
        .envs(restart.kept.vars());
    if autostart::detached() {
        again.env(autostart::DETACHED_ENV, "1");
    }
    again
}

/// On Windows, attaching at exit avoids tying the window to the console's lifetime.
fn fail(why: impl fmt::Display) -> ExitCode {
    ned_platform::gui::say_failure("ned-editor", &why.to_string());
    ExitCode::FAILURE
}

fn finish_probes(status: ExitCode) -> ExitCode {
    #[cfg(feature = "probes")]
    return probe::exit_status(status, probe::finish());
    #[cfg(not(feature = "probes"))]
    status
}

fn audits_status() -> ExitCode {
    #[cfg(feature = "probes")]
    if !probe::audits_clean() {
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_position_on_a_one_letter_file_keeps_the_launch_directory() {
        let mut files = [StartupFile::from(PathBuf::from("x:2:3"))];
        absolute(&mut files, Ok("C:/work".into())).unwrap();
        assert_eq!(files[0].path, Path::new("C:/work/x:2:3"));
    }

    #[test]
    fn drive_relative_files_keep_their_parent_components() {
        let cwd = Path::new("C:/work");
        for drive in ["C:", "D:"] {
            for tail in [r"..\notes.txt", r"..\notes.txt:2:3"] {
                let name = format!("{drive}{tail}");
                let mut files = [StartupFile::from(PathBuf::from(&name))];
                absolute(&mut files, Ok(cwd.to_owned())).unwrap();
                let expected = if ned_platform::RUNNING_ON_WINDOWS {
                    let base = if drive == "C:" {
                        cwd.to_owned()
                    } else {
                        std::path::absolute(drive).unwrap()
                    };
                    base.join(tail)
                } else {
                    cwd.join(name)
                };
                assert_eq!(files[0].path, expected);
            }
        }
    }

    #[test]
    fn a_duplicate_daemon_without_standard_error_logs_the_refusal() {
        let state = ned_platform::test_tools::Scratch::new("duplicate-daemon").unwrap();
        let path = state.join(ned_platform::gui::LOG);
        let log = File::create(&path).unwrap();
        let status = duplicate_daemon(&Endpoint::named("primary"), Some(log));
        assert_eq!(status, ExitCode::FAILURE);
        assert!(
            std::fs::read_to_string(path)
                .unwrap()
                .contains("cannot open files")
        );
    }

    #[test]
    fn a_restart_opens_the_session_not_the_command_lines_files() {
        let words = |args: &[&str]| args.iter().map(OsString::from).collect::<Vec<_>>();
        let all = words(&["--safe", "+3", "old/file.txt", "--", "-x"]);
        let Ok(crate::cli::Command::Gui(args)) = crate::cli::parse(all.clone()) else {
            panic!("the editor's arguments");
        };
        assert_eq!(restart_args(&args, all.into_iter()), words(&["--safe"]));
        let bare = words(&["-Q", "+3", "notes"]);
        let Ok(crate::cli::Command::Gui(args)) = crate::cli::parse(bare.clone()) else {
            panic!("bare editor");
        };
        assert_eq!(restart_args(&args, bare.clone().into_iter()), bare);
        for options in [
            &["--fg-daemon", "-Q"][..],
            &["--daemon"],
            &[autostart::CLIENT_FRAME],
            &[],
        ] {
            let Ok(crate::cli::Command::Gui(args)) = crate::cli::parse(words(options)) else {
                panic!("the editor's arguments");
            };
            assert_eq!(args.options(), words(options));
        }
    }

    #[test]
    fn a_panic_in_the_ui_waits_for_recovery_and_counts_as_a_failed_start() {
        let state = ned_platform::test_tools::Scratch::new("ui-panic").unwrap();
        for failed in [false, true] {
            let opened = Marker::open(&state).unwrap();
            let mut writer = Some(opened.start(marker::RUNNING_AFTER).unwrap());
            let (stop, mut input) = ned_display::input_lane();
            let (tx, ended) = mpsc::channel();
            let (done, joined) = mpsc::channel();
            let core = std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
                assert!(matches!(
                    rt.block_on(input.recv()),
                    Some(UiMsg::Lifecycle(LifecycleEvent::QuitRequested {
                        source: QuitSource::Ended
                    }))
                ));
                let result = if failed {
                    Err(CoreFailure::Runtime(io::ErrorKind::OutOfMemory.into()))
                } else {
                    Ok(())
                };
                tx.send(result).unwrap();
                done.send(()).unwrap();
            });
            let rescued = std::cell::Cell::new(false);
            let stopped = std::cell::Cell::new(false);
            let panic = ned_base::trace::catch(|| {
                run_ui(
                    || panic!("drawing"),
                    &mut writer,
                    stop,
                    core,
                    || wait_for_core(&ended, &InterruptState::default()),
                    || rescued.set(true),
                    || stopped.set(joined.try_recv().is_ok()),
                )
            })
            .unwrap_err();
            assert_eq!(panic.message, "drawing");
            assert!(writer.is_none());
            assert!(stopped.get(), "the core ended before the services stopped");
            assert_eq!(rescued.get(), failed, "only a failed core needs rescue");
        }
        assert!(Marker::open(&state).unwrap().crash_loop());
    }

    #[test]
    fn a_server_without_a_ui_rescues_the_text_of_a_failed_core() {
        let end = |ended| {
            let rescued = std::cell::Cell::new(false);
            let core = std::thread::spawn(|| {});
            let result = finish_core(core, ended, || rescued.set(true), || {});
            (result.is_ok(), rescued.get())
        };
        assert_eq!(
            end(Some(Ok(()))),
            (true, false),
            "its exit sequence kept the text"
        );
        let failed = CoreFailure::Runtime(io::ErrorKind::OutOfMemory.into());
        assert_eq!(end(Some(Err(failed))), (false, true));
        assert_eq!(end(None), (false, true), "it died without a word");
    }

    #[test]
    fn a_restart_onto_another_desktop_session_keeps_the_socket_directory() {
        let scratch = ned_platform::test_tools::Scratch::new("restart-runtime").unwrap();
        let dirs = Dirs::under(&scratch, "restart-runtime").unwrap();
        let restart = server::Restart {
            env: vec![("XDG_RUNTIME_DIR".into(), "/run/another".into())],
            ..Default::default()
        };
        let command = restarted_command(Path::new("ned-editor"), restart, &dirs, Vec::new());
        let set = |name: &str| {
            command
                .get_envs()
                .find(|(key, _)| *key == name)
                .and_then(|(_, value)| value)
                .map(PathBuf::from)
        };
        assert_eq!(set("XDG_RUNTIME_DIR"), Some("/run/another".into()));
        let runtime = set(server::RESTARTED_RUNTIME_ENV).expect("the directory its clients use");
        let elsewhere = Dirs::under(&scratch.join("other"), "restart-runtime").unwrap();
        assert_ne!(elsewhere.runtime(), dirs.runtime());
        let restarted = elsewhere.with_runtime(runtime).unwrap();
        assert_eq!(restarted.runtime(), dirs.runtime());
        assert_eq!(primary_endpoint(&restarted), primary_endpoint(&dirs));
    }

    #[test]
    fn a_core_stuck_busy_is_interrupted_until_it_ends() {
        let interrupt = Arc::new(InterruptState::default());
        let (tx, ended) = mpsc::channel();
        let core = Arc::clone(&interrupt);
        let stuck = std::thread::spawn(move || {
            {
                let _busy = core.busy();
                while !core.fired() {
                    std::thread::yield_now();
                }
            }
            tx.send(Ok(())).expect("the waiter listens");
        });
        let how = wait_for_core(&ended, &interrupt);
        assert!(matches!(how, Some(Ok(()))), "{how:?}");
        stuck.join().expect("the core ends");
    }
}
