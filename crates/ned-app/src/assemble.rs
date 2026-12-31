// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Shared GUI and headless assembly. Split the parts on the main thread and build the
//! `!Send` editor on the core thread.

use std::ffi::OsString;
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Once};

use arc_swap::ArcSwap;
use ned_base::thread::{self, ThreadHooks};
use ned_base::trace::{self, PanicReport};
use ned_base::{Clock, CpuPool, InterruptState, Kinded, reaper};
use ned_core::AsyncCx;
use ned_core::api_registry::ApiViews;
use ned_core::command::CmdError;
use ned_core::editor::Editor;
use ned_core::redisplay::shot::Screenshots;
use ned_core::registry::{OwnerClass, RegisterError, Registrar};
use ned_core::runtime::feed::InputFeed;
use ned_core::runtime::{
    CoreLoop, CoreSender, FontLister, NoFonts, PublishedViews, ServiceLane, Services, TaskScope, UiWaker,
    WakeKey, service_lane, services,
};
use ned_core::term::TermWaker;
use ned_core::view::frame::WindowSink;
use ned_display::publish::Wake;
use ned_display::{
    BufferIndex, ClipboardClient, InputLane, InputSender, MetricsTable, RouteEpoch, Snapshot, Subscriber,
    input_lane, publish_channel,
};
use ned_platform::dirs::Dirs;
use ned_platform::fs::ssh::{self, Routed, SshConfig, SshVfs};
use ned_platform::fs::{LocalVfs, Vfs};
use ned_platform::proc::{NullInspector, ProcessInspector};
use ned_platform::thread_prio;
use ned_platform::watch::WatchHub;
use ned_proc::{ChildContext, EnvPolicy, Jobs};
use ned_store::StoreService;
use parking_lot::Mutex;

use crate::features::FEATURES;
use crate::runtime::{self, ExitRequest, StartupInfo};

#[derive(Debug, thiserror::Error)]
pub enum AssembleError {
    #[error("registering {what}: {source}")]
    Register {
        what: &'static str,
        source: RegisterError,
    },
}

impl Kinded for AssembleError {
    fn kind(&self) -> ned_base::ErrorKind {
        match self {
            AssembleError::Register { source, .. } => source.kind(),
        }
    }
}

pub struct ServiceContext<'a> {
    pub rt: &'a tokio::runtime::Handle,
    pub cpu: &'a CpuPool,
    pub clock: &'a Arc<dyn Clock>,
    pub core: &'a CoreSender,
    /// The environment children start from.
    pub env: &'a Arc<EnvPolicy>,
    pub dirs: &'a Dirs,
}

impl fmt::Debug for ServiceContext<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServiceContext")
            .field("dirs", self.dirs)
            .finish_non_exhaustive()
    }
}

pub type ServiceFactory<T> = Arc<dyn Fn(&ServiceContext<'_>) -> T + Send + Sync>;

pub type VfsLayer = Arc<dyn Fn(Arc<dyn Vfs>) -> Arc<dyn Vfs> + Send + Sync>;

/// Unset services are inert or in memory. An unset `vfs` leaves the file system unwrapped.
#[derive(Clone, Default)]
pub struct ServiceOverrides {
    pub jobs: Option<ServiceFactory<Jobs>>,
    pub watch: Option<ServiceFactory<WatchHub>>,
    pub store: Option<ServiceFactory<StoreService>>,
    pub inspector: Option<ServiceFactory<Arc<dyn ProcessInspector>>>,
    /// Used until the UI hands over its clipboard.
    pub clipboard: Option<ServiceFactory<ClipboardClient>>,
    pub fonts: Option<ServiceFactory<Arc<dyn FontLister>>>,
    pub vfs: Option<VfsLayer>,
}

impl ServiceOverrides {
    /// `other` fills only the missing services.
    #[must_use]
    pub fn or(self, other: Self) -> Self {
        Self {
            jobs: self.jobs.or(other.jobs),
            watch: self.watch.or(other.watch),
            store: self.store.or(other.store),
            inspector: self.inspector.or(other.inspector),
            clipboard: self.clipboard.or(other.clipboard),
            fonts: self.fonts.or(other.fonts),
            vfs: self.vfs.or(other.vfs),
        }
    }
}

impl fmt::Debug for ServiceOverrides {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServiceOverrides")
            .field("jobs", &self.jobs.is_some())
            .field("watch", &self.watch.is_some())
            .field("store", &self.store.is_some())
            .field("inspector", &self.inspector.is_some())
            .field("clipboard", &self.clipboard.is_some())
            .field("fonts", &self.fonts.is_some())
            .field("vfs", &self.vfs.is_some())
            .finish()
    }
}

