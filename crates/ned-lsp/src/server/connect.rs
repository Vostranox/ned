// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! A server's supervisor starts the process, initializes it and serves one connection at a
//! time. Unexpected exits after initialization get a limited number of retries with backoff.
//! Measure connection lifetime and detach before waiting for process cleanup.
//! Counting cleanup time could push a startup failure past the retry threshold.

use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use futures_util::FutureExt;
use lsp_types::{DidChangeConfigurationParams, InitializeResult, InitializedParams};
use ned_base::{CancelToken, ErrorKind, Kinded};
use ned_proc::{Capture, ChildContext, ExitStatus, JobHandle, JobIo, JobSpec, KillPolicy, Owner, Session};
use ned_rpc::framing::content_length::ContentLengthDecoder;
use ned_rpc::framing::decode_chunks;
use ned_rpc::{CloseReason, Dialect, Limits, Offload, Peer, PeerConfig, RawJson};
use serde::de::IgnoredAny;
use tokio::sync::watch;
use tokio::time::{Instant, timeout, timeout_at};

use super::outgoing::{Message, Outbound, Write};
use super::transport::{self, JobWriter};
use super::{Connection, Control, Server, ServerPhase};
use crate::encoding::PositionEncoding;
use crate::error::LspError;
use crate::handlers::{Handler, ServerEvent};
use crate::log::LogKind;
use crate::requests::initialize_message;
use crate::sync::SyncKind;
use crate::uri::Uri;

/// Give the server time to exit on EOF before sending TERM.
const EXIT_GRACE: Duration = Duration::from_secs(2);

/// Delay between TERM and KILL.
const KILL_GRACE: Duration = Duration::from_secs(1);

/// Automatic retries wait 250 ms, 500 ms and 1 s for consecutive short-lived connections.
const RETRIES: u32 = 3;
const FIRST_RETRY: Duration = Duration::from_millis(250);
const STABLE: Duration = Duration::from_secs(10 * 60);

fn retry_delay(retries: &mut u32, lived: Duration) -> Option<Duration> {
    if lived >= STABLE {
        *retries = 0;
    }
    if *retries == RETRIES {
        return None;
    }
    let delay = FIRST_RETRY * (1 << *retries);
    *retries += 1;
    Some(delay)
}

enum Ended {
    Stopped,
    Restart,
    /// No automatic retry.
    Failed(LspError),
    Exited {
        error: LspError,
        lived: Duration,
    },
}

pub(super) async fn supervise(server: Arc<Server>) {
    let mut control = server.control.subscribe();
    let mut restarts = server.status.borrow().restarts;
    let mut retries = 0;
    let mut restart_request = control.borrow().restart_request;
    loop {
        let wanted = *control.borrow_and_update();
        if restart_request != wanted.restart_request {
            retries = 0;
            restart_request = wanted.restart_request;
        }
        let ended = if wanted.stop {
            Ended::Stopped
        } else {
            let generation = server.begin(restarts, wanted.restart_request);
            let ended = contained(&server, generation, &mut control).await;
            server.end(generation);
            ended
        };
        let (phase, error) = match ended {
            Ended::Restart => {
                restarts += 1;
                continue;
            }
            Ended::Exited { error, lived } => {
                if let Some(delay) = retry_delay(&mut retries, lived) {
                    restarts += 1;
                    server.log_event(&format!("{error}; retry {retries}/{RETRIES} in {delay:?}"));
                    server.update_status(|status| {
                        status.phase = ServerPhase::Restarting;
                        status.error = Some(error);
                    });
                    tokio::select! {
                        () = tokio::time::sleep(delay) => {}
                        () = changed(&mut control) => {}
                    }
                    continue;
                }
                (ServerPhase::Failed, Some(error))
            }
            Ended::Stopped => (ServerPhase::Stopped, None),
            Ended::Failed(error) => (ServerPhase::Failed, Some(error)),
        };
        if server.go_down(&mut control, phase, error, retries == RETRIES) {
            return;
        }
        // A restart asked for while the connection ended: `restart` saw this task still running.
        restarts += 1;
    }
}

async fn contained(server: &Arc<Server>, generation: u64, control: &mut watch::Receiver<Control>) -> Ended {
    let connected = AssertUnwindSafe(connect(server, generation, control))
        .catch_unwind()
        .await;
    connected.unwrap_or_else(|_| {
        let reason = "the task of its connection panicked";
        server.log_event(reason);
        Ended::Failed(server.not_running(ErrorKind::Internal, reason))
    })
}

