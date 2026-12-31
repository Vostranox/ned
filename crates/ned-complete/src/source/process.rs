// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Process sources parse output off the core and stop when the session replaces the query.

use std::borrow::Cow;
use std::ffi::OsString;
use std::path::PathBuf;
use std::rc::Rc;

use ned_base::CancelToken;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::CoreSender;
use ned_core::{CmdError, Cx};
use ned_proc::{
    Capture, ChildContext, ExitInfo, ExitStatus, JobIo, JobSpec, KillPolicy, OutputBatch, OutputSink,
    OutputStream, Owner, Session,
};

use super::{Candidate, CandidateBatch, CandidateSink, Category, Source, SourceRequest};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessCommand {
    pub program: OsString,
    pub args: Vec<OsString>,
    pub cwd: PathBuf,
}

impl ProcessCommand {
    /// Label the job with the search as entered, before adding output formatting flags.
    pub(crate) fn job(self, capture: Capture, cancel: &CancelToken) -> JobSpec {
        let label = std::iter::once(&self.program)
            .chain(&self.args)
            .map(|arg| arg.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ");
        JobSpec {
            program: self.program,
            args: self.args,
            cwd: self.cwd,
            context: ChildContext::Job,
            extra_env: Vec::new(),
            io: JobIo::Pipes {
                stdin: false,
                stdout: capture,
                stderr: capture,
            },
            input: None,
            label,
            session: Session::Group,
            owner: Owner::Feature("complete"),
            kill: KillPolicy::terminal(),
            cancel: cancel.clone(),
            query_on_exit: false,
        }
    }
}

pub type CommandFn = Rc<dyn Fn(&SourceRequest) -> Option<ProcessCommand>>;

/// The parser receives a line without its terminator. `None` skips it.
pub type ParseFn = fn(&str, &SourceRequest) -> Option<Candidate>;

pub struct ProcessSource {
    name: String,
    category: Category,
    command: CommandFn,
    parse: ParseFn,
    is_async: bool,
}

impl ProcessSource {
    pub fn new(
        name: impl Into<String>,
        category: Category,
        command: CommandFn,
        parse: ParseFn,
        is_async: bool,
    ) -> ProcessSource {
        ProcessSource {
            name: name.into(),
            category,
            command,
            parse,
            is_async,
        }
    }
}

impl Source for ProcessSource {
    fn name(&self) -> &str {
        &self.name
    }

    fn category(&self) -> Category {
        self.category.clone()
    }

    fn is_async(&self) -> bool {
        self.is_async
    }

    fn start(&self, cx: &mut Cx<'_>, req: SourceRequest, sink: CandidateSink) -> Result<(), CmdError> {
        let Some(command) = (self.command)(&req) else {
            sink.close();
            return Ok(());
        };
        spawn_lines(
            cx,
            self.name.clone(),
            command.job(Capture::Stream, &req.cancel),
            b'\n',
            req,
            sink,
            Box::new(Parsed(self.parse)),
        );
        Ok(())
    }
}

#[expect(
    clippy::large_enum_variant,
    reason = "made once a line and moved into the read's batch at once: a box would allocate per row"
)]
pub(crate) enum Line {
    Row(Candidate),
    /// Keep for diagnostics. Everything's `es` reports errors on stdout.
    Other,
    Skip,
}

pub(crate) trait LineParser: Send {
    fn line(&mut self, text: &str, req: &SourceRequest) -> Line;

    /// Reports the end of a run that was not cancelled, after its last candidates.
    fn ended(&mut self, end: &RunEnd<'_>, core: &CoreSender, _req: &SourceRequest) {
        if let Some(message) = failure(end) {
            core.apply("complete.process", move |cx| cx.editor().message(message));
        }
    }
}

pub(crate) struct RunEnd<'a> {
    pub(crate) name: &'a str,
    pub(crate) status: &'a ExitStatus,
    /// The start of its stderr.
    pub(crate) errors: &'a [u8],
    /// The start of its stdout lines that were [`Line::Other`].
    pub(crate) other: &'a [u8],
}

struct Parsed(ParseFn);

impl LineParser for Parsed {
    fn line(&mut self, text: &str, req: &SourceRequest) -> Line {
        (self.0)(text, req).map_or(Line::Skip, Line::Row)
    }
}