pub struct AssemblyConfig {
    pub clock: Arc<dyn Clock>,
    pub services_rt: tokio::runtime::Handle,
    pub cpu: CpuPool,
    pub dirs: Dirs,
    /// The default directory of `scratch` (the directory ned started in).
    pub cwd: PathBuf,
    pub size_px: (u32, u32),
    pub scale: f32,
    /// The font metrics until the UI sends its own.
    pub metrics: MetricsTable,
    /// The publisher wakes the UI only once between snapshot pickups.
    pub wake_ui: Wake,
    pub services: ServiceOverrides,
}

impl fmt::Debug for AssemblyConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AssemblyConfig")
            .field("dirs", &self.dirs)
            .field("cwd", &self.cwd)
            .field("size_px", &self.size_px)
            .field("services", &self.services)
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
pub struct CoreParts {
    pub services: Services,
    pub input: InputLane,
    pub lane: ServiceLane,
    pub dirs: Dirs,
    pub cwd: PathBuf,
    pub size_px: (u32, u32),
    pub scale: f32,
    pub exit: ExitRequest,
    pub feed: InputFeed,
    /// Set before the core starts. Without a sink, window changes wait for the next start.
    pub window: Option<WindowSink>,
    pub screenshots: Option<Screenshots>,
    pub term_waker: Option<TermWaker>,
    pub views: PublishedViews,
    pub hosts: Arc<SshVfs>,
}

#[derive(Debug)]
pub struct UiParts {
    pub input: InputSender,
    pub snapshots: Subscriber,
    pub interrupt: Arc<InterruptState>,
    pub route: RouteEpoch,
    pub metrics: Arc<ArcSwap<MetricsTable>>,
    /// Every buffer's text as of the last batch, for rescue copies when the core is stuck.
    pub rescue: Arc<ArcSwap<BufferIndex>>,
}

/// Call once on the main thread before starting other threads.
/// macOS may start with a limit of only 256 file descriptors.
pub fn init_process() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        let _ = ned_platform::raise_fd_limit(ned_platform::FD_LIMIT);
        // Resolve the grammar directories before the core registers language packs.
        ned_lang::grammar::source_roots();
        trace::install_panic_hook();
        let hooks = ThreadHooks {
            on_start: Some(thread_prio::start_hook()),
            on_death: Some(Box::new(|death| {
                report_contained(&format!("thread {} died", death.name), &death.panic);
            })),
            on_contained: Some(Box::new(|role, panic| {
                report_contained(&format!("{role:?} thread"), panic);
            })),
        };
        // Hooks installed by an earlier caller stay in place.
        let _ = thread::install_hooks(hooks);
        reaper::start();
    });
}

/// Jobs must never inherit this instance's restart or detached launch markers.
static OWN_VARIABLES: Mutex<Vec<(OsString, Option<OsString>)>> = Mutex::new(Vec::new());

/// Call before [`parts`] so jobs inherit `original` (`None` unsets the variable).
pub fn keep_from_children(name: impl Into<OsString>, original: Option<OsString>) {
    OWN_VARIABLES.lock().push((name.into(), original));
}

static LOGIN_IMPORT: Mutex<Option<std::thread::JoinHandle<LoginImport>>> = Mutex::new(None);

type LoginImport = Result<Vec<(OsString, OsString)>, String>;

