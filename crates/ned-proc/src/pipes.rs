// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Merged stderr shares the stdout pipe to preserve order. Remote jobs must read the preamble
//! before discarding output.

use std::sync::Arc;

use ned_platform::env::shell::ShellKind;
use ned_platform::proc::{PipeSetup, SpawnCommand, SpawnIo, Stderr};
use parking_lot::Mutex;
use tokio_util::bytes::Bytes;

use crate::env::EnvPolicy;
use crate::jobs::{ExitInfo, Finished};
use crate::output::{OutputBatch, OutputSink, OutputStream};
use crate::pty::RUN_LIMIT;
use crate::spec::{Capture, ChildContext, JobIo, JobSpec};

pub(crate) fn command(
    env: &EnvPolicy,
    spec: &JobSpec,
    stdin: bool,
    stdout: Capture,
    stderr: Capture,
) -> (SpawnCommand, SpawnIo) {
    let command = SpawnCommand {
        program: spec.program.clone(),
        args: spec.args.clone(),
        cwd: spec.cwd.clone(),
        env: env.build(spec.context, &spec.extra_env),
        session: if spec.context == ChildContext::Git {
            spec.session.for_git()
        } else {
            spec.session
        },
        raw_args: ShellKind::of(&spec.program).raw_args(),
    };
    let mut setup = setup(stdin, stdout, stderr);
    // A compilation runs programs that write in their console's code page (Windows).
    setup.utf8_console = spec.context == ChildContext::Compile;
    setup.independent_children = spec.context == ChildContext::Lsp;
    (command, SpawnIo::Pipes(setup))
}

fn setup(stdin: bool, stdout: Capture, stderr: Capture) -> PipeSetup {
    let stdout = !matches!(stdout, Capture::Discard | Capture::MergeIntoStdout);
    PipeSetup {
        stdin,
        stdout,
        stderr: match stderr {
            Capture::Discard => Stderr::Null,
            Capture::MergeIntoStdout => Stderr::IntoStdout,
            Capture::Collect { .. } | Capture::Stream => Stderr::Pipe,
        },
        ..PipeSetup::default()
    }
}

#[derive(Clone, Debug)]
pub struct Collector(Arc<Mutex<Collected>>);

/// Sees each batch on the delivery thread before the collector applies its limit.
pub type Observer = Box<dyn FnMut(OutputStream, &[u8]) + Send>;

#[derive(Debug)]
struct Collected {
    stdout: Kept,
    stderr: Kept,
    truncated: bool,
    stdout_ended: bool,
}

#[derive(Debug)]
struct Kept {
    bytes: Vec<u8>,
    limit: Option<usize>,
}

impl Kept {
    fn of(capture: Capture) -> Kept {
        Kept {
            bytes: Vec::new(),
            limit: match capture {
                Capture::Collect { limit } => Some(limit),
                Capture::Discard | Capture::Stream | Capture::MergeIntoStdout => None,
            },
        }
    }

    /// Keeps what fits of `bytes`; `true` when something was cut.
    fn keep(&mut self, bytes: &[u8]) -> bool {
        let Some(limit) = self.limit else {
            return false;
        };
        let room = limit.saturating_sub(self.bytes.len());
        self.bytes.extend_from_slice(&bytes[..room.min(bytes.len())]);
        bytes.len() > room
    }
}

impl Collector {
    /// Collects streams set to [`Capture::Collect`]. A PTY counts as stdout, capped at [`RUN_LIMIT`].
    pub fn new(io: &JobIo) -> Collector {
        let (stdout, stderr) = match *io {
            JobIo::Pipes { stdout, stderr, .. } => (Kept::of(stdout), Kept::of(stderr)),
            JobIo::Pty { .. } => (
                Kept::of(Capture::Collect { limit: RUN_LIMIT }),
                Kept::of(Capture::Discard),
            ),
        };
        Collector::of(stdout, stderr)
    }

    /// The byte limit applies separately to stdout (or the terminal) and stderr.
    pub fn limited(limit: usize) -> Collector {
        let capture = Capture::Collect { limit };
        Collector::of(Kept::of(capture), Kept::of(capture))
    }

