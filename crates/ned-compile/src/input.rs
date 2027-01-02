// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Windows uses pipes because its pseudoconsole redraws output. Echo input on pipes only,
//! never passwords. Programs that read passwords directly from the console cannot be
//! answered through stdin.

use std::cell::Cell;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError};

use futures_util::future::LocalBoxFuture;
use ned_base::BufferId;
use ned_core::command::args::Args;
use ned_core::command::invocation::Invocation;
use ned_core::editor::Editor;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::shell::input;
pub use ned_core::shell::input::asks_password;
use ned_core::{AsyncCx, CmdError, CmdResult, CommandDef, Handler};
use ned_proc::{ExitInfo, JobHandle, OutputBatch, OutputSink, OutputStream};
use tokio_util::bytes::Bytes;

use crate::buffer;
use crate::run;

const HISTORY: &str = "compile-input";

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
        let (line, masked) = input::read_line(&core, &inv, HISTORY, to.secret, hidden).await?;
        to.secret = masked;
        write_line(&core, &to, &line)
    })
}

pub(crate) fn write_line(core: &AsyncCx, to: &Sender, line: &str) -> CmdResult {
    if !to.secret
        && let Some(echo) = &to.echo
    {
        return echo.send(&to.job, format!("{line}\n").into());
    }
    input::write_line(core, &to.job, line, to.secret)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.command(CommandDef::anywhere(
        "compile.send_input",
        "Send a line of input to the running compilation (masked after a password prompt).",
        Handler::Async(send_input),
    ))?;
    Ok(())
}
