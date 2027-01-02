// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Listings and pickers share preview providers. The last pane to stop waiting cancels the read.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use futures_util::future::BoxFuture;
use ned_base::{CancelToken, ErrorKind, Prio};
use ned_complete::preview::{self, Kind, MAX_BYTES, Made, Provider, Request, Shown, TRUNCATED};
use ned_core::files::visit;
use ned_core::list::{self, Visit};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{AsyncCx, CmdError};
use ned_proc::{
    Capture, ChildContext, Collector, JobError, JobHandle, JobIo, JobSpec, KillPolicy, Observer,
    OutputStream, Owner, Session,
};

/// If the dimensions lie beyond this prefix, show just the format.
const IMAGE_HEAD: u64 = 64 * 1024;

const ERROR_BYTES: usize = 4096;

pub(crate) async fn visit_file(core: &AsyncCx, path: PathBuf, how: Visit) -> Result<(), CmdError> {
    // Fall back to a file visit for missing tools and unreadable archives. Propagate cancellation.
    if let Some(listed) = crate::archive::visit(core, &path, how).await {
        return listed;
    }
    let cancel = core
        .invocation()
        .map_or_else(CancelToken::detached, |inv| inv.cancel.clone());
    if how == Visit::Here {
        let view = core
            .read(|r| list::target::selected_window(r.editor()))?
            .ok_or_else(|| CmdError::user("No window to show it in"))?;
        return visit::find(core, view, &path, &cancel).await.map(drop);
    }
    let buffer = visit::find_noselect(core, &path, &cancel).await?;
    core.update(|cx| list::target::show(cx, buffer, how).map(drop))?
}

ned_core::declare_options! {
    /// The `bsdtar` program for archive previews and formats such as 7z and RAR. Previews use
    /// `PROGRAM -tf FILE`. Browsing and extraction also need the listing and extraction options
    /// of `bsdtar`. Supply a path (`~` is your home directory) or a name to look up in `PATH`
    /// (`env.path_prepend` included). An empty value uses `bsdtar`.
    pub ARCHIVE_PROGRAM: Arc<str> = "dir.archive_program", default Arc::from("bsdtar"), scopes GLOBAL,
        example Arc::from("/usr/local/bin/bsdtar"), apply ned_core::exec::program_applier("bsdtar");
    /// The program that shows a PDF's first page in previews (`pdftotext`). A path (`~` is your home
    /// directory), or a name looked up in `PATH`, run as `PROGRAM -q -f 1 -l 1 -layout FILE -`; `pdftotext`
    /// when empty. A change applies to the previews made from then on.
    pub PDF_PROGRAM: Arc<str> = "dir.pdf_program", default Arc::from("pdftotext"), scopes GLOBAL,
        example Arc::from("/opt/poppler/bin/pdftotext"), apply ned_core::exec::program_applier("pdftotext");
}

/// Stop at [`MAX_BYTES`] to avoid decompressing the entire archive. Truncation is not a job failure.
async fn run(req: &Request, program: &str, args: Vec<OsString>, missing: &str) -> Made {
    let io = JobIo::Pipes {
        stdin: false,
        stdout: Capture::Collect { limit: MAX_BYTES },
        stderr: Capture::Collect { limit: ERROR_BYTES },
    };
    let executable = req.jobs.program(OsStr::new(program));
    let resolved = executable.to_string_lossy().into_owned();
    let spec = JobSpec {
        program: executable,
        args,
        cwd: req.path.parent().map(Path::to_path_buf).unwrap_or_default(),
        context: ChildContext::Job,
        extra_env: Vec::new(),
        io,
        input: None,
        label: format!("preview {}", req.path.display()),
        session: Session::Group,
        owner: Owner::Feature("dir.preview"),
        kill: KillPolicy::immediate(),
        cancel: req.cancel.clone(),
        query_on_exit: false,
    };
    let collector = Collector::new(&io);
    let full = Arc::new(Full::default());
    let handle = req.jobs.spawn(spec, collector.observed(Full::observer(&full)));
    full.watch(&handle);
    handle.close_stdin();
    let guard = handle.terminate_on_drop();
    match handle.started().await {
        Err(JobError::Spawn {
            kind: ErrorKind::NotFound,
            ..
        }) => return Made::Message(missing.replace(program, &resolved)),
        Err(JobError::Cancelled) => return Made::Message(format!("{resolved} was cancelled")),
        Err(err) => return Made::Message(err.to_string()),
        Ok(_) => {}
    }
    let program = resolved;
    let exit = handle.exited().await;
    guard.disarm();
    if req.cancel.is_cancelled() {
        return Made::Message(format!("{program} was cancelled"));
    }
    let done = collector.finish(exit);
    let cut = full.reached();
    let failure = (!cut && !done.exit.success()).then(|| {
        let errors = String::from_utf8_lossy(&done.stderr);
        format!("{program} failed: {}", errors.trim())
    });
    if let Some(failure) = failure.as_ref().filter(|_| done.stdout.is_empty()) {
        return Made::Message(failure.clone());
    }
    let stdout = done.stdout;
    req.cpu
        .run(Prio::Interactive, req.cancel.clone(), move |_| {
            Made::Text(Shown::plain(&output_text(&stdout, cut, failure.as_deref())))
        })
        .await
        .unwrap_or_else(|_| Made::Message(format!("{program} was cancelled")))
}

