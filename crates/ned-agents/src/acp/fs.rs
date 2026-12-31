// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Reads prefer unsaved buffer text. Writes are proposals and require review before reaching disk.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use agent_client_protocol_schema::v1::{
    ReadTextFileRequest, ReadTextFileResponse, WriteTextFileRequest, WriteTextFileResponse,
};
use ned_api::methods::buffer::{MAX_READ, excluded, hidden};
use ned_api::methods::{failure, gone, reach};
use ned_base::{BufferId, CallerId, CancelToken, CpuPool, ErrorKind, Prio, SessionId};
use ned_core::api_registry::ApiViews;
use ned_core::edit::open_tx::Origin;
use ned_core::files::{encoding, visit};
use ned_core::proposal::{Proposal, ProposalChange, ProposalOutcome, ProposalTarget};
use ned_core::runtime::CoreSender;
use ned_core::{AsyncCx, CmdError, Cx, Editor};
use ned_display::BufferSnap;
use ned_platform::fs::Vfs;
use ned_rpc::RpcError;
use ned_text::Text;

use super::{buffer, session, status};
use crate::hub;
use crate::review::proposal::ide_review;

const RESOURCE_NOT_FOUND: i64 = -32002;

/// Even a request for one line can require reading the whole file.
const MAX_FILE: u64 = 64 << 20;

pub(crate) struct Review {
    pub(crate) number: u64,
    pub(crate) name: String,
    pub(crate) buffer: BufferId,
    over: Option<CancelToken>,
}

pub(crate) struct Files {
    core: CoreSender,
    cpu: CpuPool,
    vfs: Arc<dyn Vfs>,
    views: Option<ApiViews>,
    root: PathBuf,
    session: SessionId,
    conn: u64,
}

impl Files {
    pub(crate) fn new(cx: &mut Cx<'_>, id: SessionId, conn: u64, root: PathBuf) -> Self {
        let views = cx.editor().ext.get::<ApiViews>().cloned();
        let services = cx.services();
        Self {
            core: services.core.clone(),
            cpu: services.cpu.clone(),
            vfs: Arc::clone(&services.vfs),
            views,
            root,
            session: id,
            conn,
        }
    }

    pub(crate) async fn read(
        self: Arc<Self>,
        request: ReadTextFileRequest,
    ) -> Result<ReadTextFileResponse, RpcError> {
        let place = self.locate(&request.path).await?;
        let (line, limit) = (request.line, request.limit);
        let text = match self.visiting(&place).await? {
            Some(snap) if snap.modified || snap.file_meta.is_some() => {
                self.on_pool(move || text_lines(&snap.text, line, limit))
                    .await??
            }
            _ if !place.exists => {
                let why = format!("{} does not exist", request.path.display());
                return Err(RpcError::with_code(RESOURCE_NOT_FOUND, ErrorKind::NotFound, why));
            }
            visiting => {
                let shown = request.path.display().to_string();
                let form = match visiting {
                    // Only a marked visit needs the explicit-reopen choice if the mark disappears.
                    Some(snap) if snap.meta.bom => Some(
                        self.core
                            .call("acp.read", move |cx| {
                                let ed = cx.editor();
                                ed.flush(snap.id);
                                Some(ed.buffers.get(snap.id)?.form())
                            })
                            .await
                            .map_err(gone)?
                            .ok_or_else(RpcError::cancelled)?,
                    ),
                    Some(snap) => Some(snap.meta.into()),
                    None => None,
                };
                let read = self.vfs.read_max(&place.real, MAX_FILE).await;
                let bytes = read.map_err(|err| cannot("read", &request.path, &err))?;
                self.on_pool(move || {
                    if let Some(form) = form {
                        let (text, _) = encoding::decode_again(&bytes, form).map_err(|e| failure(&e))?;
                        return text_lines(&text, line, limit);
                    }
                    let text = std::str::from_utf8(&bytes).map_err(|_| {
                        RpcError::new(ErrorKind::InvalidArgument, format!("{shown} is not UTF-8 text"))
                    })?;
                    lines(text, line, limit).map(str::to_owned)
                })
                .await??
            }
        };
        Ok(ReadTextFileResponse::new(text))
    }

