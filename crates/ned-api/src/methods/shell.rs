// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Shell access to buffers and the kill ring. Kills can contain passwords, so agents
//! need permission to read or set them by default.

use std::path::PathBuf;
use std::sync::Arc;

use futures_util::future::BoxFuture;
use ned_api_proto::methods::{
    BufferCreate, BufferCreateParams, BufferCreateResult, DirectoryGet, DirectoryResult, Empty, KillGet,
    KillNew, KillText,
};
use ned_base::{ErrorKind, FrameId, ModeId, ViewId, WireId};
use ned_core::buffer::BufferSpec;
use ned_core::clipboard;
use ned_core::edit::open_tx::Origin;
use ned_core::edit_session::show_aside;
use ned_core::kill::{self, KillEntry};
use ned_core::mode::{self, activate, detect};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::server;
use ned_core::view::display_rule::{DisplayAction, DisplayParams};
use ned_core::{Cx, Editor};
use ned_rpc::RpcError;
use ned_text::Text;

use super::editor::absolute;
use super::{Exec, MethodCx, failure, focused_window, gone, refused, typed};
use crate::server::policy::{CallerClass, Policy};

const STDIN: &str = "stdin";

struct NewBuffer {
    title: Option<String>,
    mode: Option<String>,
    dir: PathBuf,
    window: Option<PipeWindow>,
}

struct PipeWindow {
    frame: FrameId,
    attachment: u64,
    parked: bool,
}

fn parked_workspace(ed: &Editor) -> Result<Option<FrameId>, RpcError> {
    // Initial scratch text is unmodified. Only a stateful restart carries it
    // to the first visible window, and an exit skips it during recovery.
    if server::exiting(ed) {
        return Err(refused(ErrorKind::Io, "The server is exiting"));
    }
    if ed.bare() {
        return Err(refused(
            ErrorKind::Io,
            "A server without a display cannot keep piped text across a restart with -Q",
        ));
    }
    Ok(server::display_missing(ed)
        .and_then(|_| server::parked(ed))
        .filter(|&f| server::quick_frame(ed) != Some(f) && ned_core::view::frame::own_class(ed, f).is_none()))
}

impl PipeWindow {
    fn target(&self, ed: &Editor) -> Result<(FrameId, ViewId), RpcError> {
        let available = if self.parked {
            parked_workspace(ed)? == Some(self.frame) && ed.frames[self.frame].attachment == self.attachment
        } else {
            server::matches_attachment(ed, self.frame, self.attachment)
        };
        server::client_window(ed, self.frame)
            .filter(|_| available)
            .map(|view| (self.frame, view))
            .ok_or_else(|| refused(ErrorKind::Io, "The window closed before the input arrived"))
    }
}

fn major_mode(ed: &Editor, name: &str) -> Result<ModeId, RpcError> {
    let id = mode::named(ed, name)
        .ok_or_else(|| refused(ErrorKind::InvalidArgument, format!("no mode {name}")))?;
    if !ed.reg.modes.get(id).is_some_and(mode::ModeDef::is_major) {
        return Err(failure(&mode::ModeError::NotMajor(name.into())));
    }
    Ok(id)
}

/// An attached frame can still fail to acquire a native window. Keep the input with
/// the request until the same attachment can actually display it.
async fn pipe_window(cx: &MethodCx, mode: Option<String>) -> Result<PipeWindow, RpcError> {
    let cancel = cx.cancel.clone();
    let (window, ready) = cx
        .core
        .frame_request("ned-api pipe window", move |cx| {
            if cancel.is_cancelled() {
                return Err(RpcError::cancelled());
            }
            // Reject a bad mode before opening a window. A reload can change it during the wait.
            if let Some(name) = mode {
                major_mode(cx.editor(), &name)?;
            }
            // A server started without a display can accept input in its parked
            // workspace. A failed window creation must still reach the caller.
            let (frame, parked) = match server::client_frame(cx) {
                Ok(frame) => (frame, false),
                Err(why) => {
                    let frame = parked_workspace(cx.editor())?
                        .ok_or_else(|| refused(ErrorKind::Io, why.to_string()))?;
                    (frame, true)
                }
            };
            let ed = cx.editor();
            let window = PipeWindow {
                frame,
                attachment: ed.frames[frame].attachment,
                parked,
            };
            Ok((window, server::wait_for_window(ed, frame)))
        })
        .await
        .map_err(gone)??;
    if let Some(ready) = ready {
        ned_core::command::cancellable(&cx.cancel, ready)
            .await
            .map_err(|_| RpcError::cancelled())?
            .map_err(|_| refused(ErrorKind::Io, "Window creation ended"))?
            .map_err(|err| failure(&err))?;
    }
    Ok(window)
}