/// Start after [`init_process`] so children of desktop launches get the user's `PATH`.
/// [`parts`] waits for the import before starting jobs. Tests must never run the user's profile.
pub fn import_login_environment() {
    use ned_platform::env::login::{self, Launch};
    if !login::needs_import(Launch::current()) || ned_platform::dirs::test_guard_armed() {
        return;
    }
    let Some(shell) = std::env::var_os("SHELL").filter(|shell| !shell.is_empty()) else {
        return;
    };
    let shell = PathBuf::from(shell);
    #[expect(clippy::disallowed_methods, reason = "waits on the import's own thread")]
    let run = move || -> LoginImport {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|err| err.to_string())?;
        rt.block_on(login::import(&shell, login::TIMEOUT))
            .map_err(|err| err.to_string())
    };
    let handle = thread::builder().name("ned-login-env".to_owned()).spawn(move || {
        thread::enter_role(thread::Role::Io);
        run()
    });
    match handle {
        Ok(handle) => *LOGIN_IMPORT.lock() = Some(handle),
        Err(err) => tracing::warn!(target: "ned_app", %err, "cannot import the login environment"),
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "waits for the import before the core starts"
)]
fn child_environment() -> (Vec<(OsString, OsString)>, Option<String>) {
    let imported = LOGIN_IMPORT.lock().take().map(|handle| {
        handle
            .join()
            .unwrap_or_else(|_| Err("the import's thread panicked".to_owned()))
    });
    let own = OWN_VARIABLES.lock();
    match imported {
        Some(Ok(env)) => (without_own(env.into_iter(), &own), None),
        Some(Err(err)) => (without_own(std::env::vars_os(), &own), Some(err)),
        None => (without_own(std::env::vars_os(), &own), None),
    }
}

fn without_own(
    env: impl Iterator<Item = (OsString, OsString)>,
    own: &[(OsString, Option<OsString>)],
) -> Vec<(OsString, OsString)> {
    let mut env: Vec<(OsString, OsString)> = env
        .filter(|(name, _)| own.iter().all(|(own, _)| own != name))
        .collect();
    env.extend(
        own.iter()
            .filter_map(|(name, original)| original.clone().map(|value| (name.clone(), value))),
    );
    env
}

/// A worker on a services runtime belongs to that editor. A shared worker, such as the
/// reaper, has no such identity and can only be attributed with a single live editor.
struct PanicSink {
    runtime: tokio::runtime::Id,
    core: CoreSender,
}

static SINKS: Mutex<Vec<std::sync::Weak<PanicSink>>> = Mutex::new(Vec::new());

fn panic_destination(
    sinks: &[std::sync::Weak<PanicSink>],
    runtime: Option<tokio::runtime::Id>,
) -> Option<CoreSender> {
    let mut live = sinks
        .iter()
        .filter_map(std::sync::Weak::upgrade)
        .filter(|sink| runtime.is_none_or(|id| sink.runtime == id));
    let first = live.next()?;
    live.next().is_none().then(|| first.core.clone())
}

fn report_contained(what: &str, panic: &PanicReport) {
    let runtime = tokio::runtime::Handle::try_current().ok().map(|rt| rt.id());
    let Some(core) = panic_destination(&SINKS.lock(), runtime) else {
        tracing::error!(target: "ned_app", "{what}: {panic}");
        return;
    };
    let (what, panic) = (what.to_owned(), panic.clone());
    core.apply("contained panic", move |cx| {
        cx.editor().report_error(&what, &CmdError::Internal(panic));
    });
}