    pub(crate) async fn write(
        self: Arc<Self>,
        request: WriteTextFileRequest,
        over: CancelToken,
    ) -> Result<WriteTextFileResponse, RpcError> {
        let place = self.locate(&request.path).await?;
        if over.is_cancelled() {
            return Err(RpcError::cancelled());
        }
        let content = request.content;
        let text = self.on_pool(move || Text::from(content.as_str())).await?;
        let (id, conn) = (self.session, self.conn);
        let reviewed = self.core.spawn_call(Origin::Agent(id), move |core| {
            Box::pin(review(core, id, conn, place.real, text, over))
        });
        reviewed.await.map_err(gone)??;
        Ok(WriteTextFileResponse::new())
    }

    async fn on_pool<R: Send + 'static>(
        &self,
        f: impl FnOnce() -> R + Send + 'static,
    ) -> Result<R, RpcError> {
        let run = self.cpu.run(Prio::Io, CancelToken::detached(), move |_| f());
        run.await.map_err(|_| RpcError::cancelled())
    }

    /// Hard links can refer to an unsaved buffer under a different name. Verify file identity.
    async fn visiting(&self, place: &Place) -> Result<Option<Arc<BufferSnap>>, RpcError> {
        let Some(views) = &self.views else {
            return Ok(None);
        };
        let view = views.latest();
        let named = view.buffers.entries.iter().find(|snap| {
            let names = |path: &Path| path == place.asked || path == place.real;
            snap.path.as_deref().is_some_and(names) || snap.canonical.as_deref().is_some_and(names)
        });
        let snap = if let Some(snap) = named {
            Arc::clone(snap)
        } else {
            if !place.exists || !view.buffers.entries.iter().any(|snap| snap.path.is_some()) {
                return Ok(None);
            }
            let path = place.real.clone();
            let stat = self
                .vfs
                .stat(&path)
                .await
                .map_err(|err| cannot("read", &path, &err))?;
            let id = self
                .core
                .spawn_call(Origin::Agent(self.session), move |core| {
                    Box::pin(async move {
                        visit::showing(&core, &path, Some(&stat), &CancelToken::detached()).await
                    })
                })
                .await
                .map_err(gone)?
                .map_err(|err| failure(&err))?;
            let Some(id) = id else {
                return Ok(None);
            };
            views
                .latest()
                .buffers
                .get(id)
                .cloned()
                .ok_or_else(RpcError::cancelled)?
        };
        if hidden(&snap).is_some() {
            return Err(refused(&place.asked, "is excluded from agents' context"));
        }
        Ok(Some(snap))
    }

    /// A symlink must neither escape the session root nor bypass exclusions on either name.
    async fn locate(&self, path: &Path) -> Result<Place, RpcError> {
        if !path.is_absolute() {
            return Err(RpcError::invalid_params(format!(
                "{} is not an absolute path",
                path.display()
            )));
        }
        let asked = ned_platform::path::into_shown(path.to_path_buf());
        let root = self.vfs.canonicalize(&self.root).await;
        let root = root.map_err(|err| cannot("open", &self.root, &err))?;
        let (real, exists) = self.real(&asked).await?;
        if !real.starts_with(&root) {
            return Err(refused(&asked, &format!("is outside {}", root.display())));
        }
        if excluded(&asked) || excluded(&real) {
            return Err(refused(&asked, "is excluded from agents' context"));
        }
        Ok(Place { asked, real, exists })
    }

    /// For a new file, resolve the nearest existing parent before checking the session root.
    async fn real(&self, path: &Path) -> Result<(PathBuf, bool), RpcError> {
        let mut missing = Vec::new();
        let mut at = path;
        loop {
            match self.vfs.canonicalize(at).await {
                Ok(real) => {
                    let exists = missing.is_empty();
                    return Ok((
                        missing.iter().rev().fold(real, |dir, name| dir.join(name)),
                        exists,
                    ));
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(cannot("open", path, &err)),
            }
            // A dangling symlink could redirect the write outside the checked path.
            if self.vfs.lstat(at).await.is_ok() {
                return Err(refused(path, "is a link to a file that does not exist"));
            }
            let (Some(name), Some(parent)) = (at.file_name(), at.parent()) else {
                return Err(refused(path, "does not name a file"));
            };
            missing.push(name);
            at = parent;
        }
    }
}

