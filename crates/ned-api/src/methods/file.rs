// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! `file.open` never takes focus for agents. `file.write` claims the path before writing
//! so a reload can be attributed to the caller.

use std::path::Path;
use std::sync::Arc;
use std::time::SystemTime;

use futures_util::future::BoxFuture;
use ned_api_proto::methods::{
    FileOpen, FileOpenParams, FileOpenResult, FileWrite, FileWriteParams, FileWriteResult, Method,
};
use ned_base::{BufferId, CancelToken, ErrorKind, FrameId, ViewId, WireId};
use ned_core::command::cancellable;
use ned_core::edit::open_tx::Origin;
use ned_core::edit_session::{PendingJump, show_aside};
use ned_core::files::attribution::{self, Claimant};
use ned_core::files::location::VisitPosition;
use ned_core::files::save;
use ned_core::files::visit;
use ned_core::proposal::{self, Proposal, ProposalChange, ProposalOutcome, ProposalTarget};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::TaskScope;
use ned_core::server;
use ned_core::syntax::barrier::{self, FirstFrame};
use ned_core::view::display_rule::{DisplayAction, DisplayParams, display_buffer};
use ned_core::view::ops;
use ned_core::{AsyncCx, CmdError, Cx, Editor};
use ned_platform::fs::{Bytes, Expect, SaveRequest};
use ned_platform::path::shown;
use ned_rpc::RpcError;
use ned_text::Text;

use super::editor::absolute;
use super::reach::{self, Named};
use super::{Exec, MethodCx, checked, failure, gone, prompting, refused, reviewed};
use crate::server::policy::CallerClass;
use crate::server::question::Subject;

const WINDOW_CLOSED: &str = "The window closed before the file opened";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Window {
    Same(Option<FrameId>),
    Other,
    Popup,
}

fn window_of(params: &FileOpenParams, class: CallerClass) -> Result<(Window, bool), RpcError> {
    let user = class == CallerClass::User;
    let focus = user && params.focus.unwrap_or(true);
    let frame = params
        .frame
        .map(|wire| FrameId::from_wire(wire).ok_or_else(window_closed))
        .transpose()?;
    let window = match params.window.as_deref() {
        None | Some("same") if focus => Window::Same(frame),
        None | Some("same" | "other") => Window::Other,
        Some("popup") => Window::Popup,
        Some(other) => {
            return Err(RpcError::invalid_params(format!(
                "no window {other}: same, other or popup"
            )));
        }
    };
    Ok((window, focus))
}

fn window_closed() -> RpcError {
    refused(ErrorKind::NotFound, WINDOW_CLOSED)
}

/// Refuses a `window` of a frame no frontend shows: the caller would never see the file there.
fn check_window(ed: &Editor, window: Window) -> Result<(), CmdError> {
    match window {
        Window::Same(Some(frame)) if server::frontend_of(ed, frame).is_none() => {
            Err(CmdError::failed(ErrorKind::NotFound, &WINDOW_CLOSED))
        }
        _ => Ok(()),
    }
}

fn show(cx: &mut Cx<'_>, buffer: BufferId, window: Window, focus: bool) -> Option<ViewId> {
    let (action, params) = match window {
        Window::Same(frame) => {
            let frame = frame
                .or_else(|| server::client_frame(cx).ok())
                .or_else(|| server::parked(cx.editor()))?;
            let ed = cx.editor();
            let view = server::client_window(ed, frame)?;
            let shown = ed.show_buffer(view, buffer);
            if focus {
                let _ = ops::select(ed, shown);
                server::raise_if_unfocused(ed, frame);
            }
            return Some(shown);
        }
        Window::Other => (DisplayAction::Other, DisplayParams::PLAIN),
        Window::Popup => (DisplayAction::BottomPopup, DisplayParams::POPUP),
    };
    if focus {
        let view = display_buffer(
            cx,
            buffer,
            action,
            DisplayParams {
                select: true,
                ..params
            },
        )?;
        let ed = cx.editor();
        if let Some(loc) = ops::locate(ed, view) {
            server::raise_if_unfocused(ed, loc.frame);
        }
        return Some(view);
    }
    show_aside(cx, buffer, action, params)
}

