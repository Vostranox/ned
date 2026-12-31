// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::borrow::Cow;
use std::fmt::Write as _;
use std::rc::Rc;

use futures_util::future::LocalBoxFuture;
use ned_base::BufferId;
use ned_core::buffer::BufferSpec;
use ned_core::buffer::provider::{BufferProvider, Refresh};
use ned_core::command::args::Args;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::view::{DisplayAction, DisplayParams, display_buffer};
use ned_core::{AsyncCx, CmdError, CmdResult, CommandDef, Cx, Handler, Invocation};
use ned_lsp::{LogEntry, ServerHandle};
use ned_text::SelectionSet;

use crate::attach;
use crate::util::replace_provider_text;

struct LogOf(ServerHandle);

struct LogProvider;

impl BufferProvider for LogProvider {
    fn refresh(
        &self,
        cx: AsyncCx,
        buf: BufferId,
        _why: Refresh,
    ) -> LocalBoxFuture<'static, Result<(), CmdError>> {
        Box::pin(async move { cx.update(|cx| render(cx, buf))? })
    }

    fn describe(&self) -> Cow<'static, str> {
        Cow::Borrowed("a language server's log")
    }
}

fn lines(entries: &[LogEntry]) -> String {
    let mut out = String::with_capacity(entries.iter().map(|e| e.text.len() + 12).sum());
    for entry in entries {
        let _ = writeln!(out, "{} {}", entry.kind.as_str(), entry.text);
    }
    out
}

fn render(cx: &mut Cx<'_>, buf: BufferId) -> CmdResult {
    let ed = cx.editor();
    let server = ed
        .buffers
        .get(buf)
        .and_then(|b| b.ext.get::<LogOf>())
        .map(|l| l.0.clone())
        .ok_or_else(|| CmdError::user("This buffer shows no server's log"))?;
    let text = lines(&server.log_since(0));
    replace_provider_text(cx, buf, &text)
}

pub(crate) fn log_buffer(cx: &mut Cx<'_>, server: &ServerHandle) -> Result<BufferId, CmdError> {
    let name = format!("lsp log: {}", server.name());
    let ed = cx.editor();
    let existing = ed
        .buffers
        .iter()
        .find_map(|(id, b)| (b.ext.get::<LogOf>()?.0.id() == server.id()).then_some(id));
    let buf = match existing {
        Some(buf) => buf,
        None => {
            let buf = ed.create_buffer(BufferSpec::log(&name));
            if let Some(b) = ed.buffers.get_mut(buf) {
                b.provider = Some(Rc::new(LogProvider));
            }
            buf
        }
    };
    if let Some(b) = cx.editor().buffers.get_mut(buf) {
        b.ext.insert(LogOf(server.clone()));
    }
    render(cx, buf)?;
    Ok(buf)
}

fn show(cx: &mut Cx<'_>, inv: &Invocation, _: &Args) -> CmdResult {
    let server = attach::server_for(cx.editor(), inv.buffer).ok_or_else(attach::no_server)?;
    let buf = log_buffer(cx, &server)?;
    let params = DisplayParams {
        select: true,
        ..DisplayParams::PLAIN
    };
    let view = display_buffer(cx, buf, DisplayAction::Other, params)
        .ok_or_else(|| CmdError::user("No window to show the log in"))?;
    let end = cx.editor().buffers.get(buf).map_or(0, |b| b.text().len());
    if let Some(v) = cx.editor().views.get_mut(view) {
        v.sels = SelectionSet::new(end);
    }
    Ok(())
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.command(CommandDef::anywhere(
        "lsp.log",
        "Show the log of this buffer's language server.",
        Handler::Sync(show),
    ))?;
    Ok(())
}