struct Place {
    asked: PathBuf,
    real: PathBuf,
    exists: bool,
}

fn refused(path: &Path, why: &str) -> RpcError {
    RpcError::new(ErrorKind::PermissionDenied, format!("{} {why}", path.display()))
}

fn cannot(what: &str, path: &Path, err: &std::io::Error) -> RpcError {
    RpcError::new(
        ErrorKind::of_io(err),
        format!("cannot {what} {}: {err}", path.display()),
    )
}

fn text_lines(text: &Text, line: Option<u32>, limit: Option<u32>) -> Result<String, RpcError> {
    lines(&text.slice(0..text.len()).to_cow(), line, limit).map(str::to_owned)
}

/// ACP counts lines from one and includes their terminators.
fn lines(text: &str, line: Option<u32>, limit: Option<u32>) -> Result<&str, RpcError> {
    let next = |at: usize| text[at..].find('\n').map_or(text.len(), |end| at + end + 1);
    let mut start = 0;
    for _ in 1..line.unwrap_or(1) {
        start = next(start);
        if start == text.len() {
            return Err(RpcError::invalid_params(format!(
                "the file has {} lines",
                text.lines().count()
            )));
        }
    }
    let end = match limit {
        None => text.len(),
        Some(limit) => {
            let mut end = start;
            for _ in 0..limit {
                if end == text.len() {
                    break;
                }
                end = next(end);
            }
            end
        }
    };
    if end - start > MAX_READ {
        return Err(RpcError::new(
            ErrorKind::TooLarge,
            format!("a read returns at most {MAX_READ} bytes; read fewer lines"),
        ));
    }
    Ok(&text[start..end])
}

async fn review(
    core: AsyncCx,
    id: SessionId,
    conn: u64,
    path: PathBuf,
    text: Text,
    over: CancelToken,
) -> Result<(), RpcError> {
    if over.is_cancelled() {
        return Err(RpcError::cancelled());
    }
    let caller = core
        .read(|r| caller(r.editor(), id, conn))
        .map_err(|err| failure(&err))??;
    let dir = reach::work_dir(&core, Some(id))?;
    let withheld = reach::withheld(&core, dir, &path).await;
    let proposal = Proposal {
        caller,
        target: ProposalTarget::Path(path),
        change: ProposalChange::Text(text),
        reason: Arc::from("fs/write_text_file"),
        writes: true,
        withheld,
    };
    let result = ide_review(&core, proposal, Some(id), over.clone())
        .await
        .map_err(|err| {
            if over.is_cancelled() {
                return RpcError::cancelled();
            }
            let _ = core.update(|cx| cx.editor().report_error("review", &err));
            failure(&err)
        })?;
    match (result.outcome, result.bytes) {
        (ProposalOutcome::Rejected, _) if over.is_cancelled() => Err(RpcError::cancelled()),
        (ProposalOutcome::Rejected, _) => Err(RpcError::new(
            ErrorKind::UserRejected,
            "the user rejected the write",
        )),
        (ProposalOutcome::Edited(_), Some(_)) => Err(RpcError::new(
            ErrorKind::UserRejected,
            "the user changed this edit: the file differs from what you sent, read it again",
        )),
        (ProposalOutcome::Accepted, Some(_)) => Ok(()),
        (_, None) => Err(RpcError::new(
            ErrorKind::Conflict,
            "the edit was applied only to the buffer and was not saved",
        )),
    }
}

