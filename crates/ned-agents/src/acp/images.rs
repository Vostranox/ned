// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Take a snapshot at attachment time. During startup the agent's capabilities may still be unknown.

use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use agent_client_protocol_schema::v1::ImageContent;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use futures_util::future::LocalBoxFuture;
use ned_base::{CancelToken, Prio, SessionId};
use ned_core::command::cancellable;
use ned_core::image::Format;
use ned_core::redisplay::modeline::RunningActivity;
use ned_core::{AsyncCx, CmdError, CmdResult, Cx, Editor, Invocation};
use ned_display::ClipError;
use ned_display::clip::MAX_IMAGE_BYTES;
use ned_platform::fs::atomic;
use rustc_hash::{FxHashMap, FxHashSet};

use super::{buffer, draft, session};
use crate::context::{self, Context};
use crate::hub;

/// Leave room for text, resources and the JSON envelope in a 64 MiB request.
const MAX_ENCODED: usize = 24 << 20;

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Attachment {
    pub(crate) ctx: Context,
    /// Indexed by position in Context::Files. A queued prompt shares the encoded bytes.
    #[serde(default, skip_serializing_if = "FxHashMap::is_empty")]
    pub(super) images: FxHashMap<usize, Arc<ImageContent>>,
}

impl From<Context> for Attachment {
    fn from(ctx: Context) -> Self {
        Self {
            ctx,
            images: FxHashMap::default(),
        }
    }
}

impl Attachment {
    pub(super) fn has_picture(&self) -> bool {
        matches!(&self.ctx, Context::Files(files) if files.iter().any(|(path, _)| picture(path)))
    }

    fn size(&self) -> usize {
        self.images.values().map(|image| image.data.len()).sum()
    }

    /// Saved clipboard attachments have one generated path and one snapshot.
    fn pasted_image(&self) -> Option<(&Path, &Arc<ImageContent>)> {
        let Context::Files(files) = &self.ctx else {
            return None;
        };
        let [(path, label)] = files.as_slice() else {
            return None;
        };
        if label.starts_with("clipboard.")
            && path.parent()?.ends_with("agent-images")
            && path.file_name()?.to_str()?.starts_with("paste-")
        {
            return Some((path, self.images.get(&0)?));
        }
        None
    }
}

pub(crate) fn picture(path: &Path) -> bool {
    matches!(
        Format::of_path(path),
        Some(Format::Png | Format::Jpeg | Format::Gif | Format::WebP)
    )
}

fn encoded(bytes: &[u8]) -> Option<ImageContent> {
    let format = Format::sniff(bytes)?;
    let mime = format!("image/{}", format.name().to_ascii_lowercase());
    Some(ImageContent::new(STANDARD.encode(bytes), mime))
}

struct Pending {
    id: SessionId,
    conn: u64,
    owner: ned_text::NodeIx,
    cancel: Rc<CancelToken>,
}

fn connection(ed: &Editor, id: SessionId) -> Result<&session::Link, CmdError> {
    session::recipient(ed, id).ok_or_else(hub::gone)
}

impl Pending {
    fn begin(ed: &mut Editor, id: SessionId, cancel: &CancelToken) -> Result<Self, CmdError> {
        let conn = connection(ed, id)?.conn;
        let b = session::buffer_of(ed, id).ok_or_else(hub::gone)?;
        let owner = draft::owner(ed.buffers.get(b).ok_or_else(hub::gone)?);
        let cancel = context::begin_attachment(ed, b, cancel)?;
        Ok(Self {
            id,
            conn,
            owner,
            cancel,
        })
    }

    fn remaining(&self, ed: &Editor) -> Result<usize, CmdError> {
        self.cancel.check()?;
        if connection(ed, self.id)?.conn != self.conn {
            return Err(CmdError::Cancelled);
        }
        let b = session::buffer_of(ed, self.id).ok_or_else(hub::gone)?;
        let buf = ed.buffers.get(b).ok_or_else(hub::gone)?;
        if draft::owner(buf) != self.owner
            && draft::prompt(buf)
                .and_then(|p| p.walk.as_ref())
                .is_none_or(|w| w.origin != self.owner)
        {
            return Err(CmdError::Cancelled);
        }
        let already: usize = draft::attachments(buf, self.owner)
            .iter()
            .map(Attachment::size)
            .sum();
        Ok(MAX_ENCODED.saturating_sub(already))
    }

