// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! API scenarios connect real clients to the harness socket. Caller identity needs the real
//! process inspector. Helper scenarios need `ned` built alongside `ned-editor`.
//! The `wait*` calls use wall-clock time while the core runs.

use std::cell::RefCell;
use std::ffi::OsString;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use ned_api::methods::reach::AgentProject;
use ned_api::methods::{from_json, to_json};
use ned_api::server::identity::{self, Grant};
use ned_api::server::policy::CallerClass;
use ned_api::server::{self, ServerOptions};
use ned_api_proto::client::Client;
use ned_api_proto::methods::{Initialize, InitializeParams};
use ned_base::{InterruptState, SessionId, WireId};
use ned_core::edit_session;
use ned_core::event::EventKind;
use ned_core::value::Value;
use ned_platform::ipc::instance;
use ned_proc::ChildContext;
use ned_rpc::RawJson;
use parking_lot::Mutex;

use super::{count, map};
use crate::assemble::{ServiceContext, ServiceOverrides};
use crate::headless::harness::{Harness, call_limit};

type Outcome = Result<serde_json::Value, (String, String)>;

type Slot<T> = Arc<Mutex<Option<T>>>;

#[derive(Clone, Debug)]
struct Finished {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

struct Pending {
    outcome: Slot<Outcome>,
    task: tokio::task::AbortHandle,
}

/// Client, call and process numbers are one-based and local to this harness and thread.
struct State {
    /// Keep this address unique across harnesses on the same thread.
    harness: Arc<InterruptState>,
    clients: Vec<Arc<Client>>,
    pending: Vec<Pending>,
    processes: Vec<Slot<Finished>>,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

pub fn services() -> ServiceOverrides {
    ServiceOverrides {
        inspector: Some(Arc::new(|_: &ServiceContext<'_>| ned_platform::proc::inspector())),
        ..ServiceOverrides::default()
    }
}

pub fn call(h: &mut Harness, call: &str, args: Vec<Value>) -> Result<Value, String> {
    match call {
        "start" => start(h),
        // The harness normally skips the idle event that starts the Claude IDE server when enabled.
        "startup_idle" => {
            h.update(|cx| cx.emit(EventKind::StartupIdle, None, Vec::new()));
            h.settle();
            Ok(Value::Nil)
        }
        "client" => client(h, &args),
        "call" => {
            let pending = send(h, &args)?;
            match wait(h, pending, call_limit())? {
                Ok(result) => Ok(from_json(&result)),
                Err((kind, message)) => Err(format!("{kind}: {message}")),
            }
        }
        "close" => {
            let n = number(&args, 0, "close takes a client")?;
            let client = with_state(h, |s| s.clients.get(n - 1).cloned()).ok_or("no such client")?;
            client.close();
            Ok(Value::Nil)
        }
        "try" => {
            let pending = send(h, &args)?;
            Ok(outcome_value(wait(h, pending, call_limit())?))
        }
        "send" => Ok(Value::Int(count(send(h, &args)?))),
        "poll" => {
            let pending = number(&args, 0, "poll takes a pending call")?;
            run_until_quiet(h);
            Ok(
                with_state(h, |s| s.pending.get(pending - 1).map(|p| Arc::clone(&p.outcome)))
                    .and_then(|slot| slot.lock().clone())
                    .map_or(Value::Nil, outcome_value),
            )
        }
        "cancel" => {
            let pending = number(&args, 0, "cancel takes a pending call")?;
            let (task, slot) = with_state(h, |s| {
                s.pending
                    .get(pending - 1)
                    .map(|p| (p.task.clone(), Arc::clone(&p.outcome)))
            })
            .ok_or("no such pending call")?;
            // Abort only schedules the drop. Wait for ned-rpc to queue the cancellation before
            // the scenario sends another request on this connection.
            task.abort();
            h.wait_for(|_| task.is_finished(), call_limit())
                .map_err(|_| format!("call {pending} did not stop after cancellation"))?;
            slot.lock()
                .get_or_insert_with(|| Err(("cancelled".to_owned(), "the scenario cancelled it".to_owned())));
            Ok(Value::Nil)
        }
        "wait" => {
            let pending = number(&args, 0, "wait takes a pending call")?;
            Ok(outcome_value(wait(h, pending, limit(&args, 1))?))
        }
        "spawn" => spawn(h, &args),
        "process" => {
            let n = number(&args, 0, "process takes a process")?;
            run_until_quiet(h);
            Ok(with_state(h, |s| s.processes.get(n - 1).cloned())
                .and_then(|slot| slot.lock().clone())
                .map_or(Value::Nil, finished_value))
        }
        "wait_process" => {
            let n = number(&args, 0, "wait_process takes a process")?;
            let slot = with_state(h, |s| s.processes.get(n - 1).cloned()).ok_or("no such process")?;
            h.wait_for(|_| slot.lock().is_some(), limit(&args, 1))
                .map_err(|_| format!("process {n} still runs"))?;
            Ok(slot.lock().clone().map_or(Value::Nil, finished_value))
        }
        "sessions" => Ok(Value::List(
            sessions(h)
                .into_iter()
                .map(|n| Value::Str(Arc::from(n)))
                .collect(),
        )),
        "wait_session" => {
            h.wait_for(|h| !sessions_of(h).is_empty(), limit(&args, 0))
                .map_err(|_| "no edit session opened".to_owned())?;
            Ok(sessions(h)
                .into_iter()
                .next()
                .map_or(Value::Nil, |n| Value::Str(Arc::from(n))))
        }
        "wait_screen" => {
            let Some(Value::Str(wanted)) = args.first() else {
                return Err("wait_screen takes the text to wait for".into());
            };
            Ok(Value::Bool(
                h.wait_for(|h| h.screen().contains(wanted.as_ref()), limit(&args, 1))
                    .is_ok(),
            ))
        }
        "wait_toast" => {
            let Some(Value::Str(wanted)) = args.first() else {
                return Err("wait_toast takes the text to wait for".into());
            };
            Ok(Value::Bool(
                h.wait_for(|h| toast_shows(h, wanted), limit(&args, 1)).is_ok(),
            ))
        }
        "audit" => audit(h),
        _ => Err(super::unknown("api", call)),
    }
}

fn toast_shows(h: &Harness, text: &str) -> bool {
    h.snapshot()
        .frames
        .iter()
        .flat_map(|frame| frame.floats.iter())
        .any(|float| float.rows.iter().any(|row| row.text.contains(text)))
}

fn with_state<R>(h: &Harness, f: impl FnOnce(&mut State) -> R) -> R {
    let harness = Arc::clone(&h.core().services().interrupt);
    STATE.with_borrow_mut(|slot| {
        if slot.as_ref().is_some_and(|s| !Arc::ptr_eq(&s.harness, &harness)) {
            *slot = None;
        }
        let state = slot.get_or_insert_with(|| State {
            harness,
            clients: Vec::new(),
            pending: Vec::new(),
            processes: Vec::new(),
        });
        f(state)
    })
}

const CLI_SOURCES: [&str; 5] = [
    "crates/ned/src/bin/ned.rs",
    "crates/ned/Cargo.toml",
    "crates/ned-cli/src",
    "crates/ned-cli/Cargo.toml",
    "crates/ned-api-proto/src",
];

fn newest(path: &Path) -> Option<SystemTime> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_dir() {
        return meta.modified().ok();
    }
    std::fs::read_dir(path)
        .ok()?
        .filter_map(Result::ok)
        .filter_map(|entry| newest(&entry.path()))
        .max()
}

/// Even indirect calls such as Git invoking `ned-edit` must use a current CLI.
fn fresh(cli: &Path) -> Result<(), String> {
    let Some(root) = ned_platform::path::checkout_root() else {
        return Ok(());
    };
    let sources = CLI_SOURCES
        .iter()
        .filter_map(|source| newest(&root.join(source)))
        .max();
    let built = std::fs::metadata(cli).and_then(|m| m.modified()).ok();
    match (sources, built) {
        (Some(sources), Some(built)) if built < sources => Err(format!(
            "{} is older than its sources: run `cargo build -p ned`",
            cli.display()
        )),
        _ => Ok(()),
    }
}

fn start(h: &mut Harness) -> Result<Value, String> {
    let dirs = h.isolation().dirs().clone();
    let options = ServerOptions {
        dir: instance::socket_dir(dirs.runtime(), dirs.app()),
        cli: std::env::current_exe()
            .ok()
            .and_then(|exe| server::sibling_cli(&exe)),
        export: true,
        secondary: false,
    };
    let project = h.fixture().dir().to_path_buf();
    let running = h
        .update(|cx| {
            let known = cx.editor().ext.get::<AgentProject>().cloned();
            // Give synthetic agent sessions a project when the editor has no record of them.
            cx.editor().ext.insert(AgentProject(Rc::new(move |ed, session| {
                known
                    .as_ref()
                    .and_then(|known| (known.0)(ed, session))
                    .or_else(|| Some(project.clone()))
            })));
            server::start(cx, options)
        })
        .map_err(|err| err.to_string())?;
    let ready = h
        .services_runtime()
        .block_on(async { tokio::time::timeout(call_limit(), running.ready()).await })
        .map_err(|_| "the server did not start listening".to_owned())??;
    let path = |p: Option<PathBuf>| {
        p.map_or(Value::Nil, |p| {
            Value::Str(Arc::from(ned_platform::path::shown(&p).as_ref()))
        })
    };
    Ok(map(vec![
        ("socket", Value::Str(Arc::from(ready.socket.to_string()))),
        ("instance", Value::Str(Arc::from(ready.instance))),
        ("cli", path(ready.cli)),
        ("edit", path(ready.edit)),
        ("askpass", path(ready.askpass)),
    ]))
}

fn client(h: &mut Harness, args: &[Value]) -> Result<Value, String> {
    let spec = match args.first() {
        Some(Value::Map(spec)) => Some(Rc::clone(spec)),
        None | Some(Value::Nil) => None,
        Some(_) => return Err("client takes a table {class, session}".into()),
    };
    let field = |name: &str| spec.as_ref().and_then(|s| s.get(name).cloned());
    let class = match field("class") {
        None => CallerClass::User,
        Some(Value::Str(name)) => {
            CallerClass::parse(&name).ok_or_else(|| format!("no caller class {name}"))?
        }
        Some(_) => return Err("a client's class is a string".into()),
    };
    let session = match field("session") {
        Some(Value::Int(n)) => u64::try_from(n).ok().map(wire_id::<SessionId>),
        _ => None,
    };
    let (socket, token) = h.update(|cx| {
        let ed = cx.editor();
        let socket = server::server(ed).and_then(|s| s.endpoint().map(|e| e.socket.clone()));
        // Connections from the harness already count as the user. A token narrows that grant.
        let token = (class != CallerClass::User)
            .then(|| identity::roles(ed).map(|roles| roles.issue_token(Grant { class, session })))
            .flatten()
            .transpose();
        (socket, token)
    });
    let token = token.map_err(|err| err.to_string())?;
    let socket = socket.ok_or("start the server first: t.api.start()")?;
    let connected = h.services_runtime().block_on(async move {
        let client = Client::connect(&socket).await?;
        if let Some(token) = token {
            let params = InitializeParams {
                token: Some(token),
                ..InitializeParams::default()
            };
            client.request::<Initialize>(&params).await?;
        }
        Ok::<_, ned_api_proto::client::ClientError>(client)
    });
    let client = connected.map_err(|err| err.to_string())?;
    Ok(Value::Int(count(with_state(h, |s| {
        s.clients.push(Arc::new(client));
        s.clients.len()
    }))))
}

fn send(h: &mut Harness, args: &[Value]) -> Result<usize, String> {
    let n = number(args, 0, "a call takes a client, a method and its parameters")?;
    let Some(Value::Str(method)) = args.get(1) else {
        return Err("a call takes a method's name".into());
    };
    let params = match args.get(2) {
        None | Some(Value::Nil) => None,
        Some(value) => Some(RawJson::encode(&to_json(value)).map_err(|err| err.to_string())?),
    };
    let client = with_state(h, |s| s.clients.get(n - 1).cloned()).ok_or("no such client")?;
    let slot: Slot<Outcome> = Arc::default();
    let filled = Arc::clone(&slot);
    let method = method.to_string();
    let (queued, sent) = tokio::sync::oneshot::channel();
    let task = h.services_runtime().spawn(async move {
        let mut call = std::pin::pin!(client.call(&method, params));
        // Poll before signalling so the server receives requests in scenario order.
        let first = futures_util::poll!(call.as_mut());
        let _ = queued.send(());
        let answer = match first {
            std::task::Poll::Ready(answer) => answer,
            std::task::Poll::Pending => call.await,
        };
        let outcome = match answer {
            Ok(result) => result
                .decode::<serde_json::Value>()
                .map_err(|err| ("protocol".to_owned(), err.to_string())),
            Err(err) => Err(match err.remote() {
                Some(remote) => (
                    remote.data_kind().unwrap_or("internal").to_owned(),
                    remote.message.clone(),
                ),
                None => (ned_base::Kinded::kind(&err).as_str().to_owned(), err.to_string()),
            }),
        };
        *filled.lock() = Some(outcome);
    });
    h.services_runtime()
        .block_on(sent)
        .map_err(|_| "the call's task ended before it was sent".to_owned())?;
    let task = task.abort_handle();
    Ok(with_state(h, |s| {
        s.pending.push(Pending { outcome: slot, task });
        s.pending.len()
    }))
}

fn wait(h: &mut Harness, n: usize, limit: Duration) -> Result<Outcome, String> {
    let slot = with_state(h, |s| s.pending.get(n - 1).map(|p| Arc::clone(&p.outcome)))
        .ok_or("no such pending call")?;
    h.wait_for(|_| slot.lock().is_some(), limit)
        .map_err(|_| format!("call {n} got no answer within {limit:?}"))?;
    let outcome = slot.lock().clone();
    outcome.ok_or_else(|| format!("call {n} got no answer"))
}

/// Children default to job permissions. Terminal shells and user commands get user permissions.
fn spawn(h: &mut Harness, args: &[Value]) -> Result<Value, String> {
    let Some(Value::List(argv)) = args.first() else {
        return Err("spawn takes a list of arguments".into());
    };
    let argv: Vec<String> = argv.iter().filter_map(Value::as_str).map(str::to_owned).collect();
    let (program, rest) = argv.split_first().ok_or("spawn takes a program")?;
    let cli = h.update(|cx| server::server(cx.editor()).and_then(|s| s.endpoint()?.cli.clone()));
    if let Some(cli) = cli.as_deref() {
        fresh(cli)?;
    }
    let opts = match args.get(1) {
        Some(Value::Map(opts)) => Some(Rc::clone(opts)),
        _ => None,
    };
    let dir = opts
        .as_ref()
        .and_then(|o| o.get("dir").and_then(Value::as_str).map(PathBuf::from))
        .unwrap_or_else(|| h.fixture().dir().to_path_buf());
    let extra: Vec<(OsString, Option<OsString>)> = opts
        .as_ref()
        .and_then(|o| match o.get("env") {
            Some(Value::Map(env)) => Some(
                env.iter()
                    .map(|(k, v)| (OsString::from(k.as_ref()), v.as_str().map(OsString::from)))
                    .collect(),
            ),
            _ => None,
        })
        .unwrap_or_default();
    let role = opts
        .as_ref()
        .and_then(|o| o.get("as").and_then(Value::as_str).map(str::to_owned));
    let roles = if let Some(name) = role.as_deref() {
        if !matches!(name, "terminal" | "agent" | "command") {
            return Err(format!("no role {name} (terminal, agent, command)"));
        }
        Some(
            h.update(|cx| identity::roles(cx.editor()))
                .ok_or("the server's roles are not installed")?,
        )
    } else {
        None
    };
    let session = match opts.as_ref().and_then(|o| o.get("session").cloned()) {
        Some(Value::Int(n)) => u64::try_from(n).unwrap_or(1),
        _ => 1,
    };
    let env = h.core().services().env.build(ChildContext::Job, &extra);
    // The job's PATH may lack Git for Windows' POSIX tools.
    let program = ned_platform::test_tools::posix_program(std::ffi::OsStr::new(program));
    let mut command = match role {
        // The shell waits for its line until its pid is registered, then becomes the program.
        Some(_) => {
            // `read` and `exec` are shell builtins even in Git for Windows, so they need no PATH lookup.
            let mut command = Command::new(ned_platform::test_tools::posix_sh());
            command
                .args(["-c", "read _registered && exec \"$0\" \"$@\""])
                .arg(&program)
                .args(rest)
                .stdin(Stdio::piped());
            command
        }
        None => {
            let mut command = Command::new(&program);
            command.args(rest).stdin(Stdio::null());
            command
        }
    };
    command
        .current_dir(dir)
        .env_clear()
        .envs(env)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = ned_base::spawn_lock::spawn(&mut command)
        .map_err(|err| format!("cannot start {}: {err}", program.to_string_lossy()))?;
    let pid = child.id();
    let mut waiting = WaitingChild {
        child: None,
        roles,
        pid,
    };
    if let Some(roles) = &waiting.roles {
        match role.as_deref() {
            Some("terminal") => roles.register_terminal(pid, wire_id(1)),
            Some("agent") => roles.register_agent(pid, wire_id(session)),
            _ => roles.register_command(pid),
        }
    }
    let stdin = child.stdin.take();
    waiting.child = Some(child);
    let slot: Slot<Finished> = Arc::default();
    let filled = Arc::clone(&slot);
    ned_base::thread::builder()
        .name("ned-test-spawn".into())
        .spawn(move || {
            let finished = match waiting.wait() {
                Ok(out) => Finished {
                    code: out.status.code(),
                    stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
                    stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
                },
                Err(err) => Finished {
                    code: None,
                    stdout: String::new(),
                    stderr: err.to_string(),
                },
            };
            *filled.lock() = Some(finished);
        })
        .map_err(|err| err.to_string())?;
    // The waiter owns both child and role before the shell can exec. EOF cancels the launch.
    if role.is_some() {
        stdin
            .ok_or("the shell has no input")?
            .write_all(b"\n")
            .map_err(|err| err.to_string())?;
    }
    Ok(Value::Int(count(with_state(h, |s| {
        s.processes.push(slot);
        s.processes.len()
    }))))
}

/// Reaps the child even if the waiter thread cannot start. The role lives until the wait ends.
struct WaitingChild {
    child: Option<std::process::Child>,
    roles: Option<identity::Roles>,
    pid: u32,
}

impl WaitingChild {
    fn wait(mut self) -> std::io::Result<std::process::Output> {
        self.child
            .take()
            .ok_or_else(|| std::io::Error::other("no child"))?
            .wait_with_output()
    }
}

impl Drop for WaitingChild {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(roles) = &self.roles {
            roles.forget(self.pid);
        }
    }
}

/// Use generation one for the terminal and session IDs the harness invents.
fn wire_id<I: WireId + Default>(n: u64) -> I {
    I::from_wire((1 << 32) | n).unwrap_or_default()
}

fn sessions_of(h: &Harness) -> Vec<String> {
    h.core()
        .read(|r| {
            let ed = r.editor();
            ed.buffers
                .iter()
                .filter(|(id, _)| edit_session::session_of(ed, *id).is_some())
                .map(|(_, b)| b.name().to_string())
                .collect()
        })
        .unwrap_or_default()
}

fn sessions(h: &mut Harness) -> Vec<String> {
    run_until_quiet(h);
    sessions_of(h)
}

fn audit(h: &mut Harness) -> Result<Value, String> {
    let running = h
        .update(|cx| server::server(cx.editor()))
        .ok_or("the server does not run")?;
    Ok(Value::List(
        running
            .audited()
            .into_iter()
            .map(|entry| {
                map(vec![
                    ("caller", Value::Str(Arc::from(entry.caller))),
                    ("method", Value::Str(Arc::from(entry.method))),
                    ("decision", Value::Str(Arc::from(entry.decision))),
                ])
            })
            .collect(),
    ))
}

fn run_until_quiet(h: &mut Harness) {
    // `wait_for` runs the core to quiet before its first check.
    let _ = h.wait_for(|_| true, call_limit());
}

fn outcome_value(outcome: Outcome) -> Value {
    match outcome {
        Ok(result) => map(vec![("result", from_json(&result))]),
        Err((kind, message)) => map(vec![(
            "error",
            map(vec![
                ("kind", Value::Str(Arc::from(kind))),
                ("message", Value::Str(Arc::from(message))),
            ]),
        )]),
    }
}

fn finished_value(finished: Finished) -> Value {
    map(vec![
        (
            "code",
            finished.code.map_or(Value::Nil, |c| Value::Int(i64::from(c))),
        ),
        ("stdout", Value::Str(Arc::from(finished.stdout))),
        ("stderr", Value::Str(Arc::from(finished.stderr))),
    ])
}

fn number(args: &[Value], i: usize, usage: &str) -> Result<usize, String> {
    match args.get(i) {
        Some(Value::Int(n)) if *n > 0 => usize::try_from(*n).map_err(|_| usage.to_owned()),
        _ => Err(usage.to_owned()),
    }
}

fn limit(args: &[Value], i: usize) -> Duration {
    match args.get(i) {
        Some(Value::Int(ms)) if *ms > 0 => Duration::from_millis(u64::try_from(*ms).unwrap_or(0)),
        _ => call_limit(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_finished_child_loses_its_process_role() {
        let roles = identity::Roles::default();
        let mut command = Command::new(ned_platform::test_tools::posix_sh());
        command.args(["-c", "exit 0"]);
        let child = ned_base::spawn_lock::spawn(&mut command).unwrap();
        let pid = child.id();
        roles.register_agent(pid, wire_id(1));
        let identified = || roles.identify(Some(pid), std::process::id(), |_| None).session;
        assert!(identified().is_some());
        WaitingChild {
            child: Some(child),
            pid,
            roles: Some(roles.clone()),
        }
        .wait()
        .unwrap();
        assert!(identified().is_none());
    }
}
