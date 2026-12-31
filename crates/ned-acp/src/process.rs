// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Use the job environment so an ACP agent can reach ned over `NED_SOCKET` without also
//! reporting itself through terminal hooks.

use std::ffi::OsString;
use std::future::pending;
use std::path::PathBuf;
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use ned_base::{BatchSink, CancelToken};
use ned_platform::RUNNING_ON_WINDOWS;
use ned_platform::proc::Group;
use ned_proc::kill::SessionGuard;
use ned_proc::output::launch_reason;
use ned_proc::{
    Capture, ChildContext, ExitInfo, ExitStatus, JobHandle, JobIo, JobSpec, Jobs, KillPolicy, Owner, Session,
};
use tokio::runtime::Handle;
use tokio::sync::{oneshot, watch};

use crate::client::AcpClient;
use crate::conn::{self, AcpHandle, ConnConfig, Deltas, Exit, Transport};
use crate::limits::ACP_LIMITS;
use crate::log::TrafficLog;
use crate::transport::{self, AdapterExit, JobWriter, StderrTail};

/// Give the adapter time to exit on its own after disconnect and again after TERM.
pub const KILL_GRACE: Duration = Duration::from_secs(2);

#[derive(Clone, Debug)]
pub struct AdapterSpec {
    /// The program, looked up in the job's `PATH`.
    pub program: OsString,
    pub args: Vec<OsString>,
    /// Variables set (`Some`) or removed (`None`) after the context's exports.
    pub env: Vec<(OsString, Option<OsString>)>,
    pub cwd: PathBuf,
    pub label: String,
    /// The adapter must exit with its owner, even if the connection is stuck.
    pub owner: Owner,
}

#[derive(Debug)]
pub struct Adapter {
    handle: AcpHandle,
    job: JobHandle,
}

impl Adapter {
    pub fn handle(&self) -> &AcpHandle {
        &self.handle
    }

    /// The connection reports the adapter's exit first. [`JobHandle::exited`] also waits for its workers.
    pub fn job(&self) -> &JobHandle {
        &self.job
    }
}

/// `rt` must be the services runtime.
pub fn spawn(
    jobs: &Jobs,
    rt: &Handle,
    spec: &AdapterSpec,
    config: ConnConfig,
    client: Arc<dyn AcpClient>,
    sink: BatchSink<Deltas>,
) -> Adapter {
    let log = Arc::new(TrafficLog::new());
    let tail = Arc::new(StderrTail::default());
    let (output, stdout, exited) = transport::output(Arc::clone(&log), Arc::clone(&tail));
    log.event("starting the adapter");
    let job = jobs.spawn(job_spec(spec), Box::new(output));
    let (report, exit) = oneshot::channel();
    let transport = Transport {
        reader: transport::frames(stdout, &ACP_LIMITS),
        writer: JobWriter::new(job.clone(), Arc::clone(&log)),
        log: Arc::clone(&log),
        exit: Some(Box::pin(async move {
            match exit.await {
                Ok(exit) => exit,
                Err(_) => pending().await,
            }
        })),
    };
    let handle = conn::start(rt, config, transport, client, sink);
    rt.spawn(follow(job.clone(), handle.end_watch(), exited, report, tail, log));
    Adapter { handle, job }
}

fn job_spec(spec: &AdapterSpec) -> JobSpec {
    JobSpec {
        program: spec.program.clone(),
        args: spec.args.clone(),
        cwd: spec.cwd.clone(),
        context: ChildContext::Job,
        extra_env: spec.env.clone(),
        io: JobIo::Pipes {
            stdin: true,
            stdout: Capture::Stream,
            stderr: Capture::Stream,
        },
        input: None,
        label: spec.label.clone(),
        session: if RUNNING_ON_WINDOWS {
            Session::Group
        } else {
            Session::New
        },
        owner: spec.owner,
        kill: KillPolicy::server(KILL_GRACE),
        cancel: CancelToken::detached(),
        query_on_exit: true,
    }
}