    fn of(stdout: Kept, stderr: Kept) -> Collector {
        Collector(Arc::new(Mutex::new(Collected {
            stdout,
            stderr,
            truncated: false,
            stdout_ended: false,
        })))
    }

    pub fn sink(&self) -> Box<dyn OutputSink> {
        Box::new(self.clone())
    }

    pub fn observed(&self, observer: Observer) -> Box<dyn OutputSink> {
        Box::new(Observed {
            collector: self.clone(),
            observer,
        })
    }

    /// Whether the pipe reader saw stdout end. A relay or a drain cut short
    /// after exit can finish the job without this notification.
    pub fn stdout_ended(&self) -> bool {
        self.0.lock().stdout_ended
    }

    /// Takes the collected bytes, emptying the shared storage.
    pub fn finish(&self, exit: ExitInfo) -> Finished {
        let mut collected = self.0.lock();
        Finished {
            exit,
            stdout: Bytes::from(std::mem::take(&mut collected.stdout.bytes)),
            stderr: Bytes::from(std::mem::take(&mut collected.stderr.bytes)),
            truncated: collected.truncated,
        }
    }
}

impl OutputSink for Collector {
    fn batch(&mut self, batch: OutputBatch) {
        let mut collected = self.0.lock();
        let kept = match batch.stream {
            OutputStream::Stdout | OutputStream::Pty => &mut collected.stdout,
            OutputStream::Stderr => &mut collected.stderr,
        };
        if kept.keep(&batch.bytes) {
            collected.truncated = true;
        }
    }

    fn ended(&mut self, stream: OutputStream) {
        if stream == OutputStream::Stdout {
            self.0.lock().stdout_ended = true;
        }
    }

    fn exited(&mut self, _info: &ExitInfo) {}
}

struct Observed {
    collector: Collector,
    observer: Observer,
}

impl OutputSink for Observed {
    fn batch(&mut self, batch: OutputBatch) {
        (self.observer)(batch.stream, &batch.bytes);
        self.collector.batch(batch);
    }

    fn ended(&mut self, stream: OutputStream) {
        self.collector.ended(stream);
    }

    fn exited(&mut self, info: &ExitInfo) {
        self.collector.exited(info);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_process_exiting_does_not_mean_stdout_ended() {
        let cut = Collector::limited(4);
        let mut sink = cut.sink();
        sink.ended(OutputStream::Stderr);
        sink.exited(&ExitInfo::NOT_STARTED);
        assert!(!cut.stdout_ended());

        let complete = Collector::limited(4);
        let mut sink = complete.observed(Box::new(|_, _| {}));
        sink.ended(OutputStream::Stdout);
        assert!(complete.stdout_ended());
    }

    #[test]
    fn an_observed_collector_shows_every_batch_and_keeps_its_limit() {
        let plain = Collector::new(&JobIo::Pipes {
            stdin: false,
            stdout: Capture::Collect { limit: 4 },
            stderr: Capture::Stream,
        });
        let mut plain_sink = plain.sink();
        let collector = Collector::limited(4);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        let mut sink = collector.observed(Box::new(move |stream, bytes: &[u8]| {
            log.lock().push((stream, bytes.to_vec()));
        }));
        for (stream, bytes) in [
            (OutputStream::Stdout, &b"abc"[..]),
            (OutputStream::Stderr, &b"warn"[..]),
            (OutputStream::Stdout, &b"def"[..]),
        ] {
            let batch = OutputBatch {
                stream,
                bytes: Bytes::copy_from_slice(bytes),
            };
            plain_sink.batch(batch.clone());
            sink.batch(batch);
        }
        for (case, collector, stderr) in [
            ("stream stderr", plain, &b""[..]),
            ("collect stderr", collector, &b"warn"[..]),
        ] {
            let finished = collector.finish(ExitInfo::NOT_STARTED);
            assert_eq!(&finished.stdout[..], b"abcd", "{case}");
            assert_eq!(&finished.stderr[..], stderr, "{case}");
            assert!(finished.truncated, "{case}");
        }
        let seen = seen.lock();
        assert_eq!(seen.len(), 3);
        assert_eq!(
            seen[2],
            (OutputStream::Stdout, b"def".to_vec()),
            "the observer sees what is cut"
        );
    }
}