async fn connect(server: &Arc<Server>, generation: u64, control: &mut watch::Receiver<Control>) -> Ended {
    let Some(root_uri) = server.root_uri.as_ref() else {
        let reason = format!("its root {} is not an absolute path", server.root.display());
        return Ended::Failed(server.not_running(ErrorKind::InvalidArgument, reason));
    };
    let (sink, stdout) = transport::output(Arc::downgrade(server));
    let job = server.cx.jobs.spawn(job_spec(server), Box::new(sink));
    // However the connection ends, a panic included, its process goes with it.
    let _reaper = job.terminate_on_drop();
    let started = Instant::now();
    if let Err(ended) = process_started(server, &job, control).await {
        return ended;
    }
    let limits = Limits::LSP;
    let config = PeerConfig::new(format!("lsp:{}", server.spec.name), Dialect::LSP, limits)
        .with_offload(Offload::on(server.cx.cpu.clone()));
    let reader = decode_chunks(stdout, ContentLengthDecoder::new(limits.max_message));
    // A remote server uses its host's file paths in both directions.
    let peer = Peer::start(
        &server.cx.rt,
        config,
        crate::remote::from_server(reader, &server.root, Offload::on(server.cx.cpu.clone())),
        crate::remote::to_server(
            JobWriter::new(job.clone(), Arc::downgrade(server)),
            &server.root,
            Offload::on(server.cx.cpu.clone()),
        ),
        Handler::new(server, generation),
    );
    let conn = Connection {
        generation,
        peer,
        job,
        capabilities: Arc::default(),
        info: None,
        encoding: PositionEncoding::default(),
        sync: SyncKind::None,
        started,
    };
    match initialized(server, conn, root_uri, control).await {
        Ok(conn) => serve(server, &conn, control).await,
        Err(ended) => ended,
    }
}

async fn process_started(
    server: &Server,
    job: &JobHandle,
    control: &mut watch::Receiver<Control>,
) -> Result<(), Ended> {
    tokio::select! {
        pid = job.started() => match pid {
            Ok(pid) => {
                server.log_event(&format!(
                    "started {} (pid {pid}) in {}",
                    command_line(server),
                    server.root.display()
                ));
                Ok(())
            }
            Err(error) => {
                let reason = format!("cannot start {}: {error}", server.spec.program.to_string_lossy());
                Err(Ended::Failed(server.not_running(error.kind(), reason)))
            }
        },
        () = changed(control) => Err(asked(control)),
    }
}

async fn initialized(
    server: &Arc<Server>,
    conn: Connection,
    root: &Uri,
    control: &mut watch::Receiver<Control>,
) -> Result<Arc<Connection>, Ended> {
    server.update_status(|status| status.phase = ServerPhase::Initializing);
    let deadline = Instant::now() + server.cx.timeouts.connect;
    let answered = tokio::select! {
        answered = timeout_at(deadline, initialize(server, &conn.peer, root)) => answered,
        () = changed(control) => {
            let ended = asked(control);
            return Err(end_process(server, &conn, ended).await);
        }
        () = server.outgoing.overflowed() => return Err(overflow(server, &conn).await),
    };
    let result = match answered {
        Ok(Ok(result)) => result,
        Ok(Err(LspError::Closed { reason, .. })) => {
            let lived = conn.started.elapsed();
            let error = broken(server, &conn, reason, lived, ServerPhase::ShuttingDown).await?;
            return Err(Ended::Failed(error));
        }
        Ok(Err(error)) => {
            return Err(end_process(server, &conn, Ended::Failed(error)).await);
        }
        Err(_) => return Err(end_process(server, &conn, too_slow(server)).await),
    };
    let conn = Arc::new(negotiated(server, conn, result));
    finish_initializing(server, &conn, control, deadline).await?;
    Ok(conn)
}

fn too_slow(server: &Server) -> Ended {
    let limit = server.cx.timeouts.connect;
    let reason = format!("initialize took longer than {limit:.0?}");
    Ended::Failed(server.not_running(ErrorKind::Timeout, reason))
}