/// Cancelling a waiting client stops its load only if no other caller needs it.
async fn open_file(
    core: AsyncCx,
    path: &Path,
    (window, focus): (Window, bool),
    at: Option<VisitPosition>,
    wait: bool,
    cancel: CancelToken,
) -> Result<BufferId, CmdError> {
    if let Some(listing) = visit::dir_listing(&core, path, &cancel).await? {
        core.update(|cx| {
            check_window(cx.editor(), window)?;
            show(cx, listing, window, focus);
            Ok::<_, CmdError>(())
        })??;
        return Ok(listing);
    }
    visit::recheck_alias(&core, path, &cancel).await?;
    // Wait for highlighting only on focused opens so agents never delay redisplay.
    let (buffer, created, ticket, then, held) = core.update(|cx| {
        check_window(cx.editor(), window)?;
        let (buffer, created) = visit::visit(cx, path);
        let view = show(cx, buffer, window, focus);
        let then = PendingJump::request(cx.editor(), view, at);
        Ok::<_, CmdError>((
            buffer,
            created,
            visit::LoadTicket::of(cx.editor(), buffer),
            then,
            focus.then(|| barrier::hold_first_frame(cx)),
        ))
    })??;
    if created {
        let task = core.clone();
        core.spawn(TaskScope::Detached, "ned-api file.open", async move {
            if let Err(err) = visit::load_shared(&task, buffer).await {
                let _ = task.update(|cx| {
                    cx.editor().kill_buffer(buffer);
                    if !wait {
                        cx.editor().report_error("file.open", &err);
                    }
                });
            }
        });
    }
    if !wait {
        // The editor keeps a ticket even if the client leaves before identification.
        let task = core.clone();
        let handed = ticket.clone();
        let path = path.to_owned();
        core.spawn(TaskScope::Detached, "ned-api file position", async move {
            let loaded = handed.ready(&task, &path, created, &CancelToken::never()).await;
            let _ = finish_open(&task, then, held, loaded.ok()).await;
        });
        return ticket.wait(false, &cancel).await;
    }
    let resolved = ticket.ready(&core, path, created, &cancel).await;
    finish_open(&core, then, held, resolved.as_ref().ok().copied()).await?;
    resolved
}

/// On failure, pass `None` for the buffer to clear the jump and skip the wait for highlights.
async fn finish_open(
    core: &AsyncCx,
    jump: Option<PendingJump>,
    held: Option<FirstFrame>,
    buffer: Option<BufferId>,
) -> Result<(), CmdError> {
    if let Some(jump) = jump {
        core.update(|cx| jump.finish(cx.editor(), buffer))?;
    }
    if let Some(held) = held {
        barrier::release_first_frame(core, held, Some(buffer.into_iter().collect())).await;
    }
    Ok(())
}

fn check_open(cx: MethodCx, params: &mut FileOpenParams) -> BoxFuture<'_, Result<Option<Subject>, RpcError>> {
    Box::pin(async move {
        let path = super::editor::absolute_visit(&params.path, None, params.path_location)?;
        params.path = shown(&path).into_owned();
        let located = params.path_location == Some(true);
        reach::vet(&cx, FileOpen::NAME, &mut params.path, Named::File { located }).await
    })
}

fn open(cx: MethodCx, params: FileOpenParams) -> BoxFuture<'static, Result<FileOpenResult, RpcError>> {
    Box::pin(async move {
        let path = super::editor::absolute_visit(&params.path, None, params.path_location)?;
        let window = window_of(&params, cx.caller.class)?;
        let wait = params.wait.unwrap_or(true);
        let cancel = cx.cancel.clone();
        // The task outlives the caller so a cancelled visit can close its question.
        let buffer = prompting(&cx.core, cx.caller.id, move |core| {
            Box::pin(async move {
                let (path, at) = VisitPosition::resolve(
                    &core,
                    &path,
                    params.line,
                    params.col,
                    params.path_location,
                    &cancel,
                )
                .await?;
                open_file(core, path, window, at, wait, cancel).await
            })
        })
        .await?
        .map_err(|e| failure(&e))?;
        Ok(FileOpenResult {
            buffer: buffer.to_wire(),
        })
    })
}

fn check_write(
    cx: MethodCx,
    params: &mut FileWriteParams,
) -> BoxFuture<'_, Result<Option<Subject>, RpcError>> {
    Box::pin(async move {
        params.path = shown(&absolute(&params.path, None)?).into_owned();
        reach::vet(&cx, FileWrite::NAME, &mut params.path, Named::Reviewed).await
    })
}

fn write(cx: MethodCx, params: FileWriteParams) -> BoxFuture<'static, Result<FileWriteResult, RpcError>> {
    Box::pin(async move {
        let path = absolute(&params.path, None)?;
        let caller = cx.caller.id;
        let cancel = cx.cancel.clone();
        let bytes = params.text.len() as u64;
        cx.core
            .spawn_call(Origin::Api(caller), move |core| {
                Box::pin(async move {
                    let stat = cancellable(&cancel, core.services().vfs.stat(&path)).await?.ok();
                    // Wait for any save of the same file before committing the write.
                    let turn = save::write_turn(&core, &path, stat.as_ref(), &cancel).await?;
                    save::check_text_destination(&core, &path, &cancel).await?;
                    if !cancel.commit() {
                        return Err(CmdError::Cancelled);
                    }
                    core.update(|cx| {
                        attribution::claim(cx.editor(), &path, Claimant::Api(caller), SystemTime::now());
                    })?;
                    let request = SaveRequest {
                        create_parents: true,
                        ..save::request(&core, Expect::Any)?
                    };
                    save::write_in_turn(&core, &path, turn, Bytes::from(params.text), request)
                        .await
                        .map(drop)
                        .map_err(|err| {
                            let message = format!("cannot write {}: {err}", path.display());
                            CmdError::failed(ErrorKind::of_io(&err), &message)
                        })
                })
            })
            .await
            .map_err(gone)?
            .map_err(|err| failure(&err))?;
        Ok(FileWriteResult { bytes })
    })
}

