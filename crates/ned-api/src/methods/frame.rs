// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Only users can attach a frontend or end the server, regardless of profile policy.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::rc::Rc;

use futures_util::future::{BoxFuture, LocalBoxFuture};
use ned_api_proto::frame::{
    DISPLAY_VARIABLES, FrameInfo, FrameListResult, FrameNewParams, FrameNewResult, ServerExitResult,
    ServerInfoResult,
};
use ned_api_proto::methods::{Empty, FrameList, FrameNew, ServerDetails, ServerExit};
use ned_base::{CallerId, CancelToken, ErrorKind, FrameId, OptionId, WireId};
use ned_core::command::{Prefix, cancellable, dispatch};
use ned_core::edit::open_tx::Origin;
use ned_core::option::store::{self, SetRequest};
use ned_core::option::{OptScope, Source};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::CallError;
use ned_core::server::{self, Frontend, RestartReply, Restarted, StopApproval};
use ned_core::term::{TermStarter, clean_terminal_name};
use ned_core::{AsyncCx, CmdError, CoreSender, Cx, Editor, Value};
use ned_rpc::RpcError;

use super::{Exec, MethodCx, failure, gone, invocation, refused, typed};
use crate::server::policy::{CallerClass, Policy};

type Warning = LocalBoxFuture<'static, Result<(String, StopApproval), CmdError>>;

/// The application knows which jobs, agents and terminal commands a restart would stop.
#[derive(Clone, Copy)]
pub struct RestartWarning(pub fn(AsyncCx) -> Warning);

/// The launcher answers on the same connection that received the warning.
#[derive(Default)]
struct RestartOffers(rustc_hash::FxHashMap<CallerId, StopApproval>);

pub(crate) fn take_offer(ed: &mut Editor, caller: CallerId) -> Option<StopApproval> {
    ed.ext.get_mut::<RestartOffers>()?.0.remove(&caller)
}

fn users_only(cx: &MethodCx, method: &str) -> Result<(), RpcError> {
    if cx.caller.class == CallerClass::User {
        Ok(())
    } else {
        Err(refused(
            ErrorKind::PermissionDenied,
            format!("{method} is for users only: agents and jobs never open or end the server's frames"),
        ))
    }
}

/// The launcher can lose the restart reply. Leave opening the window to its next request.
pub(crate) async fn restart_display(
    core: &CoreSender,
    caller: CallerId,
    cancel: CancelToken,
    display: BTreeMap<String, String>,
) -> Result<(), RpcError> {
    let check = cancel.clone();
    let restart = core
        .frame_request("ned-api restart display", move |cx| {
            if check.is_cancelled() {
                return Err(RpcError::cancelled());
            }
            let approved = take_offer(cx.editor(), caller).unwrap_or_default();
            if server::display_missing(cx.editor()).is_none() {
                return Ok(None);
            }
            let env = display
                .into_iter()
                .filter(|(key, _)| DISPLAY_VARIABLES.contains(&key.as_str()))
                .collect();
            let reply = server::restart(cx, env, Some(approved))
                .map_err(|err| failure(&err))?
                .ok_or_else(|| refused(ErrorKind::Unsupported, "this editor cannot restart by itself"))?;
            Ok(Some(reply))
        })
        .await
        .map_err(gone)??;
    if let Some(restart) = restart {
        wait_for_restart(&cancel, restart).await?;
    }
    Ok(())
}

// A cancelled call stops waiting. Its restart goes on.
async fn wait_for_restart(cancel: &CancelToken, restart: RestartReply) -> Result<Restarted, RpcError> {
    cancellable(cancel, restart)
        .await
        .map_err(|_| RpcError::cancelled())?
        .map_err(|_| gone(CallError::CoreGone))?
        .map_err(|err| failure(&err))
}