async fn serve(
    server: &Arc<Server>,
    conn: &Arc<Connection>,
    control: &mut watch::Receiver<Control>,
) -> Ended {
    server.run(Arc::clone(conn));
    let (reason, lived) = tokio::select! {
        reason = conn.peer.closed() => (reason, conn.started.elapsed()),
        () = server.outgoing.overflowed() => return overflow(server, conn).await,
        () = drain(server, conn) => {
            // The drain ends only when the connection does.
            let lived = conn.started.elapsed();
            (conn.peer.closed().await, lived)
        }
        () = changed(control) => {
            let ended = asked(control);
            return shut_down(server, conn, ended).await;
        }
    };
    exited(server, conn, reason, lived).await
}

/// The peer may be blocked on a full pipe. A shutdown request would wait on it too.
async fn overflow(server: &Arc<Server>, conn: &Connection) -> Ended {
    let error = server.queue_error();
    server.log_event(&error.to_string());
    end_process(server, conn, Ended::Failed(error)).await
}

/// An unexpected process exit can be transient even just after initialization. A peer
/// speaking the wrong protocol at startup is unlikely to improve on retry.
async fn exited(server: &Arc<Server>, conn: &Connection, reason: CloseReason, lived: Duration) -> Ended {
    let retry = lived > server.cx.timeouts.reconnect_after
        || matches!(reason, CloseReason::Eof | CloseReason::Io { .. });
    let next = if retry {
        ServerPhase::Restarting
    } else {
        ServerPhase::ShuttingDown
    };
    let error = match broken(server, conn, reason, lived, next).await {
        Ok(error) => error,
        Err(ended) => return ended,
    };
    if retry {
        Ended::Exited { error, lived }
    } else {
        Ended::Failed(error)
    }
}

fn phase_while(ended: &Ended) -> ServerPhase {
    match ended {
        Ended::Stopped | Ended::Failed(_) => ServerPhase::ShuttingDown,
        _ => ServerPhase::Restarting,
    }
}

fn job_spec(server: &Server) -> JobSpec {
    let spec = &server.spec;
    JobSpec {
        program: spec.program.clone(),
        args: spec.args.clone(),
        // In a WSL folder, `wsl.run_inside` decides whether the server runs in the distribution.
        cwd: ned_platform::remote::wsl::job_dir(ned_platform::remote::wsl::Feature::Lsp, &server.root)
            .into_owned(),
        context: ChildContext::Lsp,
        extra_env: spec.env.clone(),
        io: JobIo::Pipes {
            stdin: true,
            stdout: Capture::Stream,
            stderr: Capture::Stream,
        },
        input: None,
        label: format!("lsp {} ({})", spec.name, server.root.display()),
        session: Session::Group,
        owner: Owner::Feature("lsp"),
        kill: KillPolicy::server(KILL_GRACE),
        cancel: CancelToken::detached(),
        query_on_exit: false,
    }
}

fn command_line(server: &Server) -> String {
    let mut line = server.spec.program.to_string_lossy().into_owned();
    for arg in &server.spec.args {
        line.push(' ');
        line.push_str(&arg.to_string_lossy());
    }
    line
}

async fn initialize(server: &Server, peer: &Peer, root: &Uri) -> Result<InitializeResult, LspError> {
    let params = initialize_message(&server.spec, root, &server.folder_name())
        .map_err(|error| LspError::Encode(error.to_string()))?;
    let params = RawJson::encode(&params).map_err(|error| LspError::Encode(error.to_string()))?;
    server.log_message(LogKind::Sent, "initialize", Some(&params));
    peer.request::<RawJson, InitializeResult>("initialize", &params, &CancelToken::never())
        .await
        .map_err(|error| LspError::from_peer(&server.spec.name, error))
}

fn negotiated(server: &Server, conn: Connection, result: InitializeResult) -> Connection {
    let encoding = PositionEncoding::negotiated(result.capabilities.position_encoding.as_ref());
    let sync = SyncKind::of(&result.capabilities);
    let named = result.server_info.as_ref().map_or_else(String::new, |info| {
        format!(" {} {}", info.name, info.version.as_deref().unwrap_or(""))
    });
    server.log_event(&format!(
        "initialized{}: positions in {encoding:?}, {sync:?} sync",
        named.trim_end()
    ));
    Connection {
        capabilities: Arc::new(result.capabilities),
        info: result.server_info,
        encoding,
        sync,
        ..conn
    }
}

