// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

pub mod batch;
pub mod cr;
pub mod sgr;
pub mod shown;
pub mod utf8;

use tokio_util::bytes::Bytes;

use crate::jobs::{ExitInfo, JobError};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum OutputStream {
    Stdout,
    Stderr,
    Pty,
}

/// Local chunks are at most 16 KiB. Relay chunks can be larger.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputBatch {
    pub stream: OutputStream,
    pub bytes: Bytes,
}

/// `batch` can block the I/O thread or relay reader. Backpressure doesn't count against the
/// post-exit drain timeout. A panic in `batch` on the local I/O thread kills the job's group.
/// The null service reports failure and exit on the caller's thread.
pub trait OutputSink: Send + 'static {
    /// More output, in order within each stream.
    fn batch(&mut self, batch: OutputBatch);

    /// The I/O thread saw this stream end. Other streams and the process can stay open.
    /// A relay or a drain cut short can go straight to [`OutputSink::exited`].
    fn ended(&mut self, _stream: OutputStream) {}

    /// Called before `exited` so the diagnostic can appear above the exit footer.
    fn start_failed(&mut self, _error: &JobError) {}

    /// A relay may still send a final diagnostic. Start cleanup before that output can block.
    fn ending(&mut self, _info: &ExitInfo) {}

    /// The job ended (or never started); no batch follows.
    fn exited(&mut self, info: &ExitInfo);
}

/// A launch diagnostic safe to display in either a text buffer or a terminal.
pub fn launch_reason(error: &JobError) -> String {
    error.to_string().chars().filter(|c| !c.is_control()).collect()
}
