// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Windows uses pipes because its pseudoconsole redraws output. Echo input on pipes only,
//! never passwords. Programs that read passwords directly from the console cannot be
//! answered through stdin.

use std::cell::Cell;
use std::collections::VecDeque;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use futures_util::future::LocalBoxFuture;
use ned_base::BufferId;
use ned_core::command::args::{ArgSpec, ArgValue, Args, Initial};
use ned_core::command::invocation::Invocation;
use ned_core::editor::Editor;
use ned_core::prompt::{self, Asker, history};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{AsyncCx, CmdError, CmdResult, CommandDef, Handler};
use ned_platform::pty::InputFailure;
use ned_proc::{ExitInfo, JobHandle, OutputBatch, OutputSink, OutputStream};
use regex::Regex;
use tokio_util::bytes::Bytes;

use crate::buffer;
use crate::run;

const HISTORY: &str = "compile-input";

/// A prompt can include a URL or key path between the keyword and the final colon.
static PASSWORD: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:password|passwd|passphrase|pass phrase|passcode|pin|otp|secret|token|api[ _-]?key|(?:verification|one-time) code)\b[^\n]*[:：]\s*\z",
    )
    .ok()
});

pub fn asks_password(last_line: &str) -> bool {
    PASSWORD.as_ref().is_some_and(|re| re.is_match(last_line))
}

#[derive(Clone)]
pub(crate) struct Sender {
    job: JobHandle,
    echo: Option<Echo>,
    secret: bool,
}

pub(crate) fn sender(ed: &mut Editor, b: BufferId) -> Option<Sender> {
    let (job, echo) = run::live_input(ed, b)?;
    if !buffer::sync(ed, b, None) {
        return None;
    }
    let secret = job.hidden_input() || asks_password(&last_line(ed, b));
    Some(Sender { job, echo, secret })
}

#[derive(Clone)]
pub(crate) struct Echo {
    sink: Arc<Mutex<Box<dyn OutputSink>>>,
    pending: Arc<Mutex<VecDeque<Bytes>>>,
}

impl Echo {
    pub(crate) fn new(sink: Box<dyn OutputSink>) -> Self {
        Self {
            sink: Arc::new(Mutex::new(sink)),
            pending: Arc::default(),
        }
    }

    /// Flush pending input under the output lock so a reply cannot precede its echo.
    /// Keep that lock off the core because the output worker can block the sink.
    fn send(&self, job: &JobHandle, line: Bytes) -> CmdResult {
        {
            let mut pending = lock(&self.pending);
            job.write(line.clone())
                .map_err(|err| CmdError::user(format!("Cannot send input: {err}")))?;
            pending.push_back(line);
        }
        let echo = self.clone();
        // Without the thread, the line shows with the job's next output.
        let _ = ned_base::thread::builder()
            .name("ned-compile-echo".into())
            .spawn(move || echo.flush(&mut lock(&echo.sink)));
        Ok(())
    }

    fn flush(&self, out: &mut Box<dyn OutputSink>) {
        let lines = std::mem::take(&mut *lock(&self.pending));
        for bytes in lines {
            out.batch(OutputBatch {
                stream: OutputStream::Stdout,
                bytes,
            });
        }
    }
}

fn lock<T: ?Sized>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl OutputSink for Echo {
    fn batch(&mut self, batch: OutputBatch) {
        let mut out = lock(&self.sink);
        self.flush(&mut out);
        out.batch(batch);
    }

    fn exited(&mut self, info: &ExitInfo) {
        let mut out = lock(&self.sink);
        self.flush(&mut out);
        out.exited(info);
    }
}

fn last_line(ed: &Editor, b: BufferId) -> String {
    let (Some(buffer), Some(out)) = (ed.buffers.get(b), buffer::output(ed, b)) else {
        return String::new();
    };
    let text = buffer.text();
    let end = out.end_pos().min(text.len());
    let start = text.line_range(text.line_of(end)).start.min(end);
    text.get_slice(start..end)
        .map(|s| s.to_string())
        .unwrap_or_default()
}