/// The connect deadline covers settings too, since the peer may stop reading.
async fn finish_initializing(
    server: &Arc<Server>,
    conn: &Connection,
    control: &mut watch::Receiver<Control>,
    deadline: Instant,
) -> Result<(), Ended> {
    tokio::select! {
        biased;
        () = changed(control) => {
            let ended = asked(control);
            Err(end_process(server, conn, ended).await)
        }
        () = server.outgoing.overflowed() => Err(overflow(server, conn).await),
        result = timeout_at(deadline, after_initialize(server, &conn.peer)) => match result {
            Ok(Ok(())) => Ok(()),
            Ok(Err(LspError::Closed { reason, .. })) => {
                Err(exited(server, conn, reason, conn.started.elapsed()).await)
            }
            Ok(Err(error)) => Err(end_process(server, conn, Ended::Failed(error)).await),
            Err(_) => Err(end_process(server, conn, too_slow(server)).await),
        },
    }
}

async fn after_initialize(server: &Server, peer: &Peer) -> Result<(), LspError> {
    let failed = |error| LspError::from_peer(&server.spec.name, error);
    peer.notify("initialized", &InitializedParams {})
        .await
        .map_err(failed)?;
    server.log_message(LogKind::Sent, "initialized", None);
    if let Some(settings) = &server.spec.settings {
        let params = DidChangeConfigurationParams {
            settings: settings.clone(),
        };
        peer.notify("workspace/didChangeConfiguration", &params)
            .await
            .map_err(failed)?;
        server.log_message(LogKind::Sent, "workspace/didChangeConfiguration", None);
    }
    Ok(())
}

/// Hands each frame to the peer in order. The requesting task owns the reply wait.
async fn drain(server: &Server, conn: &Connection) {
    let never = CancelToken::never();
    loop {
        let Outbound { method, message, .. } = server.outgoing.next(conn.generation).await;
        if let Message::Request {
            params,
            cancel,
            mut queued,
        } = message
        {
            if queued.is_closed() {
                continue;
            }
            server.log_message(LogKind::Sent, &method, params.as_ref());
            let sent = Instant::now();
            tokio::select! {
                biased;
                () = queued.closed() => {}
                result = conn.peer.enqueue_request(&method, params, &cancel) => {
                    let _ = queued.send(result.map(|pending| (sent, pending)));
                }
            }
            continue;
        }
        let Some(Write {
            bytes,
            summary,
            encode,
        }) = message.write_for(conn.sync, conn.encoding, conn.wants_save_text())
        else {
            continue;
        };
        let params = match conn.peer.offload().run(bytes, &never, encode).await {
            Ok(Ok(params)) => params,
            Ok(Err(error)) => {
                server.log_event(&format!("cannot write {method}: {error}"));
                continue;
            }
            Err(cancelled) => {
                server.log_event(&format!("cannot write {method}: {cancelled}"));
                continue;
            }
        };
        match &summary {
            Some(summary) => server
                .log
                .lock()
                .push(LogKind::Sent, &format!("{method} {summary}")),
            None => server.log_message(LogKind::Sent, &method, Some(&params)),
        }
        if conn.peer.notify_raw(&method, Some(params)).await.is_err() {
            return;
        }
    }
}

async fn shut_down(server: &Arc<Server>, conn: &Connection, ended: Ended) -> Ended {
    server.detach(conn.generation, phase_while(&ended));
    let limit = server.cx.timeouts.shutdown;
    let tok = CancelToken::detached();
    let answered = timeout(limit, conn.peer.request::<_, IgnoredAny>("shutdown", &(), &tok)).await;
    let outcome = match answered {
        Ok(Ok(_)) => "shutdown answered".to_owned(),
        Ok(Err(error)) => format!("shutdown failed: {error}"),
        Err(_) => format!("shutdown not answered within {limit:.0?}"),
    };
    server.log_event(&outcome);
    if let Ok(Ok(())) = timeout(limit, conn.peer.notify("exit", &())).await {
        server.log_message(LogKind::Sent, "exit", None);
    }
    finish(server, conn)
        .await
        .map_or_else(|failure| failure, |_| ended)
}

/// Before the `initialize` reply, LSP forbids sending `shutdown`. On overflow it could block.
async fn end_process(server: &Arc<Server>, conn: &Connection, ended: Ended) -> Ended {
    server.detach(conn.generation, phase_while(&ended));
    finish(server, conn)
        .await
        .map_or_else(|failure| failure, |_| ended)
}