/// `pdftotext` ends each page with a form feed. A damaged archive can still yield a partial listing.
fn output_text(stdout: &[u8], cut: bool, failure: Option<&str>) -> String {
    let whole = if cut {
        stdout
            .iter()
            .rposition(|b| *b == b'\n')
            .map_or(stdout, |end| &stdout[..end])
    } else {
        stdout
    };
    let mut text = String::from_utf8_lossy(whole)
        .trim_end_matches(|c: char| c == '\u{c}' || c.is_whitespace())
        .to_owned();
    if cut {
        text.push_str(TRUNCATED);
    } else if !text.is_empty() {
        text.push('\n');
    }
    if let Some(failure) = failure {
        text.push('\n');
        text.push_str(failure);
        text.push('\n');
    }
    text
}

#[derive(Default)]
struct Full {
    seen: AtomicUsize,
    job: OnceLock<JobHandle>,
}

impl Full {
    fn observer(full: &Arc<Full>) -> Observer {
        let full = Arc::clone(full);
        Box::new(move |stream, bytes| {
            if stream == OutputStream::Stdout {
                let before = full.seen.fetch_add(bytes.len(), Ordering::SeqCst);
                if before <= MAX_BYTES && before + bytes.len() > MAX_BYTES {
                    full.stop();
                }
            }
        })
    }

    /// Output may reach the limit before the job handle arrives.
    fn watch(&self, job: &JobHandle) {
        let _ = self.job.set(job.clone());
        if self.reached() {
            self.stop();
        }
    }

    fn reached(&self) -> bool {
        self.seen.load(Ordering::SeqCst) > MAX_BYTES
    }

    fn stop(&self) {
        if let Some(job) = self.job.get() {
            job.terminate();
        }
    }
}

struct ArchivePreview;

impl Provider for ArchivePreview {
    fn make(&self, req: Request) -> BoxFuture<'static, Made> {
        Box::pin(async move {
            let args = vec![OsString::from("-tf"), req.path.clone().into_os_string()];
            run(&req, "bsdtar", args, "[archive] (bsdtar is not installed)").await
        })
    }
}

struct PdfPreview;

impl Provider for PdfPreview {
    fn make(&self, req: Request) -> BoxFuture<'static, Made> {
        Box::pin(async move {
            let args = ["-q", "-f", "1", "-l", "1", "-layout"]
                .into_iter()
                .map(OsString::from)
                .chain([req.path.clone().into_os_string(), OsString::from("-")])
                .collect();
            run(&req, "pdftotext", args, "[pdf] (pdftotext is not installed)").await
        })
    }
}

struct ImagePreview;