pub fn parts(cfg: AssemblyConfig) -> (CoreParts, UiParts) {
    let (core_tx, lane) = service_lane();
    let (input_tx, input) = input_lane();
    let exit = ExitRequest::new(&input_tx);
    let feed = InputFeed::new(input_tx.downgrade());
    let route = RouteEpoch::new();
    let interrupt = Arc::new(InterruptState::default());
    let repaint_tx = core_tx.clone();
    let wake_ui = Arc::clone(&cfg.wake_ui);
    let (publisher, snapshots) = publish_channel(
        Snapshot::default(),
        cfg.wake_ui,
        Arc::new(move || repaint_tx.wake(WakeKey::Redisplay)),
    );
    let metrics = Arc::new(ArcSwap::from_pointee(cfg.metrics));
    let (base, import_failed) = child_environment();
    let env = Arc::new(EnvPolicy::new(base));
    if let Some(err) = import_failed {
        core_tx.apply("login environment", move |cx| {
            cx.editor()
                .message(format!("The login shell's environment was not imported: {err}"));
        });
    }
    let context = ServiceContext {
        rt: &cfg.services_rt,
        cpu: &cfg.cpu,
        clock: &cfg.clock,
        core: &core_tx,
        env: &env,
        dirs: &cfg.dirs,
    };
    let made = &cfg.services;
    let jobs = made.jobs.as_ref().map_or_else(Jobs::null, |f| f(&context));
    let store = made
        .store
        .as_ref()
        .map_or_else(StoreService::in_memory, |f| f(&context));
    let watch = made.watch.as_ref().map_or_else(WatchHub::inert, |f| f(&context));
    let inspector = made.inspector.as_ref().map_or_else(
        || Arc::new(NullInspector) as Arc<dyn ProcessInspector>,
        |f| f(&context),
    );
    let clipboard = made
        .clipboard
        .as_ref()
        .map_or_else(ClipboardClient::in_memory, |f| f(&context));
    let fonts = made
        .fonts
        .as_ref()
        .map_or_else(|| Arc::new(NoFonts) as Arc<dyn FontLister>, |f| f(&context));
    let hosts = remote_files(&cfg.services_rt, &cfg.dirs, &env, &core_tx);
    let vfs: Arc<dyn Vfs> = Arc::new(Routed::new(
        Arc::new(LocalVfs::new(cfg.cpu.clone())),
        Arc::clone(&hosts),
    ));
    let vfs = match &made.vfs {
        Some(layer) => layer(vfs),
        None => vfs,
    };
    let services = Services {
        clock: cfg.clock,
        interrupt: Arc::clone(&interrupt),
        core: core_tx,
        ui: UiWaker::new(move || wake_ui()),
        rt: cfg.services_rt,
        cpu: cfg.cpu,
        jobs,
        env,
        store,
        vfs,
        watch,
        inspector,
        clipboard,
        fonts,
        publisher,
        metrics: Arc::clone(&metrics),
        route: route.clone(),
    };
    let views = PublishedViews::default();
    let rescue = Arc::clone(&views.rescue);
    let core = CoreParts {
        services,
        input,
        lane,
        dirs: cfg.dirs,
        cwd: cfg.cwd,
        size_px: cfg.size_px,
        scale: cfg.scale,
        exit,
        feed,
        window: None,
        screenshots: None,
        term_waker: None,
        views,
        hosts,
    };
    let ui = UiParts {
        input: input_tx,
        snapshots,
        interrupt,
        route,
        metrics,
        rescue,
    };
    (core, ui)
}

/// Read the environment at each `ssh` launch because the API server exports askpass later.
fn remote_files(
    rt: &tokio::runtime::Handle,
    dirs: &Dirs,
    env: &Arc<EnvPolicy>,
    core: &CoreSender,
) -> Arc<SshVfs> {
    let env = Arc::clone(env);
    Arc::new(SshVfs::new(SshConfig {
        rt: rt.clone(),
        env: Arc::new(move || env.build(ChildContext::Job, &[])),
        control_dir: ssh::control_dir(dirs.runtime()),
        events: ned_core::files::remote::events(core.clone()),
    }))
}

pub fn build_core(parts: CoreParts) -> Result<CoreLoop, AssembleError> {
    let CoreParts {
        services,
        input,
        lane,
        dirs,
        cwd,
        size_px,
        scale,
        exit,
        feed,
        window,
        screenshots,
        term_waker,
        views,
        hosts,
    } = parts;
    let mut editor = Editor::new(services.route.clone());
    register(&mut editor)?;
    let sink = Arc::new(PanicSink {
        runtime: services.rt.id(),
        core: services.core.clone(),
    });
    {
        let mut sinks = SINKS.lock();
        sinks.retain(|s| s.strong_count() != 0);
        sinks.push(Arc::downgrade(&sink));
    }
    editor.ext.insert(sink);
    editor.ext.insert(exit);
    editor.ext.insert(feed);
    if let Some(window) = window {
        if services.metrics.load().prose.is_none() {
            editor
                .ext
                .insert(ned_core::view::frame::InitialFontMetrics::default());
        }
        editor.ext.insert(window);
    }
    if let Some(screenshots) = screenshots {
        editor.ext.insert(screenshots);
    }
    ned_platform::remote::provide(Arc::clone(&hosts));
    ned_core::files::remote::provide(&mut editor, hosts);
    editor.ext.insert(dirs);
    editor.ext.insert(ApiViews(Arc::clone(&views.api)));
    editor.ext.insert(term_waker.unwrap_or_else(TermWaker::inert));
    // `ned_app::runtime` replaces it with how the GUI started.
    editor.ext.insert(StartupInfo::default());
    editor.start(cwd, size_px, scale);
    let core = AsyncCx::new(editor, services);
    read_local_zone(&core);
    // Bind built-in keys before features, the scheme and user files.
    // A failed key file rolls back only its own bindings.
    ned_lua::unit::run_keys(&core);
    start_features(&core);
    Ok(CoreLoop::new(core, input, lane, views))
}

