// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Run `rg` or `fd` in the selected directory so the job runs on the host that owns it.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use ned_base::{BatchLimits, CancelToken, batch_reader};
use ned_core::redisplay::modeline::WorkNotice;
use ned_core::{AsyncCx, CmdError};
use ned_platform::fs::ssh::RemoteName;
use ned_platform::remote::wsl::{Feature, job_dir};
use ned_proc::output::batch::BatchingSink;
use ned_proc::{Capture, ChildContext, ExitStatus, JobIo, JobSpec, KillPolicy, OutputStream, Owner, Session};
use ned_text::Text;
use rustc_hash::FxHashSet;

const MAX_JOBS: usize = 4;

const MAX_STDERR: usize = 16 << 10;

/// `rg` emits `path NUL line:text LF`. Paths can contain LF.
/// File lists from `rg` and `fd` use `path NUL`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tool {
    Rg { max_columns: Option<usize> },
    RgFiles,
    Fd,
}

fn start_error(label: &str, err: ned_proc::JobError) -> CmdError {
    match err {
        ned_proc::JobError::Cancelled => CmdError::Cancelled,
        err => CmdError::user(format!("{label}: {err}")),
    }
}

/// Job failures accumulate, but cancellation ends the whole search.
pub(crate) async fn run_all(
    jobs: impl Iterator<Item = impl Future<Output = Result<(), CmdError>>>,
) -> Result<Vec<String>, CmdError> {
    use futures_util::StreamExt;
    let mut running = futures_util::stream::iter(jobs).buffer_unordered(MAX_JOBS);
    let mut failures = Vec::new();
    while let Some(result) = running.next().await {
        match result {
            Ok(()) => {}
            Err(CmdError::Cancelled) => return Err(CmdError::Cancelled),
            Err(error) => failures.push(error.to_string()),
        }
    }
    Ok(failures)
}

/// A visit looks up the name as given, then its real path. A search reports paths under the
/// selected root even when it is a link. Below the root rg does not follow links.
pub(crate) async fn visiting(
    core: &AsyncCx,
    roots: &[PathBuf],
    unsaved: Vec<(PathBuf, Text)>,
) -> Result<BTreeMap<PathBuf, Text>, CmdError> {
    let mut open = BTreeMap::new();
    for (name, text) in unsaved {
        open.entry(name).or_insert(text);
    }
    let hosts: FxHashSet<_> = open
        .keys()
        .filter_map(|p| RemoteName::parse(p).map(|n| n.key()))
        .collect();
    let selected = roots
        .iter()
        .filter(|p| RemoteName::parse(p).is_some_and(|n| hosts.contains(&n.key())));
    let names = RefCell::new(BTreeMap::new());
    let failures = run_all(selected.map(|root| {
        let (open, names) = (&open, &names);
        async move {
            if let Some(text) = open.get(root) {
                names.borrow_mut().insert(root.clone(), text.clone());
                return Ok(());
            }
            let real = core.services().vfs.canonicalize(root).await.map_err(|err| {
                let reason = ned_core::files::io_reason(&err);
                CmdError::user(format!("{}: {reason}", ned_platform::path::shown(root)))
            })?;
            let mut names = names.borrow_mut();
            for base in std::iter::once(root).chain((&real != root).then_some(&real)) {
                for (path, text) in open.range(base.clone()..) {
                    let Ok(rest) = path.strip_prefix(base) else { break };
                    let mut name = root.clone();
                    if !rest.as_os_str().is_empty() {
                        name.push(rest);
                    }
                    names.entry(name).or_insert_with(|| text.clone());
                }
            }
            Ok(())
        }
    }))
    .await?;
    crate::find::report_failures(core, &failures, true)?;
    Ok(names.into_inner())
}