async fn broken(
    server: &Arc<Server>,
    conn: &Connection,
    reason: CloseReason,
    lived: Duration,
    next: ServerPhase,
) -> Result<LspError, Ended> {
    server.detach(conn.generation, next);
    let exit = finish(server, conn).await?;
    let (what, kind) = match (exit, &reason) {
        (Some(status), CloseReason::Eof | CloseReason::Io { .. }) => (exit_text(status), ErrorKind::Io),
        _ => (format!("broke the connection ({reason})"), reason.kind()),
    };
    let reason = format!("{} {what} after {:.1} s", server.spec.name, lived.as_secs_f64());
    server.log_event(&reason);
    Ok(server.not_running(kind, reason))
}

/// Return a status only if the server exited on its own, so our kill signal can't mask the error.
async fn finish(server: &Server, conn: &Connection) -> Result<Option<ExitStatus>, Ended> {
    conn.peer.close();
    let job = conn.job.clone();
    wait_for_exit(server, async move { job.exited().await.status }, || {
        conn.job.terminate()
    })
    .await
}

/// Keeps the same exit notification through escalation. On timeout the supervisor
/// ends, but even a queued restart must not run beside the unconfirmed process.
async fn wait_for_exit(
    server: &Server,
    exit: impl Future<Output = ExitStatus> + Send + 'static,
    terminate: impl FnOnce(),
) -> Result<Option<ExitStatus>, Ended> {
    let mut exit = exit.boxed();
    if let Ok(status) = timeout(EXIT_GRACE, &mut exit).await {
        return Ok(Some(status));
    }
    server.log_event(&format!(
        "{} did not exit within {EXIT_GRACE:.0?}: terminating it",
        server.spec.name
    ));
    terminate();
    // Allow one grace period for TERM → KILL and another for the exit notification.
    if timeout(KILL_GRACE * 2, &mut exit).await.is_err() {
        server.state.lock().pending_exit = Some(exit);
        return Err(Ended::Failed(
            server.not_running(ErrorKind::Timeout, "process did not exit after kill"),
        ));
    }
    Ok(None)
}

fn exit_text(status: ExitStatus) -> String {
    match status {
        ExitStatus::Code(code) => format!("exited with code {code}"),
        ExitStatus::Signal(signal) => format!("was killed by signal {signal}"),
        ExitStatus::NotStarted => "never started".to_owned(),
    }
}

async fn changed(control: &mut watch::Receiver<Control>) {
    // The sender lives in the server, which this task keeps alive, so the wait ends only with a change.
    let _ = control.changed().await;
}

fn asked(control: &mut watch::Receiver<Control>) -> Ended {
    if control.borrow_and_update().stop {
        Ended::Stopped
    } else {
        Ended::Restart
    }
}

impl Server {
    fn begin(self: &Arc<Self>, restarts: u32, restart_request: u64) -> u64 {
        let generation = self.state.lock().generation;
        self.update_status(|status| {
            status.phase = ServerPhase::Starting;
            status.generation = generation;
            status.encoding = None;
            status.sync = None;
            status.restarts = restarts;
            status.restart_request = restart_request;
        });
        generation
    }

    fn run(self: &Arc<Self>, conn: Arc<Connection>) {
        let (encoding, sync) = (conn.encoding, conn.sync);
        self.state.lock().conn = Some(conn);
        self.update_status(|status| {
            status.phase = ServerPhase::Running;
            status.encoding = Some(encoding);
            status.sync = Some(sync);
            status.error = None;
        });
    }

    fn detach(self: &Arc<Self>, generation: u64, next: ServerPhase) {
        self.end(generation);
        self.update_status(|status| status.phase = next);
    }

    /// Retire each generation once. Work queued after this belongs to the next connection.
    pub(crate) fn end(&self, generation: u64) {
        let retired = {
            let _delivery = self.delivery.write();
            let mut state = self.state.lock();
            if state.generation != generation {
                return;
            }
            state.generation = generation + 1;
            if let Some(ended) = state.ended.take() {
                ended.cancel();
            }
            (
                state.conn.take(),
                std::mem::take(&mut state.open),
                self.outgoing.clear(),
            )
        };
        drop(retired);
        let registrations = std::mem::take(&mut *self.registrations.lock());
        drop(registrations);
        self.progress.clear();
    }

