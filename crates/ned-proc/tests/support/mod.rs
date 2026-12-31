// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(dead_code, reason = "each test binary uses a part of the support")]

use std::ffi::OsString;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ned_base::CancelToken;
use ned_platform::proc::{Group, Pid};
use ned_proc::{
    Capture, ChildContext, EnvPolicy, ExitInfo, JobIo, JobSpec, Jobs, KillPolicy, OutputBatch, OutputSink,
    Owner, PtyProfile, PtySize, Session,
};
use parking_lot::Mutex;
use tokio::runtime::Runtime;

/// The processes of the group `leader` leads, zombies included.
pub fn members_of(leader: Pid) -> Vec<Pid> {
    Group::led_by(leader)
        .map(|group| group.members())
        .unwrap_or_default()
}

pub fn runtime() -> Runtime {
    let _ = ned_platform::raise_fd_limit(ned_platform::FD_LIMIT);
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("ned-test-io")
        .enable_all()
        .build()
        .expect("a runtime")
}

pub fn jobs(rt: &Runtime) -> Jobs {
    Jobs::start(rt.handle().clone(), Arc::new(EnvPolicy::from_process())).expect("the spawner starts")
}

/// On Windows, use Git's sh with its tools first on `PATH`.
pub fn shell(script: &str) -> JobSpec {
    JobSpec {
        program: ned_platform::test_tools::posix_sh(),
        args: vec![OsString::from("-c"), OsString::from(script)],
        cwd: std::env::temp_dir(),
        context: ChildContext::Job,
        extra_env: ned_platform::test_tools::posix_env()
            .into_iter()
            .map(|(name, value)| (name, Some(value)))
            .collect(),
        io: JobIo::Pipes {
            stdin: true,
            stdout: Capture::Stream,
            stderr: Capture::MergeIntoStdout,
        },
        input: None,
        label: script.to_owned(),
        session: Session::Group,
        owner: Owner::Editor,
        kill: KillPolicy::terminal(),
        cancel: CancelToken::detached(),
        query_on_exit: false,
    }
}

pub fn pty_shell(script: &str) -> JobSpec {
    JobSpec {
        io: JobIo::Pty {
            size: PtySize::of_cells(80, 24, 8, 16),
            profile: PtyProfile::Dumb,
        },
        context: ChildContext::Compile,
        ..shell(script)
    }
}

pub fn missing_program() -> OsString {
    OsString::from("ned-test-no-such-program")
}

#[derive(Default)]
pub struct Recorded {
    pub output: Vec<u8>,
    pub exits: Vec<ExitInfo>,
}

#[derive(Clone, Default)]
pub struct Record(Arc<Mutex<Recorded>>);

impl Record {
    pub fn sink(&self) -> Box<dyn OutputSink> {
        Box::new(self.clone())
    }

    /// Strips the Windows pseudoconsole's drawing commands.
    pub fn output(&self) -> String {
        let output = String::from_utf8_lossy(&self.0.lock().output).into_owned();
        ned_platform::test_tools::pty_text(&output).into_owned()
    }

    pub fn exits(&self) -> Vec<ExitInfo> {
        self.0.lock().exits.clone()
    }

    pub fn wait_for(&self, needle: &str, limit: Duration) -> bool {
        wait_until(limit, || self.output().contains(needle))
    }
}

impl OutputSink for Record {
    fn batch(&mut self, batch: OutputBatch) {
        self.0.lock().output.extend_from_slice(&batch.bytes);
    }

    fn exited(&mut self, info: &ExitInfo) {
        self.0.lock().exits.push(*info);
    }
}

pub fn wait_until(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
    let started = Instant::now();
    loop {
        if done() {
            return true;
        }
        if started.elapsed() > limit {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}
