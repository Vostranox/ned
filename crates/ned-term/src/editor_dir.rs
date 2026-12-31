// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use futures_util::future::LocalBoxFuture;
use ned_base::BufferId;
use ned_core::buffer::BufferKind;
use ned_core::command::StaticPlace;
use ned_core::command::args::Args;
use ned_core::command::invocation::Invocation;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::view::{ViewRole, side};
use ned_core::{AsyncCx, CmdError, CmdResult, CommandDef, Cx, Handler};

use crate::{api, state};

/// Remember the buffer even if a terminal takes over its window.
#[derive(Default)]
struct LastEditorBuffer(BufferId);

fn remember_editor(cx: &mut Cx<'_>) {
    let ed = cx.editor();
    let Some(frame) = ed.focused_frame() else { return };
    if ned_core::server::quick_frame(ed) == Some(frame) {
        return;
    }
    let Some(view) = ed.focused_view(frame).and_then(|v| ed.views.get(v)) else {
        return;
    };
    let Some(buffer) = ed.buffers.get(view.buffer) else {
        return;
    };
    if view.role == ViewRole::Window
        && !matches!(buffer.kind, BufferKind::Terminal(_))
        && !buffer.props.is_internal()
        && !side::windows(ed, frame, ed.frames[frame].current)
            .iter()
            .any(|s| s.view == view.id)
    {
        let b = view.buffer;
        ed.ext.get_or_default::<LastEditorBuffer>().0 = b;
    }
}

fn cd_to_editor(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let dir = core.update(|cx| {
            let ed = cx.editor();
            let b = ed
                .ext
                .get::<LastEditorBuffer>()
                .map(|last| last.0)
                .ok_or_else(|| CmdError::user("No editor directory"))?;
            ed.flush(b);
            let buffer = ed
                .buffers
                .get(b)
                .ok_or_else(|| CmdError::user("No editor directory"))?;
            let dir = if buffer.kind == BufferKind::File {
                buffer
                    .file
                    .as_ref()
                    .and_then(|file| ned_platform::fs::ssh::parent(&file.path))
            } else {
                None
            };
            Ok::<_, CmdError>(dir.unwrap_or_else(|| buffer.dir.clone()))
        })??;
        api::cd(&core, inv.buffer, &dir, api::Evidence::Prompt, &inv.cancel).await
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.background("terminal.editor_directory", remember_editor);
    reg.command(CommandDef::at(
        StaticPlace::Modes(&[state::TERM_MODE]),
        "terminal.cd_to_editor",
        "In a terminal (`terminal.switch`) at its shell prompt: change to the directory of the last editor window you worked in.",
        Handler::Async(cd_to_editor),
    ))?;
    Ok(())
}