    /// Share the lock with `restart` so the down phase always means the supervisor has stopped.
    /// A pending restart keeps it alive unless the old process's exit is unconfirmed.
    fn go_down(
        self: &Arc<Self>,
        control: &mut watch::Receiver<Control>,
        phase: ServerPhase,
        error: Option<LspError>,
        exhausted: bool,
    ) -> bool {
        let mut state = self.state.lock();
        if state.pending_exit.is_none() && control.has_changed().unwrap_or(false) && !control.borrow().stop {
            return false;
        }
        let retired = (std::mem::take(&mut state.open), self.outgoing.clear());
        state.supervised = false;
        // A later buffer visit must not start another crash loop.
        state.down_at = (!exhausted).then(Instant::now);
        let status = self.publish(|status| {
            status.phase = phase;
            status.encoding = None;
            status.sync = None;
            status.error = error;
        });
        drop(state);
        drop(retired);
        self.log_event(&format!("{phase:?}"));
        self.tell(ServerEvent::Status(status));
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::{Context, ServerHandle, Timeouts};
    use crate::{NoDelegate, ServerSpec};

    #[test]
    fn a_stable_connection_renews_the_crash_budget() {
        let mut retries = RETRIES;
        assert_eq!(retry_delay(&mut retries, Duration::from_secs(599)), None);
        assert_eq!(
            retry_delay(&mut retries, Duration::from_secs(600)),
            Some(FIRST_RETRY)
        );
        assert_eq!(retry_delay(&mut retries, Duration::ZERO), Some(FIRST_RETRY * 2));
    }

    fn test_handle() -> ServerHandle {
        let cx = Context {
            rt: tokio::runtime::Handle::current(),
            jobs: ned_proc::Jobs::null(),
            cpu: ned_base::CpuPool::new(ned_base::PoolConfig::small()),
            delegate: Arc::new(NoDelegate),
            timeouts: Timeouts::default(),
            request_ms: 3000.into(),
        };
        ServerHandle::new(
            1,
            Arc::new(ServerSpec::new("hung")),
            Default::default(),
            Arc::new(cx),
        )
    }

    fn connection(server: &Arc<Server>) -> (Arc<Connection>, tokio::io::DuplexStream) {
        use ned_rpc::framing::content_length;
        let (stream, other) = tokio::io::duplex(4096);
        let (reader, writer) = tokio::io::split(stream);
        let limits = Limits {
            queue_messages: 1,
            ..Limits::LSP
        };
        let peer = Peer::start(
            &server.cx.rt,
            PeerConfig::new("test", Dialect::LSP, limits),
            content_length::reader(reader, &limits),
            content_length::writer(writer),
            Handler::new(server, 1),
        );
        let (sink, _) = transport::output(Arc::downgrade(server));
        let job = server.cx.jobs.spawn(job_spec(server), Box::new(sink));
        let conn = Connection {
            generation: 1,
            peer,
            job,
            capabilities: Arc::default(),
            info: None,
            encoding: PositionEncoding::default(),
            sync: SyncKind::None,
            started: Instant::now(),
        };
        (Arc::new(conn), other)
    }

    #[tokio::test]
    async fn a_blocked_initialized_notification_can_be_interrupted() {
        for signal in ["stop", "restart", "overflow"] {
            let handle = test_handle();
            let server = &handle.0;
            let (conn, _reader) = connection(server);
            let mut control = server.control.subscribe();
            conn.peer.try_notify("full", &()).unwrap();
            let deadline = Instant::now() + Duration::from_secs(3600);
            let mut sending = Box::pin(finish_initializing(server, &conn, &mut control, deadline));
            assert!(futures_util::poll!(&mut sending).is_pending());
            match signal {
                "stop" => server.control.send_modify(|c| c.stop = true),
                "restart" => server.control.send_modify(|c| c.restart_request += 1),
                _ => {
                    for bytes in [Limits::LSP.max_message, 1] {
                        let message = Message::params(bytes, None, Box::new(|| RawJson::encode(&())));
                        let queued = server.queue(&server.state.lock(), "$/test", message);
                        assert_eq!(queued.accepted, bytes != 1);
                        queued.retire();
                    }
                }
            }
            let result = timeout(Duration::from_secs(1), sending).await.unwrap();
            assert!(
                matches!(
                    (signal, result),
                    ("stop", Err(Ended::Stopped))
                        | ("restart", Err(Ended::Restart))
                        | ("overflow", Err(Ended::Failed(_)))
                ),
                "{signal}"
            );
        }
    }

    #[tokio::test]
    async fn a_blocked_initialized_notification_fails_at_the_connect_deadline() {
        let handle = test_handle();
        let server = &handle.0;
        let (conn, _reader) = connection(server);
        let mut control = server.control.subscribe();
        // Messages larger than the pipe block the writer, then the queue fills behind it.
        let large = "x".repeat(8192);
        while conn.peer.try_notify("full", &large).is_ok() {
            tokio::task::yield_now().await;
        }
        let result = finish_initializing(server, &conn, &mut control, Instant::now()).await;
        let Err(Ended::Failed(error)) = result else {
            panic!("a blocked initialization outlives its deadline");
        };
        assert_eq!(error.kind(), ErrorKind::Timeout, "{error}");
    }

    #[tokio::test]
    async fn readiness_requires_the_running_status_of_this_connection() {
        let handle = test_handle();
        let server = &handle.0;
        let (conn, _reader) = connection(server);
        server.state.lock().conn = Some(Arc::clone(&conn));
        let tok = CancelToken::never();
        let mut ready = Box::pin(handle.ready(&tok));
        assert!(futures_util::poll!(&mut ready).is_pending());
        server.run(conn);
        let running = ready.await.unwrap();
        server.detach(1, ServerPhase::ShuttingDown);
        assert_eq!(running.phase, ServerPhase::Running);
        assert_eq!(running.generation, 1);
        let mut stopped = Box::pin(handle.stopped());
        assert!(futures_util::poll!(&mut stopped).is_pending());
        server.update_status(|s| s.phase = ServerPhase::Stopped);
        let down = stopped.await;
        server.begin(1, 1);
        assert_eq!(down.phase, ServerPhase::Stopped);
        assert_eq!(down.generation, 1);
    }

    #[tokio::test]
    async fn ending_a_connection_cancels_the_work_its_requests_started() {
        let handle = test_handle();
        let first = handle.connection_ended();
        handle.0.end(2);
        assert!(!first.is_cancelled(), "another generation's end leaves it");
        handle.0.end(1);
        assert!(first.is_cancelled());
        assert!(
            !handle.connection_ended().is_cancelled(),
            "the next connection has its own"
        );
    }

    #[tokio::test]
    async fn down_server_releases_the_state_lock_before_dropping_params() {
        #[derive(serde::Deserialize, serde::Serialize)]
        struct Probe {
            #[serde(skip)]
            state: Option<(ServerHandle, std::sync::mpsc::Sender<bool>)>,
        }
        impl Drop for Probe {
            fn drop(&mut self) {
                if let Some((server, report)) = self.state.take() {
                    let _ = report.send(server.0.state.try_lock().is_some());
                }
            }
        }
        impl lsp_types::notification::Notification for Probe {
            type Params = Probe;
            const METHOD: &'static str = "$/probe";
        }

        let handle = test_handle();
        handle.0.update_status(|s| s.phase = ServerPhase::Stopped);
        let (tx, rx) = std::sync::mpsc::channel();
        handle.notify::<Probe>(Probe {
            state: Some((handle.clone(), tx)),
        });
        assert!(rx.recv_timeout(Duration::from_secs(2)).unwrap());
    }

    #[tokio::test]
    async fn a_missing_exit_after_escalation_fails_without_a_replacement() {
        let handle = test_handle();
        let server = &handle.0;
        server.state.lock().supervised = true;
        let mut control = server.control.subscribe();
        let mut escalated = false;
        let started = Instant::now();
        let result = timeout(
            EXIT_GRACE + KILL_GRACE * 3,
            wait_for_exit(server, std::future::pending(), || {
                assert!(started.elapsed() >= EXIT_GRACE);
                escalated = true;
                handle.restart();
            }),
        )
        .await
        .expect("post-kill wait is bounded");
        assert!(escalated);
        let Err(Ended::Failed(error)) = result else {
            panic!("must fail instead of retrying")
        };
        assert_eq!(error.kind(), ErrorKind::Timeout);
        assert!(server.go_down(&mut control, ServerPhase::Failed, Some(error), false));
        handle.restart();
        assert_eq!(handle.phase(), ServerPhase::Failed);
        assert!(!server.state.lock().supervised);
        assert_eq!(handle.status().generation, 1);
    }
}