fn caller(ed: &Editor, id: SessionId, conn: u64) -> Result<CallerId, RpcError> {
    let link = session::recipient(ed, id).filter(|link| link.conn == conn);
    let link = link.ok_or_else(RpcError::cancelled)?;
    if link.turn.as_ref().is_none_or(|turn| turn.cancelled) {
        return Err(RpcError::cancelled());
    }
    link.identity
        .as_ref()
        .map(|identity| identity.caller.id())
        .ok_or_else(|| RpcError::internal("ned's API is off, and with it reviews"))
}

/// Proposals from the agent's MCP server and native writes wait in the same session.
pub(crate) fn opened(
    cx: &mut Cx<'_>,
    id: SessionId,
    buf: BufferId,
    name: &str,
    over: Option<CancelToken>,
) -> Result<(), CmdError> {
    if over.as_ref().is_some_and(CancelToken::is_cancelled) || hub::was_killed(cx.editor(), id) {
        return Err(CmdError::Cancelled);
    }
    let Some(link) = hub::acp_link(cx.editor(), id) else {
        return Ok(());
    };
    if link.phase == session::Phase::Ended || link.turn.as_ref().is_none_or(|turn| turn.cancelled) {
        return Err(CmdError::Cancelled);
    }
    let number = link.number();
    link.reviews.push(Review {
        number,
        name: buffer::first_line(name),
        buffer: buf,
        over,
    });
    session::report_turn(cx, id);
    status::refresh(cx, id);
    Ok(())
}

/// Only removing the head promotes another proposal.
pub(crate) fn closed(cx: &mut Cx<'_>, id: SessionId, buf: BufferId) -> Option<BufferId> {
    let link = hub::acp_link(cx.editor(), id)?;
    let index = link.reviews.iter().position(|review| review.buffer == buf)?;
    link.reviews.remove(index);
    let next = link
        .reviews
        .first()
        .filter(|_| index == 0)
        .map(|review| review.buffer);
    session::report_turn(cx, id);
    status::refresh(cx, id);
    next
}

pub(crate) fn withdraw_all(ed: &mut Editor, id: SessionId) {
    if let Some(link) = hub::acp_link(ed, id) {
        let reviews = std::mem::take(&mut link.reviews);
        withdraw(ed, reviews);
    }
}

pub(super) fn withdraw(ed: &mut Editor, reviews: Vec<Review>) {
    for review in reviews {
        if let Some(over) = review.over {
            over.cancel();
        }
        ed.kill_buffer(review.buffer);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_read_takes_its_lines_from_the_first_on_with_their_line_ends() {
        let text = "one\ntwo\r\nthree";
        let read = |line, limit| lines(text, line, limit).unwrap();
        assert_eq!(read(None, None), text);
        assert_eq!(read(Some(2), Some(1)), "two\r\n");
        assert_eq!(read(Some(2), None), "two\r\nthree");
        assert_eq!(read(None, Some(9)), text);
        assert_eq!(read(Some(3), Some(0)), "");
        assert_eq!(read(Some(0), Some(1)), "one\n");
        assert_eq!(lines("", None, None).unwrap(), "");
        let past = lines("one\n", Some(2), None).unwrap_err();
        assert!(past.message.contains("the file has 1 lines"), "{}", past.message);
    }

    #[test]
    fn a_read_of_too_much_asks_for_fewer_lines() {
        let line = "x".repeat(MAX_READ / 2);
        let text = format!("{line}\n{line}\n{line}\n");
        let error = lines(&text, None, None).unwrap_err();
        assert!(error.message.contains("read fewer lines"), "{}", error.message);
        assert_eq!(lines(&text, Some(2), Some(1)).unwrap().len(), line.len() + 1);
    }
}