fn describe(info: &ExitInfo) -> String {
    match info.status {
        ExitStatus::Code(code) => format!("exited with code {code}"),
        ExitStatus::Signal(signal) => format!("was ended by signal {signal}"),
        ExitStatus::NotStarted => "did not start".to_owned(),
    }
}

async fn follow(
    job: JobHandle,
    mut ended: watch::Receiver<bool>,
    exited: oneshot::Receiver<AdapterExit>,
    report: oneshot::Sender<Exit>,
    tail: Arc<StderrTail>,
    log: Arc<TrafficLog>,
) {
    let report = |status: String, stderr: Vec<String>| {
        // An error means the connection ended first.
        let _ = report.send(Exit { status, stderr });
    };
    let leader = match job.started().await {
        Ok(pid) => pid,
        Err(error) => {
            log.event("the process could not start");
            return report(format!("could not start: {}", launch_reason(&error)), Vec::new());
        }
    };
    log.event(&format!("running as process {leader}"));
    // Windows uses a Job Object. Remote process groups belong to the other host.
    let session = if RUNNING_ON_WINDOWS || job.remote_program().is_some() {
        None
    } else {
        Group::led_by(leader).ok().map(SessionGuard::new)
    };
    let let_go = async {
        // Dropping the sender also means the connection ended.
        let _ = ended.wait_for(|ended| *ended).await;
        tokio::time::sleep(KILL_GRACE).await;
    };
    let mut exited = pin!(exited);
    let exit = tokio::select! {
        exit = &mut exited => exit,
        () = let_go => {
            job.terminate();
            exited.await
        }
    };
    let Ok(AdapterExit { info, listed }) = exit else {
        return;
    };
    let status = describe(&info);
    log.event(&format!("the process {status}"));
    report(status, tail.lines());
    if let Some(session) = session {
        session.end(&KillPolicy::server(KILL_GRACE)).await;
    }
    drop(listed);
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn exits_read_as_words() {
        let exit = |status| ExitInfo {
            status,
            duration: Duration::ZERO,
            core_dumped: false,
        };
        assert_eq!(describe(&exit(ExitStatus::Code(3))), "exited with code 3");
        assert_eq!(describe(&exit(ExitStatus::Signal(9))), "was ended by signal 9");
        assert_eq!(describe(&ExitInfo::NOT_STARTED), "did not start");
    }

    #[test]
    fn the_job_is_a_pipe_job_outside_the_terminal_context() {
        let spec = AdapterSpec {
            program: "codex-acp".into(),
            args: vec!["--flag".into()],
            env: vec![("KEY".into(), Some("value".into()))],
            cwd: "/work".into(),
            label: "acp codex".into(),
            owner: Owner::Feature("acp"),
        };
        let job = job_spec(&spec);
        assert_eq!(job.context, ChildContext::Job, "no exports of terminal agents");
        assert_eq!(
            job.io,
            JobIo::Pipes {
                stdin: true,
                stdout: Capture::Stream,
                stderr: Capture::Stream
            }
        );
        assert_eq!(job.kill, KillPolicy::server(KILL_GRACE));
        assert!(job.query_on_exit);
    }

    #[tokio::test]
    async fn a_job_that_never_starts_says_why() {
        let (output, _stdout, exited) = transport::output(Arc::default(), Arc::default());
        let job = Jobs::null().spawn(
            job_spec(&AdapterSpec {
                program: "nothing".into(),
                args: Vec::new(),
                env: Vec::new(),
                cwd: "/".into(),
                label: "x".into(),
                owner: Owner::Editor,
            }),
            Box::new(output),
        );
        let (report, exit) = oneshot::channel();
        let (_connected, ended) = watch::channel(false);
        follow(job, ended, exited, report, Arc::default(), Arc::default()).await;
        assert_eq!(
            exit.await.unwrap().status,
            "could not start: running processes is not available"
        );
    }
}