    fn finish(&self, cx: &mut Cx<'_>, attachment: Attachment) -> CmdResult {
        let b = session::buffer_of(cx.editor(), self.id).ok_or_else(hub::gone)?;
        let buf = cx.editor().buffers.get_mut(b).ok_or_else(hub::gone)?;
        if draft::owner(buf) == self.owner {
            context::attach(cx, self.id, attachment);
        } else {
            draft::attach_to(buf, self.owner, attachment);
            ned_core::session::record::changed(cx);
        }
        Ok(())
    }
}

/// Returns whether a link warning has already been shown for this attachment.
pub(crate) async fn attach(
    core: &AsyncCx,
    id: SessionId,
    ctx: Context,
    cancel: &CancelToken,
) -> Result<bool, CmdError> {
    let mut attachment = Attachment::from(ctx);
    cancel.check()?;
    if !attachment.has_picture() {
        return core.update(|cx| {
            connection(cx.editor(), id)?;
            context::attach(cx, id, attachment);
            Ok(false)
        })?;
    }
    let pending = core.update(|cx| Pending::begin(cx.editor(), id, cancel))??;
    // Keep the paths intact until initialization tells us whether to embed pictures.
    let changes = core.update(|cx| hub::changes(cx.editor()))?;
    let _interrupt = core.keep_interruptible(&pending.cancel);
    let accepts = loop {
        let changed = changes.notified();
        let supports = core.read(|r| {
            connection(r.editor(), id).map(|link| {
                link.started
                    .as_ref()
                    .map(|s| s.capabilities.prompt_capabilities.image)
            })
        })??;
        if let Some(accepts) = supports {
            break accepts;
        }
        cancellable(&pending.cancel, changed).await?;
    };
    let mut unreadable = FxHashSet::default();
    if accepts {
        read_files(core, &pending, &mut attachment, &mut unreadable).await?;
    }
    core.update(|cx| {
        let remaining = pending.remaining(cx.editor())?;
        if attachment.size() > remaining {
            attachment.images.clear();
        }
        let mut warnings = Vec::new();
        if accepts && let Context::Files(files) = &attachment.ctx {
            for (i, (path, rel)) in files.iter().enumerate() {
                if picture(path) && !attachment.images.contains_key(&i) {
                    let reason = if unreadable.contains(&i) {
                        "could not be read as a picture"
                    } else {
                        "is too large"
                    };
                    warnings.push(format!("{} {reason}: the agent gets a link", buffer::shown(rel)));
                }
            }
        }
        pending.finish(cx, attachment)?;
        let warned = !warnings.is_empty();
        for message in warnings {
            cx.editor().message_literal(message);
        }
        Ok(warned)
    })?
}

fn read_limit(remaining: usize, in_batch: usize) -> usize {
    // Each group of up to three bytes needs four bytes of padded Base64.
    MAX_IMAGE_BYTES.min(remaining.saturating_sub(in_batch) / 4 * 3)
}

async fn read_files(
    core: &AsyncCx,
    pending: &Pending,
    attachment: &mut Attachment,
    unreadable: &mut FxHashSet<usize>,
) -> CmdResult {
    let Context::Files(files) = &attachment.ctx else {
        return Ok(());
    };
    let cancel = pending.cancel.as_ref();
    let _activity = RunningActivity::begin_for(core, "agents", "Attaching pictures".into(), Some(cancel))?;
    let vfs = &core.services().vfs;
    let allowance = || core.read(|r| pending.remaining(r.editor()))?;
    let mut stats = Vec::new().into_iter();
    let mut used = 0;
    for (index, (path, _)) in files.iter().enumerate() {
        if !picture(path) {
            continue;
        }
        let mut limit = read_limit(allowance()?, used);
        // Check sizes in groups to avoid a remote round trip per picture.
        if (1..MAX_IMAGE_BYTES).contains(&limit) && stats.len() == 0 {
            let paths = files[index..]
                .iter()
                .filter(|(p, _)| picture(p))
                .take(128)
                .map(|(p, _)| p.clone())
                .collect();
            stats = cancellable(cancel, vfs.stat_many(paths)).await?.into_iter();
            limit = read_limit(allowance()?, used);
        }
        if limit == 0 {
            break;
        }
        if stats.next().flatten().is_some_and(|stat| stat.len > limit as u64) {
            continue;
        }
        let bytes = match cancellable(cancel, vfs.read_max(path, limit as u64)).await? {
            Ok(bytes) => bytes,
            Err(err) => {
                if err.kind() != io::ErrorKind::FileTooLarge {
                    unreadable.insert(index);
                }
                continue;
            }
        };
        let image = core
            .services()
            .cpu
            .run(Prio::Interactive, cancel.clone(), move |_| encoded(&bytes))
            .await?;
        let Some(image) = image else {
            unreadable.insert(index);
            continue;
        };
        if used + image.data.len() <= allowance()? {
            used += image.data.len();
            attachment.images.insert(index, Arc::new(image));
        }
    }
    Ok(())
}