impl Provider for ImagePreview {
    fn make(&self, req: Request) -> BoxFuture<'static, Made> {
        Box::pin(async move {
            let head = req.vfs.read_head(&req.path, IMAGE_HEAD).await;
            let (format, size) = match &head {
                Ok((bytes, _)) => image_info(bytes),
                Err(_) => (None, None),
            };
            let format = format.map_or_else(|| extension(&req.path), str::to_owned);
            let text = match size {
                Some((width, height)) => format!("[image {width}x{height} {format}]"),
                None => format!("[image {format}]"),
            };
            Made::Text(Shown::plain(&text))
        })
    }
}

struct VideoPreview;

impl Provider for VideoPreview {
    fn make(&self, req: Request) -> BoxFuture<'static, Made> {
        let text = format!("[video {}]", extension(&req.path));
        Box::pin(async move { Made::Text(Shown::plain(&text)) })
    }
}

fn extension(path: &Path) -> String {
    path.extension()
        .map(|e| e.to_string_lossy().to_ascii_uppercase())
        .unwrap_or_default()
}

fn image_info(bytes: &[u8]) -> (Option<&'static str>, Option<(u32, u32)>) {
    let be16 = |at: usize| {
        bytes
            .get(at..at + 2)
            .map(|b| u32::from(u16::from_be_bytes([b[0], b[1]])))
    };
    let le16 = |at: usize| {
        bytes
            .get(at..at + 2)
            .map(|b| u32::from(u16::from_le_bytes([b[0], b[1]])))
    };
    let be32 = |at: usize| {
        bytes
            .get(at..at + 4)
            .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    };
    let le32 = |at: usize| {
        bytes
            .get(at..at + 4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    };
    let both = |w: Option<u32>, h: Option<u32>| w.zip(h);
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return (Some("PNG"), both(be32(16), be32(20)));
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return (Some("GIF"), both(le16(6), le16(8)));
    }
    if bytes.starts_with(b"BM") {
        let height = le32(22).map(|h| i32::from_le_bytes(h.to_le_bytes()).unsigned_abs());
        return (Some("BMP"), both(le32(18), height));
    }
    if bytes.starts_with(b"\xff\xd8") {
        return (Some("JPEG"), jpeg_size(bytes, be16));
    }
    if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        return (Some("WEBP"), webp_size(bytes, le16));
    }
    (None, None)
}

/// A JPEG's size: the first start-of-frame segment's (`SOF0`…`SOF15` but `DHT`, `JPG` and `DAC`).
fn jpeg_size(bytes: &[u8], be16: impl Fn(usize) -> Option<u32>) -> Option<(u32, u32)> {
    let mut at = 2;
    while bytes.get(at) == Some(&0xff) {
        let marker = *bytes.get(at + 1)?;
        if (0xc0..=0xcf).contains(&marker) && !matches!(marker, 0xc4 | 0xc8 | 0xcc) {
            return be16(at + 7).zip(be16(at + 5));
        }
        at += 2 + usize::try_from(be16(at + 2)?).ok()?;
    }
    None
}

/// WebP stores dimensions in the first chunk (`VP8 ` for lossy, `VP8L` for lossless, `VP8X` for extended).
fn webp_size(bytes: &[u8], le16: impl Fn(usize) -> Option<u32>) -> Option<(u32, u32)> {
    let byte = |at: usize| bytes.get(at).copied().map(u32::from);
    match bytes.get(12..16)? {
        b"VP8 " => Some((le16(26)? & 0x3fff, le16(28)? & 0x3fff)),
        b"VP8L" => {
            let (b0, b1, b2, b3) = (byte(21)?, byte(22)?, byte(23)?, byte(24)?);
            Some((
                1 + (b0 | (b1 & 0x3f) << 8),
                1 + (b1 >> 6 | b2 << 2 | (b3 & 0x0f) << 10),
            ))
        }
        b"VP8X" => {
            let u24 = |at: usize| Some(byte(at)? | byte(at + 1)? << 8 | byte(at + 2)? << 16);
            Some((1 + u24(24)?, 1 + u24(27)?))
        }
        _ => None,
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    preview::register(reg, Kind::Archive, Arc::new(ArchivePreview));
    preview::register(reg, Kind::Pdf, Arc::new(PdfPreview));
    preview::register(reg, Kind::Image, Arc::new(ImagePreview));
    preview::register(reg, Kind::Video, Arc::new(VideoPreview));
    Ok(())
}