fn open(
    cx: &mut Cx<'_>,
    params: FrameNewParams,
    caller: CallerId,
    cancel: CancelToken,
) -> Result<(FrameNewResult, Option<RestartReply>), RpcError> {
    if params.name.is_some() && params.terminal.is_none() {
        return Err(RpcError::invalid_params("frame.new: name requires terminal"));
    }
    let name = params
        .name
        .as_deref()
        .map(clean_terminal_name)
        .transpose()
        .map_err(RpcError::invalid_params)?;
    let ed = cx.editor();
    let approved = take_offer(ed, caller);
    if params.if_none
        && let Some(frame) = server::main_frame(ed)
    {
        server::raise_if_unfocused(ed, frame);
        let existing = FrameNewResult {
            status: "existing".to_owned(),
            frame: Some(frame.to_wire()),
            reason: None,
        };
        return Ok((existing, None));
    }
    // Validate first so invalid options never open a frame.
    let any_frame = OptScope::Frame(FrameId::default());
    let values = params
        .options
        .iter()
        .map(|(name, text)| store::from_text(ed, name, text, &any_frame))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| failure(&err))?;
    let terminal = params
        .terminal
        .map(|argv| {
            let starter = ed.reg.hooks.term_starter.clone();
            starter
                .map(|starter| (starter, argv))
                .ok_or_else(|| refused(ErrorKind::Unsupported, "this ned runs no terminals"))
        })
        .transpose()?;
    let parked = server::parked(ed);
    // Custom options and terminals must not replace the parked frame's layout.
    let opened = if values.is_empty() && terminal.is_none() {
        server::open_frame(cx, Frontend::Gui, None)
    } else {
        server::open_new_frame(cx, Frontend::Gui, None)
    };
    let result = match opened {
        Ok(frame) => {
            if let Some(token) = params.activation_token {
                server::set_activation_token(cx.editor(), frame, &token);
            }
            if let Err(err) = set_up(cx, frame, values, terminal, params.cwd, name, cancel) {
                server::discard(cx, frame);
                return Err(err);
            }
            FrameNewResult {
                status: if parked == Some(frame) {
                    "restored"
                } else {
                    "opened"
                }
                .to_owned(),
                frame: Some(frame.to_wire()),
                reason: None,
            }
        }
        Err(no_display) => {
            let env = params.display.into_iter().collect();
            let restart = if params.restart {
                server::restart(cx, env, Some(approved.unwrap_or_default())).map_err(|err| failure(&err))?
            } else {
                None
            };
            let result = FrameNewResult {
                status: if restart.is_some() {
                    "restarting"
                } else {
                    "no_display"
                }
                .to_owned(),
                frame: None,
                reason: Some(no_display.0.to_string()),
            };
            return Ok((result, restart));
        }
    };
    Ok((result, None))
}

/// The first snapshot has the frame's options and terminal buffer. Only the launch waits.
fn set_up(
    cx: &mut Cx<'_>,
    frame: FrameId,
    values: Vec<(OptionId, Value)>,
    terminal: Option<(Rc<dyn TermStarter>, Vec<String>)>,
    cwd: Option<String>,
    name: Option<&str>,
    cancel: CancelToken,
) -> Result<(), RpcError> {
    for (option, value) in values {
        let request = SetRequest {
            option,
            scope: OptScope::Frame(frame),
            value: Some(value),
            source: Source::Session,
        };
        store::set_now(cx, request).map_err(|err| failure(&err))?;
    }
    let Some((starter, argv)) = terminal else {
        return Ok(());
    };
    let ed = cx.editor();
    let view = ed
        .focused_view(frame)
        .ok_or_else(|| failure(&CmdError::user("The new frame has no window")))?;
    let dir = cwd
        .map(PathBuf::from)
        .unwrap_or_else(|| ned_core::view::buffer_dir(ed, view));
    let prepared = starter.prepare(cx, &argv, &dir, view, name);
    server::launch_on_open(cx, frame, view, prepared, cancel).map_err(|err| failure(&err))
}

/// Report `restarting` only after recovery copies are safe and the restart has committed.
fn new(cx: MethodCx, params: FrameNewParams) -> BoxFuture<'static, Result<FrameNewResult, RpcError>> {
    Box::pin(async move {
        users_only(&cx, "frame.new")?;
        let caller = cx.caller.id;
        loop {
            let cancel = cx.cancel.clone();
            let asked = params.clone();
            let (mut result, ready, restart) = cx
                .core
                .frame_request("ned-api frame.new", move |cx| {
                    if cancel.is_cancelled() {
                        return Err(RpcError::cancelled());
                    }
                    let (result, restart) = open(cx, asked, caller, cancel)?;
                    let ready = result
                        .frame
                        .and_then(FrameId::from_wire)
                        .and_then(|id| server::wait_for_window(cx.editor(), id));
                    Ok::<_, RpcError>((result, ready, restart))
                })
                .await
                .map_err(gone)??;
            if let Some(ready) = ready {
                ready
                    .await
                    .map_err(|_| refused(ErrorKind::Io, "Window creation ended"))?
                    .map_err(|err| failure(&err))?;
            }
            let Some(restart) = restart else {
                if result.status == "no_display"
                    && let Some(reason) = &mut result.reason
                {
                    let cancel = cx.cancel.clone();
                    let notice = super::prompting(&cx.core, caller, move |core| {
                        Box::pin(async move {
                            let Some(RestartWarning(warn)) =
                                core.read(|r| r.editor().ext.get::<RestartWarning>().copied())?
                            else {
                                return Ok::<_, CmdError>(String::new());
                            };
                            let (notice, work) = warn(core.clone()).await?;
                            core.update(|cx| {
                                if !cancel.is_cancelled() {
                                    cx.editor()
                                        .ext
                                        .get_or_default::<RestartOffers>()
                                        .0
                                        .insert(caller, work);
                                }
                            })?;
                            Ok(notice)
                        })
                    })
                    .await?
                    .map_err(|err| failure(&err))?;
                    if !notice.is_empty() {
                        reason.push_str(". ");
                        reason.push_str(&notice);
                    }
                }
                return Ok(result);
            };
            match wait_for_restart(&cx.cancel, restart).await? {
                Restarted::Restarting => return Ok(result),
                // The display is back: the frame opens in the server as it is.
                Restarted::NotNeeded => {}
            }
        }
    })
}

