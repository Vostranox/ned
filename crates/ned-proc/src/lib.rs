// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Child process management. Supervision and kill escalation run on the services runtime.
//! The job's I/O thread or relay reader calls its [`OutputSink`].

pub mod env;
pub mod info;
pub mod jobs;
pub mod kill;
pub mod output;
pub mod pipes;
pub mod pty;
pub mod remote;
pub mod spec;

pub use env::{EnvPolicy, OptionBatch, Reach};
pub use info::JobInfo;
pub use jobs::{ExitInfo, ExitStatus, Finished, JobError, JobHandle, Jobs, TerminateGuard};
pub use kill::{GroupSignal, KillPolicy};
pub use ned_platform::proc::{depends_on_cwd, find_program};
pub use ned_platform::pty::PtySize;
pub use output::{OutputBatch, OutputSink, OutputStream};
pub use pipes::{Collector, Observer};
pub use spec::{Capture, ChildContext, JobIo, JobSpec, Owner, PtyProfile, Session};