pub(crate) fn spawn_lines(
    cx: &mut Cx<'_>,
    name: String,
    spec: JobSpec,
    separator: u8,
    req: SourceRequest,
    sink: CandidateSink,
    parser: Box<dyn LineParser>,
) {
    let lines = Lines {
        name,
        separator,
        parser,
        req,
        sink,
        core: cx.services().core.clone(),
        line: Vec::new(),
        errors: Vec::new(),
        other: Vec::new(),
        batch: Vec::new(),
    };
    // The handle is not needed: the request's token ends the job, and the sink hears its end.
    let _ = cx.services().jobs.spawn(spec, Box::new(lines));
}

/// Keep this many bytes each from stderr and diagnostic lines on stdout.
const OUTPUT_KEPT: usize = 4096;

/// The I/O or relay thread can block on a full sink. At exit, flush an unterminated
/// text line but discard an incomplete NUL-delimited path.
struct Lines {
    name: String,
    separator: u8,
    parser: Box<dyn LineParser>,
    req: SourceRequest,
    sink: CandidateSink,
    core: CoreSender,
    /// The start of a line the last read cut.
    line: Vec<u8>,
    errors: Vec<u8>,
    other: Vec<u8>,
    batch: Vec<Candidate>,
}

impl Lines {
    fn take_line(&mut self, bytes: &[u8]) {
        let text = String::from_utf8_lossy(record(bytes, self.separator));
        match self.parser.line(&text, &self.req) {
            Line::Row(candidate) => self.batch.push(candidate),
            Line::Other => {
                keep(&mut self.other, text.as_bytes());
                keep(&mut self.other, b"\n");
            }
            Line::Skip => {}
        }
    }

    fn flush(&mut self) {
        if self.batch.is_empty() {
            return;
        }
        let batch = CandidateBatch(std::mem::take(&mut self.batch));
        if self.sink.push_blocking(batch).is_err() {
            // The session stopped reading. Cancelling the request stops the job.
            self.req.cancel.cancel();
        }
    }
}

fn keep(kept: &mut Vec<u8>, bytes: &[u8]) {
    let room = OUTPUT_KEPT.saturating_sub(kept.len());
    kept.extend_from_slice(&bytes[..room.min(bytes.len())]);
}

/// Only records split across reads need a copy.
pub(crate) fn next_record<'a>(
    rest: &mut &'a [u8],
    partial: &mut Vec<u8>,
    separator: u8,
) -> Option<Cow<'a, [u8]>> {
    let bytes = std::mem::take(rest);
    let Some(end) = memchr::memchr(separator, bytes) else {
        partial.extend_from_slice(bytes);
        return None;
    };
    let (part, tail) = bytes.split_at(end);
    *rest = &tail[1..];
    if partial.is_empty() {
        Some(Cow::Borrowed(part))
    } else {
        partial.extend_from_slice(part);
        Some(Cow::Owned(std::mem::take(partial)))
    }
}

/// A carriage return belongs to a NUL-delimited name, even at its end.
pub(crate) fn record(bytes: &[u8], separator: u8) -> &[u8] {
    if separator == b'\n' {
        bytes.strip_suffix(b"\r").unwrap_or(bytes)
    } else {
        bytes
    }
}

impl OutputSink for Lines {
    fn batch(&mut self, batch: OutputBatch) {
        match batch.stream {
            OutputStream::Stderr => keep(&mut self.errors, &batch.bytes),
            OutputStream::Stdout | OutputStream::Pty => {
                let mut rest: &[u8] = &batch.bytes;
                while let Some(line) = next_record(&mut rest, &mut self.line, self.separator) {
                    self.take_line(&line);
                }
                self.flush();
            }
        }
    }

    fn exited(&mut self, info: &ExitInfo) {
        if !self.line.is_empty() && self.separator != 0 {
            let line = std::mem::take(&mut self.line);
            self.take_line(&line);
        }
        self.flush();
        self.sink.close();
        if self.req.cancel.is_cancelled() {
            return;
        }
        let end = RunEnd {
            name: &self.name,
            status: &info.status,
            errors: &self.errors,
            other: &self.other,
        };
        self.parser.ended(&end, &self.core, &self.req);
    }
}

/// `rg` and `grep` exit with code 1 and no diagnostic when nothing matches.
fn failure(end: &RunEnd<'_>) -> Option<String> {
    let first = String::from_utf8_lossy(end.errors)
        .lines()
        .find(|l| !l.trim().is_empty())
        .map(str::to_owned);
    match end.status {
        ExitStatus::Code(0 | 1) if first.is_none() => None,
        ExitStatus::Code(0) => None,
        ExitStatus::NotStarted => Some(format!("{}: the command could not start", end.name)),
        _ => Some(format!(
            "{}: {}",
            end.name,
            first.unwrap_or_else(|| "the command failed".to_owned())
        )),
    }
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
