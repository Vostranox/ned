// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The ned-api server speaks NDJSON JSON-RPC over a socket or named pipe.
//! Start at idle unless command-line visits need the listener earlier.

pub mod audit;
pub mod conn;
pub mod ext;
pub mod fifo;
pub mod identity;
pub mod listener;
pub mod policy;
pub mod question;
pub mod ring;

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, OnceLock};

use arc_swap::ArcSwap;
use ned_api_proto::methods::InstanceInfoResult;
use ned_base::{CancelToken, ErrorKind, WireId};
use ned_core::api_registry::ApiViews;
use ned_core::event::bus::{Scope, Subscription};
use ned_core::event::kinds::EventKind;
use ned_core::registry::{OwnerClass, RegisterError, Registrar};
use ned_core::runtime::CoreSender;
use ned_core::value::{Callback, Handle, Value};
use ned_core::{CmdError, Cx, Editor};
use ned_platform::dirs::Dirs;
use ned_platform::ipc::{self, instance};
use ned_platform::proc::ProcessInspector;
use ned_proc::EnvPolicy;
use ned_rpc::Offload;
use tokio::runtime::Handle as Runtime;
use tokio::sync::watch;

use self::audit::Audit;
use self::fifo::Fifos;
use self::identity::Roles;
use self::policy::{Allowances, Policies, RateLimits};
use self::ring::{ApiEvent, ApiEvents};
use crate::methods::MethodTable;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The thin client selects its helper role by `argv[0]`.
pub const CLI: &str = "ned";
pub const EDIT_HELPER: &str = "ned-edit";
pub const ASKPASS_HELPER: &str = "ned-askpass";

/// Set in `Editor::ext` if a command-line visit failed.
pub struct StartupFilesFailed;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerOptions {
    pub dir: PathBuf,
    /// The thin `ned` binary, when known; found next to the running executable otherwise.
    pub cli: Option<PathBuf>,
    pub export: bool,
    /// Use a secondary socket even when the primary lock is free.
    pub secondary: bool,
}