/// The conversation owns pasted files even after a prompt goes out as a link.
struct PastedFile {
    path: PathBuf,
    rt: tokio::runtime::Handle,
}

impl PastedFile {
    fn write(dir: &Path, bytes: &[u8], rt: tokio::runtime::Handle) -> io::Result<Self> {
        if bytes.len() > MAX_IMAGE_BYTES {
            return Err(io::Error::other("pasted picture too large"));
        }
        let format = Format::sniff(bytes).ok_or_else(|| io::Error::other("unsupported picture format"))?;
        let ext = format.name().to_ascii_lowercase();
        let name = format!("paste-{}.{ext}", crate::claude::lockfile::token()?);
        let path = dir.join(name);
        ned_platform::dirs::check_access(dir).map_err(io::Error::other)?;
        ned_platform::ipc::prepare_private_dir(dir)?;
        atomic::write_new(&path, bytes, 0o600)?;
        Ok(Self { path, rt })
    }
}

impl Drop for PastedFile {
    fn drop(&mut self) {
        let path = std::mem::take(&mut self.path);
        drop(self.rt.spawn_blocking(move || {
            let _ = ned_platform::fs::ops::remove_file(&path);
        }));
    }
}

/// A restored draft still has the image snapshot, but its old buffer owned the file.
/// Recreate only clipboard links, and never write to a path taken from a session.
pub(super) async fn restore_links(core: &AsyncCx, id: SessionId, cancel: &CancelToken) -> CmdResult {
    let (dir, missing) = core
        .read(|r| {
            let ed = r.editor();
            let b = session::buffer_of(ed, id)?;
            let buf = ed.buffers.get(b)?;
            let owned = buf.ext.get::<Vec<PastedFile>>().map_or(&[][..], Vec::as_slice);
            let next = super::checkpoint::pending(ed, id)?;
            let mut missing = Vec::new();
            for (index, attachment) in next.attached.iter().enumerate() {
                if let Some((path, image)) = attachment.pasted_image()
                    && !owned.iter().any(|file| file.path == path)
                {
                    missing.push((index, Arc::clone(image)));
                }
            }
            Some((ed.state_dir().map(|dir| dir.join("agent-images")), missing))
        })?
        .ok_or_else(hub::gone)?;
    if missing.is_empty() {
        return Ok(());
    }
    let dir = dir.ok_or_else(|| CmdError::user("No state directory for the pasted picture"))?;
    let rt = core.services().rt.clone();
    let files = core
        .services()
        .cpu
        .run(Prio::Io, cancel.clone(), move |_| {
            let mut files = Vec::new();
            for (index, image) in missing {
                if image.data.len() > MAX_IMAGE_BYTES.div_ceil(3) * 4 {
                    return Err(io::Error::other("pasted picture too large"));
                }
                let bytes = STANDARD.decode(&image.data).map_err(io::Error::other)?;
                files.push((index, PastedFile::write(&dir, &bytes, rt.clone())?));
            }
            Ok(files)
        })
        .await?
        .map_err(|e| CmdError::UserLiteral(format!("Cannot restore pasted picture: {e}").into()))?;
    core.update(|cx| {
        cancel.check()?;
        let ed = cx.editor();
        let b = session::buffer_of(ed, id).ok_or_else(hub::gone)?;
        let next = super::checkpoint::pending_mut(ed, id, cancel).ok_or_else(hub::gone)?;
        for (index, file) in &files {
            if let Context::Files(paths) = &mut next.attached[*index].ctx {
                paths[0].0.clone_from(&file.path);
            }
        }
        let buf = ed.buffers.get_mut(b).ok_or_else(hub::gone)?;
        buf.ext
            .get_or_default::<Vec<PastedFile>>()
            .extend(files.into_iter().map(|(_, file)| file));
        Ok(())
    })?
}