fn create(cx: &mut Cx<'_>, new: NewBuffer, text: Text) -> Result<BufferCreateResult, RpcError> {
    let ed = cx.editor();
    let chosen = match new.mode.as_deref() {
        Some(name) => Some(major_mode(ed, name)?),
        None => detect::detect(ed, None, &text),
    };
    let title = new.title.as_deref().filter(|t| !t.is_empty()).unwrap_or(STDIN);
    let target = new.window.map(|window| window.target(ed)).transpose()?;
    let dir = match target {
        Some((_, view)) if new.dir.as_os_str().is_empty() => ned_core::view::buffer_dir(ed, view),
        _ => new.dir,
    };
    let buffer = ed.create_buffer(BufferSpec::scratch(title).in_dir(dir).with_text(text));
    if let Some(mode) = chosen
        && let Err(err) = activate::set_major(cx, buffer, mode)
    {
        cx.editor().kill_buffer(buffer);
        return Err(failure(&err));
    }
    match target {
        Some((frame, view)) => {
            let ed = cx.editor();
            let shown = ed.show_buffer(view, buffer);
            if ed.views.get(shown).is_none_or(|v| v.buffer != buffer)
                || ned_core::view::ops::select(ed, shown).is_err()
            {
                ed.kill_buffer(buffer);
                return Err(refused(ErrorKind::Io, "Could not show the input in the window"));
            }
            server::raise_if_unfocused(ed, frame);
        }
        None => {
            show_aside(cx, buffer, DisplayAction::Other, DisplayParams::PLAIN);
        }
    }
    let name = cx
        .editor()
        .buffers
        .get(buffer)
        .map(|b| b.name().to_string())
        .unwrap_or_default();
    Ok(BufferCreateResult {
        buffer: buffer.to_wire(),
        name,
    })
}

fn buffer_create(
    cx: MethodCx,
    params: BufferCreateParams,
) -> BoxFuture<'static, Result<BufferCreateResult, RpcError>> {
    Box::pin(async move {
        let BufferCreateParams {
            text,
            title,
            mode,
            cwd,
        } = params;
        let dir = match cwd.as_deref() {
            Some(cwd) => absolute(cwd, None)?,
            None => PathBuf::new(),
        };
        let text = cx
            .offload
            .run(text.len(), &cx.cancel, move || Text::from(text.as_str()))
            .await
            .map_err(|_| RpcError::cancelled())?;
        let window = if cx.caller.class == CallerClass::User {
            Some(pipe_window(&cx, mode.clone()).await?)
        } else {
            None
        };
        let new = NewBuffer {
            title,
            mode,
            dir,
            window,
        };
        cx.change("ned-api buffer.create", move |cx| create(cx, new, text))
            .await
    })
}

fn focused_dir(ed: &Editor) -> Option<PathBuf> {
    let (_, view) = focused_window(ed)?;
    let dir = ned_core::view::buffer_dir(ed, view);
    (!dir.as_os_str().is_empty()).then_some(dir)
}

fn directory_get(cx: MethodCx, _params: Empty) -> BoxFuture<'static, Result<DirectoryResult, RpcError>> {
    Box::pin(async move {
        let dir = cx
            .core
            .call("ned-api directory.get", |cx| focused_dir(cx.editor()))
            .await
            .map_err(gone)?
            .ok_or_else(|| refused(ErrorKind::NotFound, "the focused window shows no directory"))?;
        Ok(DirectoryResult {
            path: ned_platform::path::shown(&dir).into_owned(),
        })
    })
}

/// Another program may have put newer text on the clipboard since the last kill.
fn kill_get(cx: MethodCx, _params: Empty) -> BoxFuture<'static, Result<KillText, RpcError>> {
    Box::pin(async move {
        cx.core
            .spawn_call(Origin::Api(cx.caller.id), |core| {
                Box::pin(async move {
                    let foreign = clipboard::read_foreign(&core)
                        .await
                        .map_err(|err| refused(ErrorKind::Internal, err.to_string()))?;
                    core.update(|cx| {
                        let ring = &mut cx.editor().kill;
                        if let Some(text) = foreign {
                            ring.push(KillEntry::text(text));
                        }
                        ring.iter().next().map(KillEntry::joined)
                    })
                    .map_err(|err| refused(ErrorKind::Internal, err.to_string()))?
                    .map(|text| KillText {
                        text: text.to_string(),
                    })
                    .ok_or_else(|| refused(ErrorKind::NotFound, "the kill ring is empty"))
                })
            })
            .await
            .map_err(gone)?
    })
}

fn kill_new(cx: MethodCx, params: KillText) -> BoxFuture<'static, Result<Empty, RpcError>> {
    Box::pin(async move {
        let text: Arc<str> = Arc::from(params.text);
        cx.change("ned-api kill.new", move |cx| {
            kill::kill_new(cx, KillEntry::text(text));
            Ok(Empty {})
        })
        .await
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.api_method(typed::<BufferCreate>(
        Exec::Call,
        false,
        Policy::Allow,
        buffer_create,
    ));
    reg.api_method(typed::<DirectoryGet>(
        Exec::Call,
        false,
        Policy::Allow,
        directory_get,
    ));
    reg.api_method(typed::<KillGet>(Exec::Task, false, Policy::Prompt, kill_get));
    reg.api_method(typed::<KillNew>(Exec::Call, false, Policy::Prompt, kill_new));
    Ok(())
}