impl ServerOptions {
    pub fn from_dirs(dirs: &Dirs) -> ServerOptions {
        ServerOptions {
            dir: instance::socket_dir(dirs.runtime(), dirs.app()),
            cli: None,
            export: true,
            secondary: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoint {
    pub socket: ipc::Endpoint,
    pub instance: String,
    pub cli: Option<PathBuf>,
    pub edit: Option<PathBuf>,
    pub askpass: Option<PathBuf>,
    /// Prepended to `PATH` for terminals and agents.
    pub bin: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    Starting,
    Listening,
    Down(String),
}

pub(crate) struct Shared {
    pub(crate) pid: u32,
    pub(crate) startup_files_ok: watch::Sender<Option<bool>>,
    startup_layout: Option<watch::Receiver<()>>,
    edit_clients: parking_lot::Mutex<rustc_hash::FxHashMap<ned_base::CallerId, ned_rpc::Peer>>,
    pub(crate) rt: Runtime,
    pub(crate) core: CoreSender,
    pub(crate) views: ApiViews,
    pub(crate) inspector: Arc<dyn ProcessInspector>,
    pub(crate) env: Arc<EnvPolicy>,
    pub(crate) ring: ApiEvents,
    pub(crate) roles: Roles,
    pub(crate) policies: Policies,
    pub(crate) limits: RateLimits,
    pub(crate) allowances: Allowances,
    pub(crate) fifos: Fifos,
    pub(crate) offload: Offload,
    pub(crate) audit: Audit,
    pub(crate) methods: ArcSwap<MethodTable>,
    pub(crate) endpoint: OnceLock<Endpoint>,
    pub(crate) stop: CancelToken,
    pub(crate) status: watch::Sender<Status>,
}

impl Shared {
    fn listening_endpoint(&self) -> Option<&Endpoint> {
        self.endpoint
            .get()
            .filter(|_| matches!(*self.status.borrow(), Status::Listening))
    }
}

#[derive(Clone)]
pub struct ApiServer {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for ApiServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApiServer")
            .field("endpoint", &self.endpoint())
            .finish_non_exhaustive()
    }
}

impl ApiServer {
    pub fn endpoint(&self) -> Option<&Endpoint> {
        self.shared.listening_endpoint()
    }

    pub async fn ready(&self) -> Result<Endpoint, String> {
        let mut status = self.shared.status.subscribe();
        loop {
            match status.borrow_and_update().clone() {
                Status::Listening => {
                    return self
                        .shared
                        .endpoint
                        .get()
                        .cloned()
                        .ok_or_else(|| "the server listens nowhere".to_owned());
                }
                Status::Down(why) => return Err(why),
                Status::Starting => {}
            }
            status
                .changed()
                .await
                .map_err(|_| "the server is gone".to_owned())?;
        }
    }

    pub fn status(&self) -> Status {
        self.shared.status.borrow().clone()
    }

    pub fn policies(&self) -> &Policies {
        &self.shared.policies
    }

    pub fn audited(&self) -> Vec<audit::Entry> {
        self.shared.audit.recent()
    }

    pub(crate) fn refresh_methods(&self, table: MethodTable) {
        self.shared.methods.store(Arc::new(table));
    }

    pub fn stop(&self) {
        self.shared.stop.cancel();
    }

    /// Stopping the listener leaves accepted connections alive. Flush the edit answers
    /// before the process hands over to its successor or tears down the I/O runtime.
    pub async fn finish_edits(self) {
        let clients = std::mem::take(&mut *self.shared.edit_clients.lock());
        futures_util::future::join_all(clients.values().map(ned_rpc::Peer::close_after_replies)).await;
    }
}

#[cfg(test)]
fn unavailable_listener() -> (ned_app::headless::Harness, ApiServer) {
    let mut h = ned_app::headless::Harness::new(ned_app::headless::HarnessOpts {
        files: vec![("not-a-directory".into(), String::new())],
        ..Default::default()
    })
    .unwrap();
    let options = ServerOptions {
        dir: h.path("not-a-directory"),
        cli: None,
        export: false,
        secondary: false,
    };
    let server = h.update(|cx| start(cx, options).unwrap());
    (h, server)
}

pub fn server(ed: &Editor) -> Option<ApiServer> {
    ed.ext.get::<ApiServer>().cloned()
}

/// Returns the same handle even after shutdown. Wait for [`ApiServer::ready`] before connecting.
pub fn start(cx: &mut Cx<'_>, options: ServerOptions) -> Result<ApiServer, CmdError> {
    let files_ok = cx.editor().ext.get::<StartupFilesFailed>().is_none();
    listen(cx, options, Some(files_ok))
}

fn listen(cx: &mut Cx<'_>, options: ServerOptions, files_ok: Option<bool>) -> Result<ApiServer, CmdError> {
    if let Some(running) = server(cx.editor()) {
        return Ok(running);
    }
    let sv = cx.services().clone();
    let ed = cx.editor();
    let views = ed
        .ext
        .get::<ApiViews>()
        .cloned()
        .ok_or_else(|| CmdError::user("This editor publishes no API view"))?;
    let roles = ed.ext.get_or_default::<Roles>().clone();
    let policies = ed.ext.get_or_default::<Policies>().clone();
    let ring = ApiEvents::default();
    let (status, _) = watch::channel(Status::Starting);
    let shared = Arc::new(Shared {
        pid: std::process::id(),
        startup_files_ok: watch::Sender::new(files_ok),
        startup_layout: ned_core::session::restore::startup_layout(ed),
        edit_clients: Default::default(),
        rt: sv.rt.clone(),
        core: sv.core.clone(),
        views,
        inspector: Arc::clone(&sv.inspector),
        env: Arc::clone(&sv.env),
        ring: ring.clone(),
        roles,
        policies,
        limits: RateLimits::default(),
        allowances: Allowances::default(),
        fifos: Fifos::default(),
        offload: Offload::on(sv.cpu.clone()),
        audit: Audit::new(sv.core.clone()),
        methods: ArcSwap::from_pointee(MethodTable::of(ed)),
        endpoint: OnceLock::new(),
        stop: CancelToken::detached(),
        status,
    });
    let server = ApiServer {
        shared: Arc::clone(&shared),
    };
    let unit = ed.units.open("ned-api server");
    let mut reg = Registrar::new(ed, unit, OwnerClass::Base);
    ring::mirror(&mut reg, ring.clone());
    watch_buffers(&mut reg, &ring, &server);
    reg.editor().ext.insert(ring);
    reg.editor().ext.insert(server.clone());
    sv.rt.spawn(listener::run(shared, options));
    ext::host::on_server(cx);
    Ok(server)
}

pub(crate) fn instance_info(endpoint: Option<&Endpoint>) -> InstanceInfoResult {
    InstanceInfoResult {
        pid: std::process::id(),
        version: VERSION.to_owned(),
        instance: endpoint.map(|e| e.instance.clone()).unwrap_or_default(),
        socket: endpoint.map(|e| e.socket.to_string()).unwrap_or_default(),
    }
}

fn watch_buffers(reg: &mut Registrar<'_>, ring: &ApiEvents, server: &ApiServer) {
    let events = [
        (EventKind::BufferCreated, "buffer.opened"),
        (EventKind::BufferKilled, "buffer.closed"),
        (EventKind::BufferSaved, "buffer.saved"),
    ];
    for (kind, name) in events {
        let ring = ring.clone();
        let callback = move |cx: &mut Cx<'_>, args: &[Value]| {
            if let Some(Value::Handle(Handle::Buffer(b))) = args.first() {
                publish_buffer(cx.editor(), &ring, name, *b);
            }
            Ok(Value::Nil)
        };
        subscribe(reg, kind, Callback::Rust(Rc::new(callback)));
    }
    let reloaded = server.clone();
    let on_reload = move |cx: &mut Cx<'_>, _: &[Value]| {
        reloaded.refresh_methods(MethodTable::of(cx.editor()));
        Ok(Value::Nil)
    };
    subscribe(reg, EventKind::ConfigReloaded, Callback::Rust(Rc::new(on_reload)));
    let stopping = server.clone();
    let ring = ring.clone();
    let on_exit = move |_: &mut Cx<'_>, _: &[Value]| {
        if let Ok(params) = ned_rpc::RawJson::encode(&serde_json::json!({})) {
            ring.publish(ApiEvent {
                name: Arc::from("instance.stopping"),
                params,
            });
        }
        stopping.stop();
        Ok(Value::Nil)
    };
    subscribe(reg, EventKind::Exit, Callback::Rust(Rc::new(on_exit)));
}

