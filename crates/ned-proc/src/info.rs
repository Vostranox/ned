// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::time::SystemTime;

use ned_base::JobId;
use ned_platform::proc::Pid;

use crate::spec::{ChildContext, Owner};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobInfo {
    pub id: JobId,
    pub label: String,
    pub pid: Option<Pid>,
    pub owner: Owner,
    /// When the job entered the live list, before it had a PID.
    pub started: SystemTime,
    pub query_on_exit: bool,
    pub pty: bool,
    pub context: ChildContext,
}