/// `rg` exiting 1 with no output means no match.
pub(crate) async fn run(
    core: &AsyncCx,
    dir: &Path,
    tool: Tool,
    args: Vec<OsString>,
    cancel: &CancelToken,
    mut publish: impl AsyncFnMut(&[u8]) -> Result<(), CmdError>,
) -> Result<(), CmdError> {
    let program = match tool {
        Tool::Rg { .. } | Tool::RgFiles => "rg",
        Tool::Fd => "fd",
    };
    let jobs = &core.services().jobs;
    let label = format!("{program} in {}", ned_platform::path::shown(dir));
    // The producer can stop independently at the result limit. Quit stops the whole invocation.
    let quit = core.invocation().map(|inv| (inv.buffer, Rc::new(inv.cancel)));
    let _notice = core.update(|cx| {
        if let Some((buf, token)) = &quit {
            crate::jobs::stop_on_quit(cx.editor(), *buf, token);
        }
        // Checking the file list is part of the search already announced.
        (tool != Tool::RgFiles).then(|| {
            let stop = ned_core::keymap::describe::KeyNames::here(cx.editor()).key("keyboard.quit_dwim");
            WorkNotice::say_literal(cx, format!("Running {label}… ({stop} to stop)"))
        })
    })?;
    let (sink, mut output) = batch_reader(BatchLimits::BYTES);
    let handle = jobs.spawn(
        JobSpec {
            program: program.into(),
            args,
            cwd: job_dir(Feature::Search, dir).into_owned(),
            context: ChildContext::Job,
            extra_env: Vec::new(),
            io: JobIo::Pipes {
                stdin: false,
                stdout: Capture::Stream,
                stderr: Capture::Stream,
            },
            input: None,
            label: label.clone(),
            session: Session::Group,
            owner: Owner::Feature("dir"),
            kill: KillPolicy::immediate(),
            cancel: cancel.clone(),
            query_on_exit: false,
        },
        Box::new(BatchingSink::new(sink)),
    );
    let guard = handle.terminate_on_drop();
    handle.started().await.map_err(|err| start_error(&label, err))?;
    let mut stderr = Vec::new();
    let mut stdout_empty = true;
    let mut records = Records::new(tool);
    while let Some(batch) = output.recv().await {
        if cancel.is_cancelled() {
            return Err(CmdError::Cancelled);
        }
        for chunk in batch.chunks() {
            let bytes = &chunk.bytes;
            if chunk.stream == OutputStream::Stderr {
                let room = MAX_STDERR.saturating_sub(stderr.len());
                stderr.extend_from_slice(&bytes[..room.min(bytes.len())]);
                continue;
            }
            stdout_empty &= bytes.is_empty();
            let end = records.append(bytes);
            if end != 0 {
                publish(&records.bytes[..end]).await?;
                records.bytes.drain(..end);
            }
        }
    }
    let status = handle.exited().await.status;
    guard.disarm();
    if cancel.is_cancelled() {
        return Err(CmdError::Cancelled);
    }
    match status {
        ExitStatus::Code(0) if records.bytes.is_empty() => Ok(()),
        ExitStatus::Code(0) => Err(CmdError::user(format!("{label}: incomplete result record"))),
        ExitStatus::Code(1) if tool != Tool::Fd && stderr.is_empty() && stdout_empty => Ok(()),
        _ => Err(CmdError::user(format!(
            "{label}: {status:?} {}",
            String::from_utf8_lossy(&stderr).trim()
        ))),
    }
}

/// Frames complete records across pipe reads. For long matching lines keep just enough bytes
/// for the grep parser to mark the text omitted, including a possible CR before the newline.
struct Records {
    tool: Tool,
    bytes: Vec<u8>,
    field: Field,
}

enum Field {
    Path,
    Number,
    Text { remaining: usize },
}

impl Records {
    fn new(tool: Tool) -> Self {
        Self {
            tool,
            bytes: Vec::new(),
            field: Field::Path,
        }
    }

    /// Appends one pipe read and returns the length of the complete prefix of the buffer.
    fn append(&mut self, mut bytes: &[u8]) -> usize {
        let mut complete = 0;
        while !bytes.is_empty() {
            let delimiter = match self.field {
                Field::Path => 0,
                Field::Number => b':',
                Field::Text { .. } => b'\n',
            };
            let len = bytes.iter().position(|&b| b == delimiter).unwrap_or(bytes.len());
            let keep = match &mut self.field {
                Field::Text { remaining } => {
                    let keep = len.min(*remaining);
                    *remaining -= keep;
                    keep
                }
                _ => len,
            };
            self.bytes.extend_from_slice(&bytes[..keep]);
            if len == bytes.len() {
                break;
            }
            bytes = &bytes[len + 1..];
            self.bytes.push(delimiter);
            self.field = match (&self.field, self.tool) {
                (Field::Path, Tool::Rg { .. }) => Field::Number,
                (Field::Number, Tool::Rg { max_columns }) => Field::Text {
                    remaining: max_columns.map_or(usize::MAX, |limit| limit.saturating_add(2)),
                },
                _ => {
                    complete = self.bytes.len();
                    Field::Path
                }
            };
        }
        complete
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_records_keep_paths_and_skip_only_the_text_of_long_lines() {
        let input = b"a\nb\x001:123456789\r\nc\x002:xy\n";
        for chunk_size in 1..=input.len() {
            let mut records = Records::new(Tool::Rg { max_columns: Some(2) });
            let mut out = Vec::new();
            for chunk in input.chunks(chunk_size) {
                let end = records.append(chunk);
                out.extend(records.bytes.drain(..end));
            }
            assert_eq!(out, b"a\nb\x001:1234\nc\x002:xy\n");
            assert!(records.bytes.is_empty());
        }
    }
}