/// Subscribes `callback` to every event of `kind`, the hidden buffers' included.
fn subscribe(reg: &mut Registrar<'_>, kind: EventKind, callback: Callback) {
    reg.on(Subscription {
        id: Default::default(),
        kind,
        priority: 0,
        scope: Scope::Global,
        once: false,
        is_async: false,
        callback,
        owner: reg.unit(),
    });
}

fn publish_buffer(ed: &Editor, ring: &ApiEvents, name: &'static str, b: ned_base::BufferId) {
    let buffer = ed.buffers.get(b);
    let params = ned_api_proto::events::BufferEvent {
        buffer: b.to_wire(),
        name: buffer.map(|buf| buf.name().to_string()),
        path: buffer
            .and_then(|buf| buf.file.as_ref())
            .map(|f| ned_platform::path::shown(&f.path).into_owned()),
    };
    if let Ok(params) = ned_rpc::RawJson::encode(&params) {
        ring.publish(ApiEvent {
            name: Arc::from(name),
            params,
        });
    }
}

fn startup_options(ed: &Editor) -> Option<ServerOptions> {
    Some(ServerOptions {
        secondary: ned_core::server::secondary(ed),
        ..ServerOptions::from_dirs(ed.ext.get::<Dirs>()?)
    })
}

/// The launcher and SSH can connect during visits. Other editor requests wait for startup idle.
pub fn before_visits(cx: &mut Cx<'_>) -> Result<Option<ApiServer>, CmdError> {
    startup_options(cx.editor())
        .map(|options| listen(cx, options, None))
        .transpose()
}

fn on_startup(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    let ed = cx.editor();
    if let Some(api) = server(ed) {
        let ok = ed.ext.get::<StartupFilesFailed>().is_none();
        let _ = api.shared.startup_files_ok.send_replace(Some(ok));
    } else if let Some(options) = startup_options(ed) {
        start(cx, options)?;
    }
    Ok(Value::Nil)
}

/// Test executables live in `deps/`, one directory below the thin client.
#[expect(
    clippy::disallowed_methods,
    reason = "called on a blocking thread or by a test"
)]
pub fn sibling_cli(exe: &Path) -> Option<PathBuf> {
    find_cli(exe, |candidate| candidate.is_file())
}

fn find_cli(exe: &Path, exists: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    let dir = exe.parent()?;
    let cli = program_file(CLI);
    dir.ancestors()
        .take(2)
        .map(|base| base.join(&cli))
        .find(|candidate| exists(candidate))
}

pub(crate) fn program_file(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

pub(crate) fn down(what: &str, err: &std::io::Error) -> String {
    format!("{what}: {err} ({})", ErrorKind::of_io(err).as_str())
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    subscribe(reg, EventKind::StartupIdle, Callback::Rust(Rc::new(on_startup)));
    Ok(())
}