fn send_input(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let found = core.update(|cx| {
            let ed = cx.editor();
            let b = run::target_buffer(ed, Some(inv.buffer), run::Target::Running)?;
            let to = sender(ed, b)?;
            Some((to, b, buffer::output(ed, b)?.generation))
        })?;
        let (mut to, b, generation) =
            found.ok_or_else(|| CmdError::user("No compilation process is running"))?;
        let secret = to.secret;
        let spec = ArgSpec::Text {
            prompt: Arc::from(if secret { "Password: " } else { "Send input: " }),
            history: Some(Arc::from(if secret { history::NONE } else { HISTORY })),
            initial: if secret { Initial::Masked } else { Initial::Empty },
        };
        let job = to.job.clone();
        let checked = Cell::new(None);
        let hidden = move |ed: &mut Editor| {
            // Echo can change on its own. Only rescan the question when the output changes.
            job.hidden_input()
                || (buffer::sync(ed, b, Some(generation))
                    && ed.buffers.get(b).is_some_and(|buf| {
                        let version = Some(buf.version());
                        checked.replace(version) != version && asks_password(&last_line(ed, b))
                    }))
        };
        let (answer, masked) = prompt::ask_process_input(&core, Asker::of(&inv), &spec, hidden).await?;
        to.secret = masked;
        let line = match answer {
            ArgValue::Text(text) => text,
            _ => return Err(CmdError::user("Input is a line of text")),
        };
        write_line(&core, &to, &line)
    })
}

fn too_long(limit: usize) -> String {
    format!("The program reads at most {limit} bytes in one line. Nothing was sent.")
}

pub(crate) fn write_line(core: &AsyncCx, to: &Sender, line: &str) -> CmdResult {
    let oversized = to.job.is_pty()
        && ned_platform::pty::CANONICAL_LINE_LIMIT
            .is_some_and(|limit| line.len() > limit && line.split('\n').any(|part| part.len() > limit));
    if oversized && let Some(limit) = to.job.line_limit() {
        return Err(CmdError::user(too_long(limit)));
    }
    let mut bytes = Vec::with_capacity(line.len() + 1);
    bytes.extend_from_slice(line.as_bytes());
    bytes.push(b'\n');
    let bytes = Bytes::from(bytes);
    // Lua can send input synchronously in compile.started, before the PTY
    // exists. Keep it in the job's FIFO and let the actor check the mode.
    let receipt = if oversized {
        to.job.write_if_raw(bytes, to.secret)
    } else if to.secret {
        to.job.write_secret(bytes)
    } else if let Some(echo) = &to.echo {
        return echo.send(&to.job, bytes);
    } else {
        to.job.write_confirmed(bytes)
    }
    .map_err(|err| CmdError::user(format!("Cannot send input: {err}")))?;
    let notify = core.clone();
    core.spawn(
        ned_core::runtime::TaskScope::Detached,
        "compile.input",
        async move {
            let message = match receipt.await {
                Ok(()) => return,
                Err(InputFailure::LineTooLong(limit)) => too_long(limit),
                Err(err @ InputFailure::Echo) => {
                    format!("Cannot send input: {err}. Stop the compilation and run it again.")
                }
                Err(err) => format!("Cannot send input: {err}."),
            };
            let _ = notify.update(|cx| cx.editor().message_literal(message));
        },
    );
    Ok(())
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.command(CommandDef::anywhere(
        "compile.send_input",
        "Send a line of input to the running compilation (masked after a password prompt).",
        Handler::Async(send_input),
    ))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_prompts_are_recognised() {
        assert!(asks_password("[sudo] password for me: "));
        assert!(asks_password("Password:"));
        assert!(asks_password(
            "Enter passphrase for key '/home/me/.ssh/id_ed25519': "
        ));
        assert!(asks_password("Enter PIN: "));
        assert!(asks_password("Verification code: "));
        assert!(asks_password("Paste your access token: "));
        assert!(asks_password("API key: "));
        assert!(asks_password("Password for 'https://me@example.org': "));
        assert!(!asks_password("Name? "));
        assert!(!asks_password("Host key: "));
        assert!(!asks_password("password stored in keyring\n"));
        assert!(!asks_password("spinning: "));
    }
}