/// Reading the local time zone can block the core.
fn read_local_zone(core: &AsyncCx) {
    let cpu = core.services().cpu.clone();
    core.spawn(TaskScope::Detached, "startup.zone", async move {
        services::local_zone(&cpu).await;
    });
}

fn register(editor: &mut Editor) -> Result<(), AssembleError> {
    type Install = fn(&mut Registrar<'_>) -> Result<(), RegisterError>;
    let layers: [(&'static str, Install); 6] = [
        ("ned-core", ned_core::install),
        ("ned-edit", ned_edit::install),
        ("ned-lua", ned_lua::install),
        ("ned-complete", ned_complete::install),
        ("ned-api", ned_api::install),
        ("ned-app", runtime::install),
    ];
    for (what, install) in layers {
        let unit = editor.units.open(what);
        install(&mut Registrar::new(editor, unit, OwnerClass::Base))
            .map_err(|source| AssembleError::Register { what, source })?;
    }
    for feature in FEATURES {
        let unit = editor.units.open(feature.name());
        feature
            .register(&mut Registrar::new(editor, unit, OwnerClass::Base))
            .map_err(|source| AssembleError::Register {
                what: feature.name(),
                source,
            })?;
    }
    Ok(())
}

/// Startup buffers bypassed activation, so enable their globalized minor modes after features start.
fn start_features(core: &AsyncCx) {
    let started = core.update(|cx| {
        for feature in FEATURES {
            if let Err(err) = feature.start(cx) {
                cx.editor().message(format!("[ned][error] {err}"));
            }
        }
        ned_core::mode::activate::globalize_unactivated(cx);
    });
    if let Err(err) = started {
        tracing::error!(target: "ned_app", "{err}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlapping_editors_do_not_steal_worker_reports() {
        let make = || {
            let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
            let sink = Arc::new(PanicSink {
                runtime: rt.handle().id(),
                core: service_lane().0,
            });
            (rt, sink)
        };
        let (_a, a) = make();
        let (_b, b) = make();
        let sinks = [Arc::downgrade(&a), Arc::downgrade(&b)];
        assert!(panic_destination(&sinks, None).is_none());
        assert!(panic_destination(&sinks, Some(a.runtime)).is_some());
        let old = b.runtime;
        drop(b);
        assert!(panic_destination(&sinks, Some(old)).is_none());
        assert!(panic_destination(&sinks, None).is_some());
    }

    fn pairs(items: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
        items
            .iter()
            .map(|(n, v)| (OsString::from(n), OsString::from(v)))
            .collect()
    }

    #[test]
    fn children_never_see_what_ned_set_for_itself() {
        let env = pairs(&[
            ("PATH", "/bin"),
            ("VK_LOADER_DRIVERS_SELECT", "*intel*"),
            ("LANG", "C"),
        ]);
        let own = [
            (OsString::from("VK_LOADER_DRIVERS_SELECT"), None),
            (OsString::from("LANG"), Some(OsString::from("de_DE.UTF-8"))),
        ];
        assert_eq!(
            without_own(env.into_iter(), &own),
            pairs(&[("PATH", "/bin"), ("LANG", "de_DE.UTF-8")]),
            "removed when ned set it, restored when the user had it"
        );
    }
}