fn frames(ed: &Editor) -> FrameListResult {
    let current = server::current(ed);
    let frames = server::attached(ed)
        .into_iter()
        .filter_map(|id| {
            let frame = ed.frames.get(id)?;
            let buffer = frame
                .tab()
                .and_then(|tab| ed.views.get(tab.selected))
                .and_then(|view| ed.buffers.get(view.buffer))
                .map(|b| b.name().to_string());
            Some(FrameInfo {
                id: id.to_wire(),
                frontend: "gui".to_owned(),
                focused: frame.focused,
                current: current == Some(id),
                tabs: u32::try_from(frame.tabs.len()).unwrap_or(u32::MAX),
                buffer,
            })
        })
        .collect();
    FrameListResult {
        frames,
        parked: server::parked(ed).map(WireId::to_wire),
    }
}

fn list(cx: MethodCx, _params: Empty) -> BoxFuture<'static, Result<FrameListResult, RpcError>> {
    Box::pin(async move {
        cx.core
            .call("ned-api frame.list", |cx| frames(cx.editor()))
            .await
            .map_err(gone)
    })
}

fn info(cx: MethodCx, _params: Empty) -> BoxFuture<'static, Result<ServerInfoResult, RpcError>> {
    Box::pin(async move {
        cx.core
            .call("ned-api server.info", |cx| {
                let ed = cx.editor();
                ServerInfoResult {
                    pid: std::process::id(),
                    version: crate::server::VERSION.to_owned(),
                    persistent: server::persistent(ed),
                    daemon: server::daemon(ed),
                    frames: u32::try_from(server::attached(ed).len()).unwrap_or(u32::MAX),
                    parked: server::parked(ed).is_some(),
                    no_display: server::display_missing(ed).map(|reason| reason.to_string()),
                }
            })
            .await
            .map_err(gone)
    })
}

/// Without a frame to ask in, exit requires recovery copies of unsaved documents.
fn exit(cx: MethodCx, _params: Empty) -> BoxFuture<'static, Result<ServerExitResult, RpcError>> {
    Box::pin(async move {
        users_only(&cx, "server.exit")?;
        let caller = cx.caller.id;
        let ending = cx
            .core
            .spawn_call(Origin::Api(caller), move |core| {
                Box::pin(async move {
                    let call = core.read(|r| {
                        let ed = r.editor();
                        let frame = server::current(ed)?;
                        let view = ned_core::view::ops::selected(ed, frame)?;
                        let command = ed.reg.commands.id("server.exit")?;
                        Some(invocation(
                            command,
                            ned_core::command::InvokeOrigin::Api(caller),
                            None,
                            Prefix::None,
                            (frame, view),
                        ))
                    })?;
                    if let Some(call) = call {
                        dispatch::dispatch(&core, call);
                        Ok(None)
                    } else {
                        core.update(server::ask_exit)?.map(Some)
                    }
                })
            })
            .await
            .map_err(gone)?;
        let status = if let Some(ending) = ending.map_err(|err| failure(&err))? {
            ending
                .await
                .map_err(|_| gone(CallError::CoreGone))?
                .map_err(|err| failure(&err))?;
            "ending"
        } else {
            "asking"
        };
        Ok(ServerExitResult {
            status: status.to_owned(),
        })
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.api_method(typed::<FrameNew>(Exec::Call, false, Policy::Deny, new));
    reg.api_method(typed::<FrameList>(Exec::Call, false, Policy::Allow, list));
    reg.api_method(typed::<ServerDetails>(Exec::Call, false, Policy::Allow, info));
    reg.api_method(typed::<ServerExit>(Exec::Task, false, Policy::Deny, exit));
    Ok(())
}