pub(super) fn paste(cx: &mut Cx<'_>, inv: &Invocation) -> LocalBoxFuture<'static, Result<bool, CmdError>> {
    let ed = cx.editor();
    let pending = hub::session_in(ed, inv.buffer)
        .ok_or_else(hub::gone)
        .and_then(|id| Pending::begin(ed, id, &inv.cancel));
    let (core, inv) = (cx.core(), inv.clone());
    Box::pin(async move { paste_image(core, inv, pending?).await })
}

async fn paste_image(core: AsyncCx, inv: Invocation, pending: Pending) -> Result<bool, CmdError> {
    pending.cancel.check()?;
    let (dir, client) = core.update(|cx| {
        let ed = cx.editor();
        ned_core::kill::destination(ed, &inv)?;
        let start = buffer::prompt_start(ed, inv.buffer).ok_or_else(hub::gone)?;
        if ed.views[inv.view].sels.primary().head < start {
            return Err(CmdError::user("Paste a picture in the prompt"));
        }
        let dir = ed.state_dir().map(|d| d.join("agent-images"));
        Ok::<_, CmdError>((dir, cx.clipboard()))
    })??;
    let _activity =
        RunningActivity::begin_for(&core, "agents", "Pasting a picture".into(), Some(&inv.cancel))?;
    let bytes = match cancellable(&pending.cancel, client.read_image()).await? {
        Ok(bytes) => bytes,
        Err(ClipError::Empty | ClipError::Unavailable) => return Ok(false),
        Err(err) => return Err(CmdError::UserLiteral(err.to_string().into())),
    };
    let dir = dir.ok_or_else(|| CmdError::user("No state directory for the pasted picture"))?;
    if bytes.len() > MAX_IMAGE_BYTES {
        return Err(CmdError::user("The pasted picture is larger than 8 MiB"));
    }
    let rt = core.services().rt.clone();
    let saved = core
        .services()
        .cpu
        .run(Prio::Io, (*pending.cancel).clone(), move |_| {
            let image = encoded(&bytes).ok_or_else(|| io::Error::other("unsupported picture format"))?;
            let ext = image.mime_type.trim_start_matches("image/");
            let file = PastedFile::write(&dir, &bytes, rt)?;
            let mut attachment = Attachment::from(Context::Files(vec![(
                file.path.clone(),
                format!("clipboard.{ext}"),
            )]));
            attachment.images.insert(0, Arc::new(image));
            Ok::<_, io::Error>((file, attachment))
        })
        .await?;
    let (file, attachment) =
        saved.map_err(|e| CmdError::UserLiteral(format!("Cannot paste picture: {e}").into()))?;
    core.update(|cx| {
        let ed = cx.editor();
        ned_core::kill::destination(ed, &inv)?;
        if attachment.size() > pending.remaining(ed)? {
            return Err(CmdError::user("Too many image bytes for one prompt"));
        }
        let buffer = ed.buffers.get_mut(inv.buffer).ok_or_else(hub::gone)?;
        buffer.ext.get_or_default::<Vec<PastedFile>>().push(file);
        pending.finish(cx, attachment)?;
        Ok(true)
    })?
}

#[test]
fn picture_reads_fit_the_remaining_base64_budget() {
    let used = STANDARD.encode(b"GIF89a!").len();
    assert_eq!(read_limit(MAX_ENCODED, used), MAX_IMAGE_BYTES);
    assert_eq!(read_limit(20, used), 6);
    assert_eq!(read_limit(12, used), 0);
    assert_eq!(read_limit(8, used), 0);
}