fn propose(cx: MethodCx, params: FileWriteParams) -> BoxFuture<'static, Result<FileWriteResult, RpcError>> {
    Box::pin(async move {
        let path = absolute(&params.path, None)?;
        let (caller, session) = (cx.caller.id, cx.caller.session);
        let agent = cx.caller.class == CallerClass::Agent;
        let text = cx
            .offload
            .run(params.text.len(), &cx.cancel, move || {
                Text::from(params.text.as_str())
            })
            .await
            .map_err(|_| RpcError::cancelled())?;
        cx.core
            .spawn_call(Origin::Api(caller), move |core| {
                Box::pin(async move {
                    let withheld = agent && {
                        let dir = reach::work_dir(&core, session)?;
                        reach::withheld(&core, dir, &path).await
                    };
                    let proposal = Proposal {
                        caller,
                        target: ProposalTarget::Path(path),
                        change: ProposalChange::Text(text),
                        reason: Arc::from("file.write"),
                        writes: true,
                        withheld,
                    };
                    let result = proposal::propose(&core, proposal)
                        .await
                        .map_err(|e| failure(&e))?;
                    if result.outcome == ProposalOutcome::Rejected {
                        return Err(refused(ErrorKind::UserRejected, "the user rejected the write"));
                    }
                    let bytes = result.bytes.ok_or_else(|| {
                        refused(
                            ErrorKind::Conflict,
                            "the edit was applied only to the buffer and was not saved",
                        )
                    })?;
                    Ok(FileWriteResult { bytes: bytes as u64 })
                })
            })
            .await
            .map_err(gone)?
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.api_method(checked::<FileOpen>(Exec::Task, false, open, check_open));
    reg.api_method(reviewed::<FileWrite>(
        Exec::Call,
        write,
        propose,
        Some(check_write),
    ));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ned_app::headless::{Harness, HarnessOpts};

    #[test]
    fn a_client_jump_follows_the_loading_window_and_a_newer_jump_wins() {
        for (wait, returning, supersede) in [(true, false, false), (false, true, false), (true, false, true)]
        {
            let mut h = Harness::new(HarnessOpts {
                files: vec![("lines".into(), "one\ntwo\nthree".into())],
                ..Default::default()
            })
            .unwrap();
            let path = h.path("lines");
            let b = h.update(|cx| visit::visit(cx, &path).0);
            let pop = |h: &mut Harness, command: &str| {
                h.keys("M-x").type_text(command).keys("RET").settle();
            };
            if returning {
                pop(&mut h, "window.pop_out");
            }
            let open = |h: &mut Harness, line, wait| {
                let path = path.clone();
                h.run("jump", move |core| async move {
                    open_file(
                        core,
                        &path,
                        (Window::Same(None), true),
                        Some(VisitPosition::Utf16(line, 1)),
                        wait,
                        CancelToken::never(),
                    )
                    .await
                });
            };
            open(&mut h, 2, wait);
            let from = h.update(|cx| cx.editor().view_showing(b).expect("shown"));
            pop(
                &mut h,
                if returning {
                    "window.pop_in"
                } else {
                    "window.pop_out"
                },
            );
            let to = h.update(|cx| cx.editor().view_showing(b).expect("moved"));
            assert_ne!(from, to);
            if supersede {
                open(&mut h, 1, false);
            }
            h.run("load", move |core| async move {
                visit::load_merging(&core, b, &CancelToken::never()).await
            })
            .unwrap()
            .unwrap();
            h.settle();
            assert_eq!(
                h.update(|cx| cx.editor().views[to].sels.primary().head),
                if supersede { 5 } else { 9 }
            );
        }
    }

    #[test]
    fn an_alias_handoff_returns_the_edited_buffer() {
        let mut h = Harness::new(HarnessOpts {
            files: vec![("file".into(), "disk".into())],
            ..Default::default()
        })
        .expect("harness");
        let path = h.path("file");
        let alias = h.path("alias");
        if !ned_platform::test_tools::symlink_or_skip(&path, &alias) {
            return;
        }
        let open = |h: &mut Harness, path: std::path::PathBuf, wait| {
            h.run("open", move |core| async move {
                open_file(
                    core,
                    &path,
                    (Window::Same(None), true),
                    None,
                    wait,
                    CancelToken::never(),
                )
                .await
            })
            .expect("client answered")
            .expect("file was opened")
        };
        let b = open(&mut h, path, true);
        h.update(|cx| {
            cx.edit(b)
                .expect("editable")
                .insert(4, " + edits")
                .expect("inserted")
        });
        for wait in [false, true] {
            assert_eq!(open(&mut h, alias.clone(), wait), b);
            assert_eq!(h.buffer("file"), "disk + edits");
        }
    }
}
