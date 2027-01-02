// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Picker and window previews. Show open buffers and cached previews immediately,
//! then recheck cached files off the core so the first frame never waits for a read.
//! Panes share a pending read of the same path. The read is cancelled when no pane waits for it.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::io::Read;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use futures_util::future::{BoxFuture, join_all};
use ned_base::{BufferId, CancelToken, CpuPool, DecorId, FaceId, PickerId, Prio, PromptId, UnitId, ViewId};
use ned_core::buffer::{BufferFlags, BufferKind, BufferSpec};
use ned_core::command::{Args, CmdResult, CommandDef, Handler, Invocation, StaticPlace};
use ned_core::decor::namespace;
use ned_core::edit::{Caps, Origin};
use ned_core::files::visit;
use ned_core::help::{self, HelpTarget};
use ned_core::list::index::{FileRef, LocPos, Target};
use ned_core::mode::activate::set_major_for_display;
use ned_core::prompt::annotation;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::{TaskHandle, TaskScope};
use ned_core::session::restore;
use ned_core::view::history::{self as window_history, SavedPlace, WindowHistory};
use ned_core::view::ops;
use ned_core::view::view::with_layout;
use ned_core::{AsyncCx, CmdError, Cx, Editor};
use ned_layout::{RecenterAt, Top};
use ned_platform::fs::{DirEntry, FileKind, FileType, Stat, Vfs};
use ned_proc::Jobs;
use ned_text::{DecorKind, DecorScope, Decoration, Gravity, SelectionSet, Text};

use crate::presenter::render::PREVIEW_LINE_FACE;
use crate::source::Candidate;

pub(crate) const PREVIEW_KIND: &str = "preview";

pub const DELAY: Duration = Duration::from_millis(50);

/// Skip disk reads for entries the user moves past within this delay.
pub const FOLLOW_DELAY: Duration = Duration::from_millis(20);

/// The maximum size in bytes of the file head used for a text preview, after decompression.
pub const MAX_BYTES: usize = 512 * 1024;

/// The cache can exceed this limit while every entry is on display.
pub const CACHED: usize = 8;

pub const DIR_ENTRIES: usize = 2000;

/// The most subdirectories whose entries a directory preview counts.
pub const COUNTED: usize = 256;

const COUNT_BATCH: usize = 32;

/// A NUL within this many bytes marks the file as binary.
const BINARY_PROBE: usize = 8000;

/// Read gzip input whole because cutting the compressed stream can break decoding.
const MAX_WHOLE_READ: u64 = 64 * 1024 * 1024;

/// Must match `MAX_BYTES`.
pub const TRUNCATED: &str = "\n… (first 512k)\n";

const NAMESPACE: &str = "complete.preview";

const FACES_NAMESPACE: &str = "complete.preview-faces";

pub const DIRECTORY_FACE: &str = "dir-directory";

pub const COUNT_FACE: &str = "shadow";

fn not_regular(stat: &Stat) -> String {
    let what = match stat.file_type() {
        FileType::Fifo => " (a named pipe)",
        FileType::Socket => " (a socket)",
        FileType::Char => " (a character device)",
        FileType::Block => " (a block device)",
        _ => "",
    };
    format!("Not a regular file{what}")
}

pub const REMOTE: &str = "Remote file";

const CANCELLED: &str = "The preview was cancelled";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Text,
    Directory,
    Archive,
    Pdf,
    Image,
    Video,
}

/// A lone `.gz` is compressed text.
const ARCHIVES: &[&str] = &[
    ".tar",
    ".tar.gz",
    ".tar.gzip",
    ".tgz",
    ".tar.bz2",
    ".tbz",
    ".tbz2",
    ".tar.xz",
    ".txz",
    ".tar.zst",
    ".tar.zstd",
    ".tzst",
    ".tar.lz",
    ".tar.lzma",
    ".tar.lzo",
    ".tar.lz4",
    ".tlz",
    ".pax",
    ".zip",
    ".jar",
    ".war",
    ".ear",
    ".apk",
    ".whl",
    ".xpi",
    ".7z",
    ".rar",
    ".cbr",
    ".iso",
    ".cpio",
    ".cab",
    ".deb",
    ".rpm",
    ".xar",
    ".lha",
    ".lzh",
];

/// SVG previews as source text with an optional image overlay.
const IMAGES: &[&str] = &[
    "png", "jpg", "jpeg", "jpe", "gif", "webp", "bmp", "ico", "tif", "tiff", "avif", "heic", "jxl",
];

/// Omit `.ts` because TypeScript is more common than video.
const VIDEOS: &[&str] = &[
    "mp4", "m4v", "mkv", "webm", "avi", "mov", "wmv", "flv", "mpg", "mpeg", "ogv", "3gp",
];

impl Kind {
    pub fn of(path: &Path, stat: &Stat) -> Kind {
        if stat.kind == FileKind::Dir {
            return Kind::Directory;
        }
        let Some(name) = path.file_name() else {
            return Kind::Text;
        };
        let name = name.to_string_lossy().to_ascii_lowercase();
        if ARCHIVES.iter().any(|suffix| name.ends_with(suffix)) {
            return Kind::Archive;
        }
        match name.rsplit_once('.').map(|(_, ext)| ext) {
            Some("pdf") => Kind::Pdf,
            Some(ext) if IMAGES.contains(&ext) => Kind::Image,
            Some(ext) if VIDEOS.contains(&ext) => Kind::Video,
            _ => Kind::Text,
        }
    }
}

#[derive(Clone)]
pub struct Request {
    pub path: PathBuf,
    /// Its metadata, links followed.
    pub stat: Stat,
    pub vfs: Arc<dyn Vfs>,
    pub cpu: CpuPool,
    pub jobs: Jobs,
    /// The last waiting pane cancels the read. Discarding the buffer cancels refinement.
    /// After cancellation the provider may return any result.
    pub cancel: CancelToken,
}

pub enum Made {
    Text(Shown),
    /// Show the initial text while the replacement loads. A message leaves the initial text in place.
    Then(Shown, BoxFuture<'static, Made>),
    Message(String),
}

pub struct Shown {
    pub text: Text,
    /// Byte ranges with unknown faces stay plain.
    pub faces: Vec<(Range<usize>, &'static str)>,
    /// Path used to detect the highlighting mode.
    pub mode: Option<PathBuf>,
}

impl Shown {
    pub fn plain(text: &str) -> Shown {
        Shown {
            text: Text::from(text),
            faces: Vec::new(),
            mode: None,
        }
    }
}

pub trait Provider: Send + Sync {
    /// The core awaits this future. Use `req.vfs` for reads, `req.cpu` for computation
    /// and `req.jobs` for external programs.
    fn make(&self, req: Request) -> BoxFuture<'static, Made>;
}

type Registered = Vec<(UnitId, Arc<dyn Provider>)>;

#[derive(Default)]
struct Providers(HashMap<Kind, Registered>);

/// The newest provider wins until its registration unit rolls back.
pub fn register(reg: &mut Registrar<'_>, kind: Kind, provider: Arc<dyn Provider>) {
    let unit = reg.unit();
    let ed = reg.editor();
    ed.ext
        .get_or_default::<Providers>()
        .0
        .entry(kind)
        .or_default()
        .push((unit, provider));
    ed.units.record(
        unit,
        Box::new(move |cx| {
            if let Some(list) = cx
                .editor()
                .ext
                .get_mut::<Providers>()
                .and_then(|p| p.0.get_mut(&kind))
            {
                list.retain(|(owner, _)| *owner != unit);
            }
        }),
    );
}

fn provider_for(ed: &Editor, kind: Kind) -> Option<Arc<dyn Provider>> {
    let providers = ed.ext.get::<Providers>()?;
    let newest = |k: Kind| {
        providers
            .0
            .get(&k)
            .and_then(|list| list.last())
            .map(|(_, p)| Arc::clone(p))
    };
    newest(kind).or_else(|| newest(Kind::Text))
}

pub trait Preview {
    /// Bypass the debounce for immediately available content.
    fn quick(&self, candidate: &Candidate) -> bool {
        let _ = candidate;
        false
    }

    /// Errors appear in the pane or, without one, in the echo area.
    fn show(&self, cx: &mut Cx<'_>, session: PickerId, candidate: &Candidate) -> Result<(), CmdError>;

    /// Undo preview effects such as a kill-ring insertion.
    fn clear(&self, cx: &mut Cx<'_>, session: PickerId) {
        let _ = (cx, session);
    }

    /// Use only `picker.command_previews`, without falling back to `picker.preview`.
    fn by_command(&self) -> bool {
        false
    }

    /// Follow the selection even in layouts without a preview pane.
    fn in_place(&self) -> bool {
        false
    }

    /// A live choice changes the editor itself and needs no pane.
    fn uses_pane(&self) -> bool {
        true
    }
}

pub(crate) struct LiveChoice {
    pub prompt: PromptId,
    pub preview: fn(&mut Cx<'_>, PromptId, Option<&str>) -> CmdResult,
}

impl Preview for LiveChoice {
    fn quick(&self, _: &Candidate) -> bool {
        true
    }

    fn in_place(&self) -> bool {
        true
    }

    fn uses_pane(&self) -> bool {
        false
    }

    fn show(&self, cx: &mut Cx<'_>, _: PickerId, candidate: &Candidate) -> CmdResult {
        (self.preview)(cx, self.prompt, Some(&candidate.text))
    }

    fn clear(&self, cx: &mut Cx<'_>, _: PickerId) {
        if let Err(error) = (self.preview)(cx, self.prompt, None) {
            cx.editor().report_error("choice preview", &error);
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct TargetPreview;

impl Preview for TargetPreview {
    /// For paths and directories, `schedule` also checks `known` before waiting.
    fn quick(&self, candidate: &Candidate) -> bool {
        !matches!(
            candidate.target,
            Some(
                Target::Location {
                    file: FileRef::Path(_),
                    ..
                } | Target::Dir(_)
            )
        )
    }

    fn show(&self, cx: &mut Cx<'_>, session: PickerId, candidate: &Candidate) -> Result<(), CmdError> {
        let key = PaneKey::Picker(session);
        let Some(target) = &candidate.target else {
            blank(cx, key, None);
            return Ok(());
        };
        match target {
            Target::Buffer(b) => show_buffer(cx, key, *b, &Focus::Start),
            Target::Location {
                file: FileRef::Buffer(b),
                at,
                ..
            } => show_buffer(cx, key, *b, &Focus::At(*at)),
            Target::Location {
                file: FileRef::Path(path),
                at,
                ..
            } => show_path(cx, key, path, Focus::At(*at)),
            Target::Dir(path) => show_path(cx, key, path, Focus::Start),
            Target::Commit { .. } | Target::Url(_) | Target::Help(_) | Target::Custom(_) => {
                blank(cx, key, None);
                Ok(())
            }
        }
    }

    fn clear(&self, cx: &mut Cx<'_>, session: PickerId) {
        blank(cx, PaneKey::Picker(session), None);
    }
}

/// Browsing remote files must never open a connection or trigger a password prompt.
fn show_path(cx: &mut Cx<'_>, key: PaneKey, path: &Path, focus: Focus) -> Result<(), CmdError> {
    if let Some(b) = cx.editor().buffers.visiting(path) {
        return show_buffer(cx, key, b, &focus);
    }
    if ned_platform::fs::ssh::is_remote(path) {
        blank(cx, key, Some(REMOTE));
        return Ok(());
    }
    match cached(cx.editor(), path) {
        Some(b) => {
            touch(cx.editor(), path);
            show_buffer(cx, key, b, &focus)?;
            revalidate(cx, key, path.to_path_buf(), focus);
        }
        None => load(cx, key, path.to_path_buf(), focus),
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Default)]
pub struct LinesPreview;

impl Preview for LinesPreview {
    fn quick(&self, candidate: &Candidate) -> bool {
        TargetPreview.quick(candidate)
    }

    fn show(&self, cx: &mut Cx<'_>, session: PickerId, candidate: &Candidate) -> Result<(), CmdError> {
        let Some(Target::Location {
            file,
            at,
            end: Some(end),
        }) = &candidate.target
        else {
            return TargetPreview.show(cx, session, candidate);
        };
        let (key, focus) = (PaneKey::Picker(session), Focus::Lines(*at, *end));
        match file {
            FileRef::Buffer(b) => show_buffer(cx, key, *b, &focus),
            FileRef::Path(path) => show_path(cx, key, path, focus),
        }
    }

    fn clear(&self, cx: &mut Cx<'_>, session: PickerId) {
        TargetPreview.clear(cx, session);
    }
}

/// Restore the original window state only if the window still shows the preview.
pub(crate) struct WindowPreview {
    view: ViewId,
    saved: RefCell<Option<SavedWindow>>,
}

/// The visible place and both directions of buffer history before a temporary preview.
pub struct SavedWindow {
    place: SavedPlace,
    history: WindowHistory,
}

impl SavedWindow {
    pub fn capture(ed: &mut Editor, view: ViewId) -> Option<Self> {
        Some(Self {
            place: SavedPlace::capture(ed, view)?,
            history: ed.views.get(view)?.history.clone(),
        })
    }

    pub(crate) fn detach(self, cx: &mut Cx<'_>, view: ViewId) {
        let ours = owns_window(cx.editor(), view);
        detach_with(cx, view, |ed| {
            if ours {
                self.restore(ed, view);
            }
        });
    }

    pub fn restore(self, ed: &mut Editor, view: ViewId) {
        let Some(original) = restore::live(ed, self.place.buffer) else {
            return;
        };
        // Keep the batch's end from recording the preview. A loaded placeholder has its own point.
        window_history::record(ed, view);
        ed.show_buffer(view, original);
        if original == self.place.buffer {
            let _ = self.place.restore(ed, view);
        }
        if let Some(v) = ed.views.get_mut(view) {
            v.history = self.history;
        }
    }
}

impl WindowPreview {
    pub(crate) fn new(view: ViewId) -> WindowPreview {
        WindowPreview {
            view,
            saved: RefCell::new(None),
        }
    }

    /// A window may already serve as a pane in a three-pane directory view.
    fn take_window(&self, cx: &mut Cx<'_>) -> bool {
        if self.saved.borrow().is_some() {
            return true;
        }
        let ed = cx.editor();
        let key = PaneKey::Window(self.view);
        if pane(ed, key).is_some() {
            return false;
        }
        let Some(saved) = SavedWindow::capture(ed, self.view) else {
            return false;
        };
        *self.saved.borrow_mut() = Some(saved);
        attach(cx, self.view);
        true
    }

    /// A previous location preview may have moved point in the original buffer.
    fn at_saved_point(&self, cx: &mut Cx<'_>, buffer: BufferId) {
        let saved = self.saved.borrow();
        if let Some(saved) = saved.as_ref().filter(|s| s.place.buffer == buffer)
            && cx
                .editor()
                .views
                .get(self.view)
                .is_some_and(|v| v.buffer == buffer)
        {
            let _ = saved.place.restore(cx.editor(), self.view);
        }
    }
}

impl Preview for WindowPreview {
    fn quick(&self, candidate: &Candidate) -> bool {
        TargetPreview.quick(candidate)
    }

    fn in_place(&self) -> bool {
        true
    }

    fn show(&self, cx: &mut Cx<'_>, session: PickerId, candidate: &Candidate) -> Result<(), CmdError> {
        let shows = matches!(
            candidate.target,
            Some(Target::Buffer(_) | Target::Location { .. } | Target::Dir(_))
        );
        if !shows || !self.take_window(cx) {
            self.clear(cx, session);
            return Ok(());
        }
        let key = PaneKey::Window(self.view);
        match &candidate.target {
            Some(Target::Buffer(b)) => {
                show_buffer(cx, key, *b, &Focus::Point)?;
                self.at_saved_point(cx, *b);
                Ok(())
            }
            Some(Target::Location {
                file: FileRef::Buffer(b),
                at,
                ..
            }) => show_buffer(cx, key, *b, &Focus::At(*at)),
            Some(Target::Location {
                file: FileRef::Path(path),
                at,
                ..
            }) => show_path(cx, key, path, Focus::At(*at)),
            Some(Target::Dir(path)) => show_path(cx, key, path, Focus::Start),
            _ => Ok(()),
        }
    }

    fn clear(&self, cx: &mut Cx<'_>, _session: PickerId) {
        let Some(saved) = self.saved.borrow_mut().take() else {
            return;
        };
        saved.detach(cx, self.view);
    }
}

const HELP_MODE: &str = "help-page";

#[derive(Clone, Copy, Debug)]
pub struct HelpPreview {
    /// The window the prompt was opened from: the pages read options and keys as it does.
    view: ViewId,
}

impl HelpPreview {
    pub fn new(view: ViewId) -> HelpPreview {
        HelpPreview { view }
    }
}

impl Preview for HelpPreview {
    fn show(&self, cx: &mut Cx<'_>, session: PickerId, candidate: &Candidate) -> Result<(), CmdError> {
        let key = PaneKey::Picker(session);
        match &candidate.target {
            Some(Target::Help(target)) => show_help(cx, key, target.clone(), self.view),
            _ => blank(cx, key, None),
        }
        Ok(())
    }

    fn clear(&self, cx: &mut Cx<'_>, session: PickerId) {
        blank(cx, PaneKey::Picker(session), None);
    }

    fn by_command(&self) -> bool {
        true
    }
}

/// Build help outside the update because it reads the editor through the core.
fn show_help(cx: &mut Cx<'_>, key: PaneKey, target: HelpTarget, view: ViewId) {
    let ed = cx.editor();
    ask(ed, key);
    let Some(asked) = asked_of(ed, key) else {
        return;
    };
    cx.spawn(TaskScope::Detached, "complete.preview.help", move |core| {
        Box::pin(async move {
            let wanted = |ed: &Editor| asked_of(ed, key) == Some(asked);
            if !core.read(|r| wanted(r.editor())).unwrap_or(false) {
                return;
            }
            let page = help::help_page(&core, &target, view);
            let _ = core.update(|cx| {
                if !wanted(cx.editor()) {
                    return;
                }
                match page {
                    Some(text) => {
                        let buffer = help_buffer(cx, key);
                        let cols = pane_cols(cx.editor(), key);
                        write(cx, buffer, &wrap_words(&text, cols));
                        ned_core::help_look::decorate_broken(cx, buffer, &text);
                        let _ = show_buffer(cx, key, buffer, &Focus::Start);
                    }
                    None => blank(cx, key, Some(&format!("Nothing is named {}", target.name))),
                }
            });
        })
    });
}

/// The float's width in columns minus the column between the text and the divider.
fn pane_cols(ed: &mut Editor, key: PaneKey) -> usize {
    let Some(view) = pane(ed, key).map(|p| p.view) else {
        return 0;
    };
    crate::presenter::canvas::float_of(ed, view).map_or(0, |fl| usize::from(fl.size.0).saturating_sub(1))
}

/// Floats draw no continuation lines. Wrap explicitly, ignoring hidden markup.
fn wrap_words(text: &str, cols: usize) -> String {
    if cols == 0 {
        return text.to_owned();
    }
    let hidden = ned_core::help_look::hidden(text);
    let cells = |at: usize, c: char| {
        let next = hidden.partition_point(|h| h.end <= at);
        if hidden.get(next).is_some_and(|h| h.start <= at) {
            0
        } else {
            annotation::cells(c.encode_utf8(&mut [0; 4]))
        }
    };
    wrap_lines(text, cols, cells)
}

/// Stop at the first overflow to avoid rescanning the tail of long unbroken lines.
fn wrap_lines(text: &str, cols: usize, mut cells: impl FnMut(usize, char) -> usize) -> String {
    let mut out = String::with_capacity(text.len() + text.len() / cols);
    let mut start = 0;
    for (k, line) in text.split('\n').enumerate() {
        if k > 0 {
            out.push('\n');
        }
        let (mut rest, mut at) = (line, start);
        start += line.len() + 1;
        loop {
            let mut used = 0;
            let mut end = rest.len();
            let mut blank = None;
            for (i, c) in rest.char_indices() {
                if c == ' ' {
                    blank = Some(i);
                }
                used += cells(at + i, c);
                if used > cols {
                    end = i;
                    break;
                }
            }
            if end == rest.len() {
                break;
            }
            let (taken, skipped) = match blank.filter(|&i| i > 0) {
                Some(i) => (i, 1),
                None => (end.max(rest.chars().next().map_or(0, char::len_utf8)), 0),
            };
            out.push_str(&rest[..taken]);
            out.push('\n');
            rest = &rest[taken + skipped..];
            at += taken + skipped;
        }
        out.push_str(rest);
    }
    out
}

fn help_buffer(cx: &mut Cx<'_>, key: PaneKey) -> BufferId {
    if let Some(buffer) = pane(cx.editor(), key).and_then(|p| p.help) {
        return buffer;
    }
    let ed = cx.editor();
    let mut spec = BufferSpec::new("preview: help", BufferKind::Special)
        .internal(PREVIEW_KIND)
        .with_flags(BufferFlags::READ_ONLY);
    spec.history = ned_text::undo::HistoryPolicy::None;
    let buffer = ed.create_buffer(spec);
    if let Some(mode) = ed.reg.modes.id(HELP_MODE)
        && let Err(err) = set_major_for_display(cx, buffer, mode)
    {
        tracing::debug!(target: "ned_complete", "the help preview keeps plain mode: {err}");
    }
    if let Some(p) = pane(cx.editor(), key) {
        p.help = Some(buffer);
    }
    buffer
}

#[derive(Debug, Default)]
pub(crate) struct PreviewState {
    /// Include pending previews so redrawing the same selection leaves the timer running.
    shown: Option<(Arc<str>, Option<Target>)>,
    timer: Option<TaskHandle>,
}

impl PreviewState {
    /// The selected help target stayed the same, but its binding information changed.
    pub(crate) fn invalidate(&mut self) {
        self.shown = None;
    }

    fn shows(&self, candidate: Option<&Candidate>) -> bool {
        match (&self.shown, candidate) {
            (None, None) => true,
            (Some((text, target)), Some(c)) => *text == c.text && same_target(target.as_ref(), c),
            _ => false,
        }
    }

    pub(crate) fn clear(&mut self, cx: &mut Cx<'_>, session: PickerId, preview: Option<Rc<dyn Preview>>) {
        if let Some(timer) = self.timer.take() {
            timer.cancel();
        }
        self.shown = None;
        let key = PaneKey::Picker(session);
        let had_pane = pane(cx.editor(), key).is_some();
        let preview = preview.unwrap_or_else(|| Rc::new(TargetPreview));
        if had_pane || preview.in_place() {
            preview.clear(cx, session);
        }
        if had_pane {
            close(cx.editor(), key);
            sweep(cx);
        }
    }
}

/// A keyed row can replace its preview while keeping its text. For other custom rows the text
/// alone tells them apart.
fn same_target(shown: Option<&Target>, candidate: &Candidate) -> bool {
    match (shown, candidate.target.as_ref()) {
        (None, None) => true,
        (Some(a), Some(b)) => match (a, b) {
            (
                Target::Location { file, at, end },
                Target::Location {
                    file: other_file,
                    at: other_at,
                    end: other_end,
                },
            ) => file == other_file && at == other_at && end == other_end,
            (Target::Buffer(a), Target::Buffer(b)) => a == b,
            (Target::Dir(a), Target::Dir(b)) => a == b,
            (Target::Commit { repo, oid }, Target::Commit { repo: r, oid: o }) => repo == r && oid == o,
            (Target::Url(a), Target::Url(b)) => a == b,
            (Target::Help(a), Target::Help(b)) => a == b,
            (Target::Custom(a), Target::Custom(b)) => candidate.key.is_none() || Arc::ptr_eq(a, b),
            _ => false,
        },
        _ => false,
    }
}

pub(crate) fn schedule(
    cx: &mut Cx<'_>,
    session: PickerId,
    pane: Option<(ViewId, BufferId)>,
    window: Option<&WindowPreview>,
    state: &mut PreviewState,
    preview: Option<Rc<dyn Preview>>,
    candidate: Option<&Candidate>,
) {
    if let Some((view, blank)) = pane {
        cx.editor()
            .ext
            .get_or_default::<Panes>()
            .0
            .entry(PaneKey::Picker(session))
            .or_insert_with(|| Pane::new(view, blank));
    }
    if state.shows(candidate) {
        return;
    }
    state.shown = candidate.map(|c| (Arc::clone(&c.text), c.target.clone()));
    if let Some(timer) = state.timer.take() {
        timer.cancel();
    }
    let preview: Rc<dyn Preview> = preview.unwrap_or_else(|| Rc::new(TargetPreview));
    let Some(candidate) = candidate.cloned() else {
        preview.clear(cx, session);
        return;
    };
    let key = window.map_or(PaneKey::Picker(session), |w| PaneKey::Window(w.view));
    let ed = cx.editor();
    // Invalidate old reads and metadata checks before the new selection's debounce.
    // A new location in the same file can reuse the pending read with a different focus.
    ask(ed, key);
    let same_read = pane_loading(ed, key, &candidate);
    if !same_read {
        stop_waiting(ed, key);
    }
    if same_read || preview.quick(&candidate) || known(ed, &candidate) {
        show(cx, session, &*preview, &candidate);
        return;
    }
    let deadline = cx.services().clock.now() + DELAY;
    state.timer = Some(cx.spawn(TaskScope::Detached, "complete.preview", move |core| {
        Box::pin(async move {
            core.sleep_until(deadline).await;
            let _ = core.update(|cx| show(cx, session, &*preview, &candidate));
        })
    }));
}

fn show(cx: &mut Cx<'_>, session: PickerId, preview: &dyn Preview, candidate: &Candidate) {
    if let Err(err) = preview.show(cx, session, candidate) {
        let key = PaneKey::Picker(session);
        if pane(cx.editor(), key).is_some() {
            blank(cx, key, Some(&err.to_string()));
        } else {
            cx.editor().message(err.to_string());
        }
    }
}

fn pane_loading(ed: &mut Editor, key: PaneKey, candidate: &Candidate) -> bool {
    let path = match &candidate.target {
        Some(
            Target::Location {
                file: FileRef::Path(path),
                ..
            }
            | Target::Dir(path),
        ) => path,
        _ => return false,
    };
    pane(ed, key)
        .and_then(|p| p.loading.as_ref())
        .is_some_and(|(loading, _)| loading == path)
}

fn known(ed: &Editor, candidate: &Candidate) -> bool {
    match &candidate.target {
        Some(Target::Location {
            file: FileRef::Path(path),
            ..
        }) => ed.buffers.visiting(path).is_some() || cached(ed, path).is_some(),
        Some(Target::Dir(path)) => cached(ed, path).is_some(),
        _ => false,
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub enum Focus {
    #[default]
    Start,
    /// An open buffer at its remembered selections, without highlighting a line.
    Point,
    At(LocPos),
    Lines(LocPos, LocPos),
    Entry(Arc<str>),
}

pub fn attach(cx: &mut Cx<'_>, view: ViewId) {
    let ed = cx.editor();
    let mut spec = BufferSpec::new("preview", BufferKind::Special)
        .internal(PREVIEW_KIND)
        .with_flags(BufferFlags::READ_ONLY);
    spec.history = ned_text::undo::HistoryPolicy::None;
    let blank = ed.create_buffer(spec);
    ed.show_buffer(view, blank);
    ed.ext
        .get_or_default::<Panes>()
        .0
        .insert(PaneKey::Window(view), Pane::new(view, blank));
}

/// Repeating the same path and focus leaves the timer alone. `None` clears the pane.
pub fn follow(cx: &mut Cx<'_>, view: ViewId, path: Option<&Path>, focus: Focus) {
    let key = PaneKey::Window(view);
    let Some(p) = pane(cx.editor(), key) else {
        return;
    };
    let wanted = path.map(|path| (path.to_path_buf(), focus));
    if p.wanted == wanted {
        return;
    }
    p.wanted.clone_from(&wanted);
    if let Some(timer) = p.timer.take() {
        timer.cancel();
    }
    ask(cx.editor(), key);
    let Some((path, focus)) = wanted else {
        blank(cx, key, None);
        return;
    };
    let ready = {
        let ed = cx.editor();
        ed.buffers.visiting(&path).is_some() || cached(ed, &path).is_some()
    };
    if ready {
        if let Err(err) = show_path(cx, key, &path, focus) {
            blank(cx, key, Some(&err.to_string()));
        }
        return;
    }
    stop_waiting(cx.editor(), key);
    let deadline = cx.services().clock.now() + FOLLOW_DELAY;
    let timer = cx.spawn(TaskScope::Detached, "complete.preview-follow", move |core| {
        Box::pin(async move {
            core.sleep_until(deadline).await;
            let _ = core.update(|cx| {
                let still = pane(cx.editor(), key)
                    .is_some_and(|p| p.wanted.as_ref().is_some_and(|(wanted, _)| *wanted == path));
                // Another pane may have cached the file during the delay.
                if still
                    && owns_window(cx.editor(), view)
                    && let Err(err) = show_path(cx, key, &path, focus)
                {
                    blank(cx, key, Some(&err.to_string()));
                }
            });
        })
    });
    if let Some(p) = pane(cx.editor(), key) {
        p.timer = Some(timer);
    }
}

pub(crate) fn show_at(cx: &mut Cx<'_>, view: ViewId, buffer: BufferId, at: ned_base::Pos) {
    let key = PaneKey::Window(view);
    let Some(p) = pane(cx.editor(), key) else {
        return;
    };
    p.wanted = None;
    if let Some(timer) = p.timer.take() {
        timer.cancel();
    }
    let _ = show_buffer(cx, key, buffer, &Focus::At(LocPos::Byte(at)));
}

/// Detaching leaves the window open.
pub fn detach(cx: &mut Cx<'_>, view: ViewId) {
    detach_with(cx, view, |_| ());
}

/// A side window closes if its displayed buffer is killed. Replace the preview first.
pub(crate) fn detach_with<T>(cx: &mut Cx<'_>, view: ViewId, replace: impl FnOnce(&mut Editor) -> T) -> T {
    let ed = cx.editor();
    let key = PaneKey::Window(view);
    let Some(blank) = pane(ed, key).map(|p| p.blank) else {
        return replace(ed);
    };
    close(ed, key);
    let result = replace(ed);
    ed.kill_buffer(blank);
    sweep(cx);
    result
}

pub fn reading(ed: &Editor) -> Vec<PathBuf> {
    ed.ext
        .get::<Reading>()
        .map(|r| r.paths.keys().cloned().collect())
        .unwrap_or_default()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum PaneKey {
    Picker(PickerId),
    Window(ViewId),
}

impl PaneKey {
    /// A picker owns its float. An ordinary window can move on during a read.
    fn may_display(self, ed: &Editor) -> bool {
        match self {
            Self::Picker(_) => true,
            Self::Window(view) => owns_window(ed, view),
        }
    }
}

#[derive(Default)]
struct Panes(HashMap<PaneKey, Pane>);

#[derive(Debug)]
struct Pane {
    view: ViewId,
    blank: BufferId,
    /// The open buffer the pane shows and the point it remembered before.
    live: Option<(BufferId, Option<SelectionSet>)>,
    line: Option<(BufferId, DecorId)>,
    loading: Option<(PathBuf, Focus)>,
    wanted: Option<(PathBuf, Focus)>,
    timer: Option<TaskHandle>,
    asked: u64,
    focus: Focus,
    help: Option<BufferId>,
}

impl Pane {
    fn new(view: ViewId, blank: BufferId) -> Pane {
        Pane {
            view,
            blank,
            live: None,
            line: None,
            loading: None,
            wanted: None,
            timer: None,
            asked: 0,
            focus: Focus::Start,
            help: None,
        }
    }
}

#[derive(Default)]
struct Asked(u64);

/// A stale metadata check may finish but must never start another read.
fn ask(ed: &mut Editor, key: PaneKey) {
    let asked = ed.ext.get_or_default::<Asked>();
    asked.0 += 1;
    let next = asked.0;
    if let Some(p) = pane(ed, key) {
        p.asked = next;
    }
}

fn asked_of(ed: &Editor, key: PaneKey) -> Option<u64> {
    ed.ext.get::<Panes>()?.0.get(&key).map(|p| p.asked)
}

fn is_preview(ed: &Editor, view: ViewId) -> bool {
    owns_window(ed, view)
        || ed.ext.get::<Panes>().is_some_and(|panes| {
            panes
                .0
                .iter()
                .any(|(key, pane)| matches!(key, PaneKey::Picker(_)) && pane.view == view)
        })
}

/// A window may have switched buffers without making another preview request.
pub(crate) fn owns_window(ed: &Editor, view: ViewId) -> bool {
    let Some(p) = ed
        .ext
        .get::<Panes>()
        .and_then(|panes| panes.0.get(&PaneKey::Window(view)))
    else {
        return false;
    };
    // A restored buffer can replace the placeholder the pane recorded.
    let shown = p.live.as_ref().map_or(p.blank, |(buffer, _)| *buffer);
    ed.views
        .get(view)
        .is_some_and(|v| Some(v.buffer) == restore::live(ed, shown))
}

fn pane(ed: &mut Editor, key: PaneKey) -> Option<&mut Pane> {
    ed.ext.get_mut::<Panes>()?.0.get_mut(&key)
}

fn close(ed: &mut Editor, key: PaneKey) {
    if let Some(timer) = pane(ed, key).and_then(|p| p.timer.take()) {
        timer.cancel();
    }
    let_go(ed, key);
    stop_waiting(ed, key);
    let help = ed
        .ext
        .get_mut::<Panes>()
        .and_then(|panes| panes.0.remove(&key))
        .and_then(|p| p.help);
    if let Some(help) = help {
        ed.ext.get_or_default::<Retired>().0.push(help);
    }
}

/// Keep previews out of window and tab histories to avoid flooding both.
fn display(ed: &mut Editor, key: PaneKey, view: ViewId, buffer: BufferId) -> Result<(), CmdError> {
    match key {
        PaneKey::Picker(_) => ops::show(ed, view, buffer)
            .map(drop)
            .map_err(|err| CmdError::user(err.to_string())),
        PaneKey::Window(_) => {
            ed.show_buffer(view, buffer);
            Ok(())
        }
    }
}

fn blank(cx: &mut Cx<'_>, key: PaneKey, message: Option<&str>) {
    let ed = cx.editor();
    let Some((view, blank)) = pane(ed, key).map(|p| (p.view, p.blank)) else {
        return;
    };
    ask(ed, key);
    let_go(ed, key);
    stop_waiting(ed, key);
    write(cx, blank, message.unwrap_or(""));
    let _ = display(cx.editor(), key, view, blank);
    sweep(cx);
}

fn let_go(ed: &mut Editor, key: PaneKey) {
    let ns = namespace(ed, NAMESPACE);
    let Some(p) = pane(ed, key) else {
        return;
    };
    let (live, line, view, blank) = (p.live.take(), p.line.take(), p.view, p.blank);
    if ed
        .buffers
        .get_mut(blank)
        .and_then(|b| b.ext.remove::<ned_core::term::ScreenPreview>())
        .is_some()
    {
        ed.routing_changed(ned_core::editor::RouteChange::Buffer);
    }
    if let Some((buffer, id)) = line
        && let Some(b) = ed.buffers.get_mut(buffer)
    {
        b.derived().decor.remove(ns, id);
    }
    if let Some((buffer, remembered)) = live {
        // Switch to the blank buffer first to avoid overwriting the restored point.
        if ed
            .views
            .get(view)
            .is_some_and(|v| Some(v.buffer) == restore::live(ed, buffer))
        {
            let _ = display(ed, key, view, blank);
        }
        if let Some(b) = ed.buffers.get_mut(buffer) {
            b.last_sels = remembered;
        }
    }
}

fn show_buffer(cx: &mut Cx<'_>, key: PaneKey, buffer: BufferId, focus: &Focus) -> Result<(), CmdError> {
    let ed = cx.editor();
    let Some((view, blank)) = pane(ed, key).map(|p| (p.view, p.blank)) else {
        return Ok(());
    };
    let buffer = restore::live(ed, buffer).ok_or_else(|| CmdError::user("The buffer was killed"))?;
    if let Some(notice) = restore::process_notice(ed, buffer) {
        self::blank(cx, key, Some(&notice));
        return Ok(());
    }
    ask(ed, key);
    stop_waiting(ed, key);
    if ned_core::term::ScreenPreview::target(ed, view) == Some(buffer) {
        return Ok(());
    }
    if ed
        .buffers
        .get(buffer)
        .is_some_and(|b| b.ext.get::<ned_core::term::TermViewSource>().is_some())
    {
        let_go(ed, key);
        ed.buffers
            .get_mut(blank)
            .ok_or_else(|| CmdError::user("Preview closed"))?
            .ext
            .insert(ned_core::term::ScreenPreview(buffer));
        display(ed, key, view, blank)?;
        ed.routing_changed(ned_core::editor::RouteChange::Buffer);
        return Ok(());
    }
    let shows = ed.views.get(view).map(|v| v.buffer);
    if shows != Some(buffer) {
        let_go(ed, key);
        let remembered = ed.buffers.get(buffer).and_then(|b| b.last_sels.clone());
        display(ed, key, view, buffer)?;
        if let Some(p) = pane(ed, key) {
            p.live = Some((buffer, remembered));
        }
    }
    if let Some(p) = pane(ed, key) {
        p.focus = focus.clone();
    }
    position(ed, key, view, buffer, focus);
    if shows != Some(buffer) {
        sweep(cx);
    }
    Ok(())
}

fn position(ed: &mut Editor, key: PaneKey, view: ViewId, buffer: BufferId, focus: &Focus) {
    let ns = namespace(ed, NAMESPACE);
    let face = ed.reg.faces.id(PREVIEW_LINE_FACE);
    ed.flush(buffer);
    let rows = pane_rows(ed, view);
    if let Some((old, id)) = pane(ed, key).and_then(|p| p.line.take())
        && let Some(b) = ed.buffers.get_mut(old)
    {
        b.derived().decor.remove(ns, id);
    }
    if *focus == Focus::Point {
        let remembered = pane(ed, key)
            .and_then(|p| p.live.as_ref())
            .filter(|(live, _)| *live == buffer)
            .map(|(_, sels)| sels.clone());
        if let (Some(remembered), Some(v)) = (remembered, ed.views.get_mut(view)) {
            v.sels = remembered.unwrap_or_else(|| SelectionSet::new(0));
            v.layout.set_top(Top::default());
        }
        return;
    }
    let Some(b) = ed.buffers.get_mut(buffer) else {
        return;
    };
    let text = b.text();
    let at = |loc: &LocPos| ned_core::list::target::byte_of(text, *loc);
    let (pos, last) = match focus {
        Focus::Start | Focus::Point => (None, None),
        Focus::At(loc) => (Some(at(loc)), None),
        Focus::Lines(first, last) => (Some(at(first)), Some(at(last))),
        Focus::Entry(name) => (entry_line(text, name), None),
    };
    let line = text.line_of(pos.unwrap_or(0));
    let last_line = last.map_or(line, |last| text.line_of(last).max(line));
    let range = text.line_range(line).start..text.line_range(last_line).end;
    let start = range.start;
    let highlight = face.filter(|_| pos.is_some()).map(|face| Decoration {
        range,
        kind: DecorKind::LineFace { face },
        priority: 1000,
        scope: DecorScope::View(view),
        gravity: (Gravity::Left, Gravity::Right),
        evaporate: false,
        data: None,
    });
    let id = highlight.map(|d| b.derived().decor.add(ns, d));
    if let Some(v) = ed.views.get_mut(view) {
        v.sels = SelectionSet::new(pos.unwrap_or(0));
    }
    // Only a laid-out window can count wrapped rows.
    let drawn = ed.views.get(view).is_some_and(|v| v.layout.rows() > 0);
    if matches!(key, PaneKey::Window(_)) && drawn {
        place(ed, view, start);
    } else if let Some(v) = ed.views.get_mut(view) {
        v.layout.set_top(Top {
            block: line.saturating_sub(rows / 3),
            row: 0,
            px: 0,
        });
    }
    if let (Some(id), Some(p)) = (id, pane(ed, key)) {
        p.line = Some((buffer, id));
    }
}

/// Match both `name/` and `name/  count` so the highlight survives refinement.
fn entry_line(text: &Text, name: &str) -> Option<usize> {
    let shown = text.slice(0..text.len()).to_string();
    let mut start = 0;
    for line in shown.split('\n') {
        if line == name
            || line
                .strip_prefix(name)
                .and_then(|s| s.strip_prefix('/'))
                .is_some_and(|tail| {
                    tail.is_empty() || (tail.starts_with("  ") && tail.trim_start().parse::<usize>().is_ok())
                })
        {
            return Some(start);
        }
        start += line.len() + 1;
    }
    None
}

pub(crate) fn pane_rows(ed: &Editor, view: ViewId) -> u32 {
    match crate::presenter::canvas::float_of(ed, view) {
        Some(fl) => u32::from(fl.size.1),
        None => ed.views.get(view).map_or(0, |v| v.layout.rows()),
    }
}

/// Places the row containing `pos` a third of the way down `view`, even if it is already visible.
pub(crate) fn place(ed: &mut Editor, view: ViewId, pos: ned_base::Pos) {
    let rows = ed.views.get(view).map_or(0, |v| v.layout.rows());
    let third = i32::try_from(rows / 3).unwrap_or(i32::MAX);
    with_layout(ed, view, |layout, doc| {
        layout.recenter(doc, pos, RecenterAt::Row(third), 0);
    });
}

fn write(cx: &mut Cx<'_>, buffer: BufferId, text: &str) {
    let ed = cx.editor();
    ed.flush(buffer);
    let Some(len) = ed.buffers.get(buffer).map(|b| b.text().len()) else {
        return;
    };
    let written = cx
        .edit_with(buffer, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
        .and_then(|mut tx| tx.replace(0..len, text));
    if let Err(err) = written {
        tracing::warn!(target: "ned_complete", "a preview cannot be written: {err}");
    }
    cx.editor().flush(buffer);
}

/// Most recently shown last.
#[derive(Default)]
struct Cache(VecDeque<Cached>);

#[derive(Debug)]
struct Cached {
    path: PathBuf,
    mtime: Option<SystemTime>,
    buffer: BufferId,
}

fn revalidate(cx: &mut Cx<'_>, key: PaneKey, path: PathBuf, focus: Focus) {
    let ed = cx.editor();
    let Some(asked) = asked_of(ed, key) else {
        return;
    };
    let known = ed
        .ext
        .get::<Cache>()
        .and_then(|c| c.0.iter().find(|e| e.path == path));
    let Some((buffer, mtime)) = known.map(|e| (e.buffer, e.mtime)) else {
        return;
    };
    let vfs = Arc::clone(&cx.services().vfs);
    cx.spawn(TaskScope::Detached, "complete.preview-stat", move |core| {
        Box::pin(async move {
            let stat = vfs.stat(&path).await;
            if let Ok(stat) = &stat
                && stat.mtime == mtime
            {
                // A buffer may have opened under another name since this preview was cached.
                if let Some(live) = visiting(&core, &path, stat, &CancelToken::detached()).await {
                    let _ = core.update(|cx| {
                        if asked_of(cx.editor(), key) == Some(asked) && key.may_display(cx.editor()) {
                            let _ = show_buffer(cx, key, live, &focus);
                        }
                    });
                }
                return;
            }
            let _ = core.update(|cx| {
                let ed = cx.editor();
                if asked_of(ed, key) != Some(asked) {
                    return;
                }
                // Another pane may already have cached a newer preview of this path.
                if stat
                    .as_ref()
                    .is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound)
                    && cached(ed, &path) == Some(buffer)
                {
                    ed.ext.get_or_default::<Cache>().0.retain(|e| e.buffer != buffer);
                    ed.ext.get_or_default::<Retired>().0.push(buffer);
                }
                if !key.may_display(ed) {
                    sweep(cx);
                    return;
                }
                match stat {
                    Ok(_) => load(cx, key, path, focus),
                    Err(err) => blank(cx, key, Some(&err.to_string())),
                }
            });
        })
    });
}

pub fn previewed(ed: &Editor, buffer: BufferId) -> Option<&Path> {
    let cache = ed.ext.get::<Cache>()?;
    cache
        .0
        .iter()
        .find(|c| c.buffer == buffer)
        .map(|c| c.path.as_path())
}

fn cached(ed: &Editor, path: &Path) -> Option<BufferId> {
    let cache = ed.ext.get::<Cache>()?;
    cache
        .0
        .iter()
        .find(|c| c.path == path)
        .map(|c| c.buffer)
        .filter(|b| ed.buffers.get(*b).is_some())
}

fn touch(ed: &mut Editor, path: &Path) {
    let Some(cache) = ed.ext.get_mut::<Cache>() else {
        return;
    };
    if let Some(at) = cache.0.iter().position(|c| c.path == path)
        && let Some(entry) = cache.0.remove(at)
    {
        cache.0.push_back(entry);
    }
}

fn remember(ed: &mut Editor, path: PathBuf, mtime: Option<SystemTime>, buffer: BufferId) {
    let cache = ed.ext.get_or_default::<Cache>();
    let mut gone: Vec<BufferId> = Vec::new();
    cache.0.retain(|c| {
        let keep = c.path != path;
        if !keep && c.buffer != buffer {
            gone.push(c.buffer);
        }
        keep
    });
    cache.0.push_back(Cached { path, mtime, buffer });
    if !gone.is_empty() {
        ed.ext.get_or_default::<Retired>().0.extend(gone);
    }
}

/// Trim after display so a newly arrived preview cannot evict itself.
fn trim_cache(ed: &mut Editor) {
    if ed.ext.get::<Cache>().is_none_or(|c| c.0.len() <= CACHED) {
        return;
    }
    let shown: Vec<_> = ed
        .ext
        .get::<Panes>()
        .into_iter()
        .flat_map(|panes| panes.0.values())
        .filter_map(|p| ed.views.get(p.view).map(|v| v.buffer))
        .collect();
    let cache = ed.ext.get_or_default::<Cache>();
    let mut gone = Vec::new();
    while cache.0.len() > CACHED {
        let Some(at) = cache.0.iter().position(|c| !shown.contains(&c.buffer)) else {
            break;
        };
        if let Some(old) = cache.0.remove(at) {
            gone.push(old.buffer);
        }
    }
    if !gone.is_empty() {
        ed.ext.get_or_default::<Retired>().0.extend(gone);
    }
}

/// Evicted buffers stay alive until the last view releases them.
#[derive(Default)]
struct Retired(Vec<BufferId>);

fn sweep(cx: &mut Cx<'_>) {
    let ed = cx.editor();
    trim_cache(ed);
    let Some(retired) = ed.ext.get_mut::<Retired>().filter(|r| !r.0.is_empty()) else {
        return;
    };
    let views = &ed.views;
    let (shown, unseen): (Vec<BufferId>, Vec<BufferId>) = std::mem::take(&mut retired.0)
        .into_iter()
        .partition(|b| views.iter().any(|(_, v)| v.buffer == *b));
    retired.0 = shown;
    for buffer in unseen {
        discard(cx, buffer);
    }
}

/// `kill_buffer` frees large syntax trees off the core.
fn discard(cx: &mut Cx<'_>, buffer: BufferId) {
    let ed = cx.editor();
    if let Some(cancel) = ed.ext.get_mut::<Refining>().and_then(|r| r.0.remove(&buffer)) {
        cancel.cancel();
    }
    ed.kill_buffer(buffer);
}

#[derive(Default)]
struct Reading {
    paths: HashMap<PathBuf, (u64, CancelToken)>,
    next: u64,
}

fn stop_waiting(ed: &mut Editor, key: PaneKey) {
    let Some((path, _)) = pane(ed, key).and_then(|p| p.loading.take()) else {
        return;
    };
    let awaited = ed.ext.get::<Panes>().is_some_and(|panes| {
        panes
            .0
            .values()
            .any(|p| p.loading.as_ref().is_some_and(|(other, _)| *other == path))
    });
    if !awaited && let Some((_, cancel)) = ed.ext.get_mut::<Reading>().and_then(|r| r.paths.remove(&path)) {
        cancel.cancel();
    }
}

fn load(cx: &mut Cx<'_>, key: PaneKey, path: PathBuf, focus: Focus) {
    let ed = cx.editor();
    ask(ed, key);
    let again = pane(ed, key).is_some_and(|p| p.loading.as_ref().is_some_and(|(l, _)| *l == path));
    if !again {
        stop_waiting(ed, key);
    }
    if let Some(p) = pane(ed, key) {
        p.loading = Some((path.clone(), focus));
    }
    let reading = ed.ext.get_or_default::<Reading>();
    if reading.paths.contains_key(&path) {
        return;
    }
    let id = reading.next;
    reading.next += 1;
    let cancel = CancelToken::detached();
    reading.paths.insert(path.clone(), (id, cancel.clone()));
    cx.spawn(TaskScope::Detached, "complete.preview-read", move |core| {
        Box::pin(async move {
            let loaded = make(&core, &path, cancel).await;
            let _ = core.update(|cx| arrived(cx, path, id, loaded));
        })
    });
}

enum Loaded {
    Visiting(BufferId),
    Preview(Made, Option<SystemTime>),
}

async fn visiting(core: &AsyncCx, path: &Path, stat: &Stat, cancel: &CancelToken) -> Option<BufferId> {
    if stat.kind != FileKind::File {
        return None;
    }
    visit::showing(core, path, Some(stat), cancel)
        .await
        .ok()
        .flatten()
}

async fn make(core: &AsyncCx, path: &Path, cancel: CancelToken) -> Loaded {
    let services = core.services();
    let (vfs, cpu, jobs) = (
        Arc::clone(&services.vfs),
        services.cpu.clone(),
        services.jobs.clone(),
    );
    let stat = match vfs.stat(path).await {
        Ok(stat) => stat,
        Err(err) => return Loaded::Preview(Made::Message(err.to_string()), None),
    };
    if let Some(buffer) = visiting(core, path, &stat, &cancel).await {
        return Loaded::Visiting(buffer);
    }
    let mtime = stat.mtime;
    let kind = Kind::of(path, &stat);
    // Opening a pipe or device could block a file worker indefinitely.
    if kind != Kind::Directory && stat.kind != FileKind::File {
        return Loaded::Preview(Made::Message(not_regular(&stat)), mtime);
    }
    let Some(provider) = core.read(|r| provider_for(r.editor(), kind)).ok().flatten() else {
        return Loaded::Preview(Made::Message("No preview for this file".to_owned()), mtime);
    };
    let req = Request {
        path: path.to_path_buf(),
        stat,
        vfs,
        cpu,
        jobs,
        cancel,
    };
    let made = match provider.make(req).await {
        // A graphical preview can still render the first page without the text provider.
        Made::Message(message) if kind == Kind::Pdf => Made::Text(Shown::plain(&message)),
        made => made,
    };
    Loaded::Preview(made, mtime)
}

/// A cancelled read can finish after another read of the same path starts. Check the ID first.
fn arrived(cx: &mut Cx<'_>, path: PathBuf, id: u64, loaded: Loaded) {
    let ed = cx.editor();
    let Some(reading) = ed.ext.get_mut::<Reading>() else {
        return;
    };
    if reading.paths.get(&path).is_none_or(|(current, _)| *current != id) {
        return;
    }
    let Some((_, cancel)) = reading.paths.remove(&path) else {
        return;
    };
    let Some(panes) = ed.ext.get_mut::<Panes>() else {
        return;
    };
    let mut waiting: Vec<_> = panes
        .0
        .iter_mut()
        .filter_map(|(&key, p)| {
            if p.loading.as_ref()?.0 != path {
                return None;
            }
            let (_, focus) = p.loading.take()?;
            Some((key, focus))
        })
        .collect();
    waiting.retain(|(key, _)| key.may_display(ed));
    if waiting.is_empty() {
        return;
    }
    let (buffer, then) = match loaded {
        Loaded::Visiting(buffer) => (buffer, None),
        Loaded::Preview(made, mtime) => {
            let (shown, then) = match made {
                Made::Text(shown) => (shown, None),
                Made::Then(shown, then) => (shown, Some(then)),
                Made::Message(message) => {
                    for (key, _) in waiting {
                        blank(cx, key, Some(&message));
                    }
                    return;
                }
            };
            let buffer = preview_buffer(cx, &path, shown);
            remember(cx.editor(), path, mtime, buffer);
            (buffer, then)
        }
    };
    for (key, focus) in waiting {
        if let Err(err) = show_buffer(cx, key, buffer, &focus) {
            blank(cx, key, Some(&err.to_string()));
        }
    }
    sweep(cx);
    if let Some(then) = then {
        refine(cx, buffer, cancel, then);
    }
}

#[derive(Default)]
struct Refining(HashMap<BufferId, CancelToken>);

fn refine(cx: &mut Cx<'_>, buffer: BufferId, cancel: CancelToken, then: BoxFuture<'static, Made>) {
    cx.editor()
        .ext
        .get_or_default::<Refining>()
        .0
        .insert(buffer, cancel);
    cx.spawn(TaskScope::Detached, "complete.preview-refine", move |core| {
        Box::pin(async move {
            let made = then.await;
            let _ = core.update(|cx| refined(cx, buffer, made));
        })
    });
}

/// A missing token means the preview was discarded while the refinement ran.
fn refined(cx: &mut Cx<'_>, buffer: BufferId, made: Made) {
    let ed = cx.editor();
    if ed
        .ext
        .get_mut::<Refining>()
        .and_then(|r| r.0.remove(&buffer))
        .is_none()
    {
        return;
    }
    let (Made::Text(shown) | Made::Then(shown, _)) = made else {
        return;
    };
    let Shown { text, faces, .. } = shown;
    write(cx, buffer, &text.slice(0..text.len()).to_string());
    let ed = cx.editor();
    put_faces(ed, buffer, &faces);
    let showing: Vec<(PaneKey, ViewId, Focus)> = ed
        .ext
        .get::<Panes>()
        .map(|panes| {
            panes
                .0
                .iter()
                .filter(|(_, p)| ed.views.get(p.view).is_some_and(|v| v.buffer == buffer))
                .map(|(key, p)| (*key, p.view, p.focus.clone()))
                .collect()
        })
        .unwrap_or_default();
    for (key, view, focus) in showing {
        position(ed, key, view, buffer, &focus);
    }
}

/// Enable highlighting without running mode hooks, minor modes or language servers.
fn preview_buffer(cx: &mut Cx<'_>, path: &Path, shown: Shown) -> BufferId {
    let Shown { text, faces, mode } = shown;
    let name = path
        .file_name()
        .map_or_else(|| path.to_string_lossy(), |n| n.to_string_lossy());
    let ed = cx.editor();
    let mut spec = BufferSpec::new(&format!("preview: {name}"), BufferKind::Special)
        .internal(PREVIEW_KIND)
        .in_dir(path.parent().map(Path::to_path_buf).unwrap_or_default())
        .with_text(text)
        .with_flags(BufferFlags::READ_ONLY);
    spec.history = ned_text::undo::HistoryPolicy::None;
    let buffer = ed.create_buffer(spec);
    put_faces(ed, buffer, &faces);
    if let Some(mode_path) = mode {
        let mode = ed
            .buffers
            .get(buffer)
            .map(|b| b.text().clone())
            .and_then(|text| ned_core::mode::detect::detect(ed, Some(&mode_path), &text));
        if let Some(mode) = mode
            && let Err(err) = set_major_for_display(cx, buffer, mode)
        {
            tracing::debug!(target: "ned_complete", "a preview keeps plain mode: {err}");
        }
    }
    buffer
}

fn put_faces(ed: &mut Editor, buffer: BufferId, faces: &[(Range<usize>, &'static str)]) {
    let ns = namespace(ed, FACES_NAMESPACE);
    let mut ids: Vec<(&'static str, Option<FaceId>)> = Vec::new();
    let mut decorations = Vec::with_capacity(faces.len());
    for (range, name) in faces {
        let id = match ids.iter().find(|(known, _)| known == name) {
            Some((_, id)) => *id,
            None => {
                let id = ed.reg.faces.id(name);
                ids.push((name, id));
                id
            }
        };
        if let Some(face) = id {
            decorations.push(Decoration::highlight(range.clone(), face));
        }
    }
    if let Some(b) = ed.buffers.get_mut(buffer) {
        b.derived().decor.replace(ns, None, decorations);
    }
}

pub(crate) async fn head(vfs: &dyn Vfs, cpu: &CpuPool, path: &Path) -> String {
    let stat = match vfs.stat(path).await {
        Ok(stat) => stat,
        Err(err) => return err.to_string(),
    };
    let cancel = CancelToken::detached();
    let made = if stat.kind == FileKind::Dir {
        match entries_of(vfs, cpu, path, &cancel).await {
            Ok(names) => {
                let counts = counted(vfs, path, &names, &cancel).await;
                listed(cpu, &cancel, Arc::new(names), counts).await
            }
            Err(made) => made,
        }
    } else {
        text_preview(vfs, cpu, path, &stat, &cancel).await
    };
    match made {
        Made::Text(shown) | Made::Then(shown, _) => shown.text.slice(0..shown.text.len()).to_string(),
        Made::Message(message) => message,
    }
}

struct TextProvider;

impl Provider for TextProvider {
    fn make(&self, req: Request) -> BoxFuture<'static, Made> {
        Box::pin(async move { text_preview(&*req.vfs, &req.cpu, &req.path, &req.stat, &req.cancel).await })
    }
}

/// Defer counts so large subdirectories cannot delay the listing.
struct DirectoryProvider;

impl Provider for DirectoryProvider {
    fn make(&self, req: Request) -> BoxFuture<'static, Made> {
        Box::pin(async move {
            let Request {
                path,
                vfs,
                cpu,
                cancel,
                ..
            } = req;
            let names = match entries_of(&*vfs, &cpu, &path, &cancel).await {
                Ok(names) => Arc::new(names),
                Err(made) => return made,
            };
            let first = listed(&cpu, &cancel, Arc::clone(&names), Vec::new()).await;
            let Made::Text(first) = first else {
                return first;
            };
            if names.dirs == 0 {
                return Made::Text(first);
            }
            let counting = async move {
                let counts = counted(&*vfs, &path, &names, &cancel).await;
                listed(&cpu, &cancel, names, counts).await
            };
            Made::Then(first, Box::pin(counting))
        })
    }
}

/// Direct calls from `head` also need the regular-file check to avoid blocking on pipes.
async fn text_preview(vfs: &dyn Vfs, cpu: &CpuPool, path: &Path, stat: &Stat, cancel: &CancelToken) -> Made {
    if stat.kind != FileKind::File {
        return Made::Message(not_regular(stat));
    }
    let gz = path.extension().is_some_and(|e| e == "gz");
    if gz && stat.len > MAX_WHOLE_READ {
        return Made::Message("File too large to preview".to_owned());
    }
    let read = if gz {
        vfs.read(path).await.map(|bytes| (bytes, false))
    } else {
        vfs.read_head(path, MAX_BYTES as u64).await
    };
    let (bytes, more) = match read {
        Ok(read) => read,
        Err(err) => return Made::Message(err.to_string()),
    };
    let mode = path.to_path_buf();
    cpu.run(Prio::Interactive, cancel.clone(), move |_| {
        match head_text(&bytes, gz, more) {
            Ok((mut text, cut)) => {
                if cut {
                    text.push_str(TRUNCATED);
                }
                Made::Text(Shown {
                    text: Text::from(text.as_str()),
                    faces: Vec::new(),
                    mode: Some(mode),
                })
            }
            Err(message) => Made::Message(message),
        }
    })
    .await
    .unwrap_or_else(|_| Made::Message(CANCELLED.to_owned()))
}

/// A byte limit can split a valid UTF-8 character. Omit the fragment to avoid a replacement character.
fn head_text(bytes: &[u8], gz: bool, more: bool) -> Result<(String, bool), String> {
    let mut head = Vec::new();
    let cut = if gz {
        // Read one extra byte to distinguish a truncated preview from an exact fit.
        let mut decoder = flate2::read::GzDecoder::new(bytes).take(MAX_BYTES as u64 + 1);
        decoder
            .read_to_end(&mut head)
            .map_err(|err| format!("Cannot decompress: {err}"))?;
        head.len() > MAX_BYTES
    } else {
        head.extend_from_slice(&bytes[..bytes.len().min(MAX_BYTES)]);
        more || bytes.len() > MAX_BYTES
    };
    head.truncate(MAX_BYTES);
    if head[..head.len().min(BINARY_PROBE)].contains(&0) {
        return Err("Binary file".to_owned());
    }
    let text = match String::from_utf8(head) {
        Ok(text) => text,
        Err(err) => {
            let invalid = err.utf8_error();
            let mut bytes = err.into_bytes();
            if cut && invalid.error_len().is_none() {
                bytes.truncate(invalid.valid_up_to());
            }
            String::from_utf8_lossy(&bytes).into_owned()
        }
    };
    Ok((text, cut))
}

struct Names {
    /// Directories first (`true`), then files, each alphabetical, at most [`DIR_ENTRIES`].
    names: Vec<(bool, String)>,
    dirs: usize,
    more: usize,
}

async fn entries_of(vfs: &dyn Vfs, cpu: &CpuPool, path: &Path, cancel: &CancelToken) -> Result<Names, Made> {
    let entries = vfs
        .list_dir(path)
        .await
        .map_err(|err| Made::Message(err.to_string()))?;
    let links: Vec<PathBuf> = entries
        .iter()
        .filter(|e| e.stat.kind == FileKind::Symlink)
        .map(|e| path.join(&e.name))
        .collect();
    let followed = if links.is_empty() {
        Vec::new()
    } else {
        vfs.stat_many(links).await
    };
    cpu.run(Prio::Interactive, cancel.clone(), move |_| {
        names(entries, &followed)
    })
    .await
    .map_err(|_| Made::Message(CANCELLED.to_owned()))
}

async fn counted(vfs: &dyn Vfs, path: &Path, names: &Names, cancel: &CancelToken) -> Vec<Option<usize>> {
    let subdirs: Vec<PathBuf> = names
        .names
        .iter()
        .take(names.dirs.min(COUNTED))
        .map(|(_, name)| path.join(name))
        .collect();
    let mut counts = Vec::with_capacity(subdirs.len());
    for batch in subdirs.chunks(COUNT_BATCH) {
        if cancel.is_cancelled() {
            break;
        }
        let counted = join_all(batch.iter().map(|dir| vfs.entry_count(dir, usize::MAX))).await;
        counts.extend(counted.into_iter().map(Result::ok));
    }
    counts
}

async fn listed(cpu: &CpuPool, cancel: &CancelToken, names: Arc<Names>, counts: Vec<Option<usize>>) -> Made {
    cpu.run(Prio::Interactive, cancel.clone(), move |_| {
        let (text, faces) = listing(&names, &counts);
        Made::Text(Shown {
            text: Text::from(text.as_str()),
            faces,
            mode: None,
        })
    })
    .await
    .unwrap_or_else(|_| Made::Message(CANCELLED.to_owned()))
}

/// `followed` contains only symlink targets, in entry order.
fn names(entries: Vec<DirEntry>, followed: &[Option<Stat>]) -> Names {
    let mut targets = followed.iter();
    let mut names: Vec<(bool, String)> = entries
        .into_iter()
        .map(|e| {
            let dir = match e.stat.kind {
                FileKind::Dir => true,
                FileKind::Symlink => targets
                    .next()
                    .is_some_and(|target| target.as_ref().is_some_and(|t| t.kind == FileKind::Dir)),
                FileKind::File | FileKind::Other => false,
            };
            (dir, e.name.to_string_lossy().into_owned())
        })
        .collect();
    names.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let more = names.len().saturating_sub(DIR_ENTRIES);
    names.truncate(DIR_ENTRIES);
    let dirs = names.iter().take_while(|(dir, _)| *dir).count();
    Names { names, dirs, more }
}

fn listing(names: &Names, counts: &[Option<usize>]) -> (String, Vec<(Range<usize>, &'static str)>) {
    let counted = names
        .names
        .iter()
        .zip(counts)
        .filter_map(|((_, name), count)| Some((name, (*count)?)));
    let (column, digits) = counted.fold((0, 0), |(column, digits), (name, count)| {
        let width = unicode_width::UnicodeWidthStr::width(name.as_str()) + 1;
        (column.max(width), digits.max(count.to_string().len()))
    });
    let mut text = String::new();
    let mut faces = Vec::new();
    let mut counts = counts.iter();
    for (dir, name) in &names.names {
        if !text.is_empty() {
            text.push('\n');
        }
        let start = text.len();
        text.push_str(name);
        if !dir {
            continue;
        }
        text.push('/');
        faces.push((start..text.len(), DIRECTORY_FACE));
        if let Some(Some(count)) = counts.next() {
            let width = unicode_width::UnicodeWidthStr::width(name.as_str()) + 1;
            text.push_str(&" ".repeat(column - width + 2));
            let count = format!("{count:>digits$}");
            let at = text.len() + count.len() - count.trim_start().len();
            text.push_str(&count);
            faces.push((at..text.len(), COUNT_FACE));
        }
    }
    if names.more > 0 {
        let at = text.len() + 1;
        text.push_str(&format!("\n… {} more", names.more));
        faces.push((at..text.len(), COUNT_FACE));
    }
    (text, faces)
}

const CONTEXT_ROWS: u32 = 2;

fn scroll_preview(cx: &mut Cx<'_>, inv: &Invocation, down: bool) -> CmdResult {
    let ed = cx.editor();
    let key = crate::session::of_invocation(ed, inv).map(PaneKey::Picker);
    let Some(view) = key.and_then(|key| Some(pane(ed, key)?.view)) else {
        return Err(CmdError::user("No preview shows"));
    };
    let rows = pane_rows(ed, view);
    let Some(buffer) = ed.views.get(view).map(|v| v.buffer) else {
        return Ok(());
    };
    ed.flush(buffer);
    let Editor { views, buffers, .. } = ed;
    let (Some(v), Some(b)) = (views.get_mut(view), buffers.get(buffer)) else {
        return Ok(());
    };
    let text = b.text();
    let top = v.layout.top().block;
    let page = rows.saturating_sub(CONTEXT_ROWS).max(1);
    let to = if down {
        if top + rows >= text.line_count() {
            return Err(CmdError::user("End of buffer"));
        }
        top + page
    } else {
        if top == 0 {
            return Err(CmdError::user("Beginning of buffer"));
        }
        top.saturating_sub(page)
    };
    v.sels = SelectionSet::new(text.line_range(to).start);
    v.layout.set_top(ned_layout::Top {
        block: to,
        row: 0,
        px: 0,
    });
    Ok(())
}

fn preview_scroll_down(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    scroll_preview(cx, inv, true)
}

fn preview_scroll_up(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    scroll_preview(cx, inv, false)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.extension(ned_core::view::PreviewWindow(is_preview));
    register(reg, Kind::Text, Arc::new(TextProvider));
    register(reg, Kind::Directory, Arc::new(DirectoryProvider));
    reg.command(CommandDef::at(
        StaticPlace::States(&["picker"]),
        "picker.preview_scroll_down",
        "In a picker (such as `\\[command.execute]`): scroll the picker's preview a page on.",
        Handler::Sync(preview_scroll_down),
    ))?;
    reg.command(CommandDef::at(
        StaticPlace::States(&["picker"]),
        "picker.preview_scroll_up",
        "In a picker (such as `\\[command.execute]`): scroll the picker's preview a page back.",
        Handler::Sync(preview_scroll_up),
    ))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_preview_tracks_point_across_edits_before_and_during_the_preview() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        h.type_text("word");
        h.update(|cx| {
            let ed = cx.editor();
            let view = ed.focused_view(ed.focused_frame().expect("frame")).expect("view");
            let buffer = ed.views[view].buffer;
            cx.edit(buffer).expect("edit").insert(0, "new ").expect("prefix");
            let preview = WindowPreview::new(view);
            assert!(preview.take_window(cx));
            cx.edit(buffer).expect("edit").insert(0, "a\n").expect("line");
            preview.clear(cx, PickerId::default());
            assert_eq!(cx.editor().views[view].sels.primary().head, 10);
        });
    }

    #[test]
    fn a_missing_file_loses_its_cached_preview() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        let path = h.path("gone.txt");
        let view = h.update(|cx| {
            let ed = cx.editor();
            let view = ed.focused_view(ed.focused_frame().expect("frame")).expect("view");
            attach(cx, view);
            let old = preview_buffer(cx, &path, Shown::plain("old"));
            remember(cx.editor(), path.clone(), None, old);
            follow(cx, view, Some(&path), Focus::Start);
            view
        });
        h.settle();
        h.update(|cx| {
            let ed = cx.editor();
            assert!(cached(ed, &path).is_none());
            let blank = pane(ed, PaneKey::Window(view)).expect("pane").blank;
            assert_eq!(ed.views[view].buffer, blank);
            assert!(!ed.buffers.get(blank).expect("message").text().is_empty());
        });
    }

    #[test]
    fn a_late_preview_error_leaves_the_new_buffer_visible() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        let path = h.path("gone.txt");
        let (view, other, preview) = h.update(|cx| {
            let ed = cx.editor();
            let view = ed.focused_view(ed.focused_frame().expect("frame")).expect("view");
            let other = ed.create_buffer(BufferSpec::scratch("other"));
            let preview = WindowPreview::new(view);
            assert!(preview.take_window(cx));
            let old = preview_buffer(cx, &path, Shown::plain("old"));
            remember(cx.editor(), path.clone(), None, old);
            follow(cx, view, Some(&path), Focus::Start);
            cx.editor().show_buffer(view, other);
            (view, other, preview)
        });
        h.settle();
        h.update(|cx| {
            assert!(cached(cx.editor(), &path).is_none());
            assert_eq!(cx.editor().views[view].buffer, other);
            preview.clear(cx, PickerId::default());
            assert_eq!(cx.editor().views[view].buffer, other);
        });
    }

    #[test]
    fn a_new_selection_retires_the_pending_read_before_its_debounce() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        h.update(|cx| {
            let session = PickerId::default();
            let key = PaneKey::Picker(session);
            let ed = cx.editor();
            let view = ed
                .focused_view(ed.focused_frame().expect("frame"))
                .expect("window");
            let buffer = ed.views.get(view).expect("view").buffer;
            let old = PathBuf::from("/slow/old");
            let cancelled = CancelToken::detached();
            let mut pane = Pane::new(view, buffer);
            pane.loading = Some((old.clone(), Focus::Start));
            ed.ext.get_or_default::<Panes>().0.insert(key, pane);
            ed.ext
                .get_or_default::<Reading>()
                .paths
                .insert(old.clone(), (1, cancelled.clone()));
            let mut state = PreviewState::default();
            let next = Candidate::new("next").with_target(Target::Dir("/slow/next".into()));
            schedule(
                cx,
                session,
                Some((view, buffer)),
                None,
                &mut state,
                None,
                Some(&next),
            );
            assert!(cancelled.is_cancelled());
            arrived(
                cx,
                old,
                1,
                Loaded::Preview(Made::Text(Shown::plain("obsolete")), None),
            );
            assert_eq!(cx.editor().views.get(view).expect("view").buffer, buffer);
            if let Some(timer) = state.timer {
                timer.cancel();
            }
        });
    }

    #[test]
    fn a_character_cut_at_the_end_is_dropped() {
        let mut bytes = "a".repeat(MAX_BYTES - 1).into_bytes();
        bytes.extend_from_slice("é".as_bytes());
        let (text, cut) = head_text(&bytes, false, false).expect("text");
        assert!(cut);
        assert_eq!(text.len(), MAX_BYTES - 1);
        bytes.truncate(MAX_BYTES - 3);
        bytes.extend_from_slice(b"\xffxyz");
        let (text, cut) = head_text(&bytes, false, false).expect("lossy");
        assert!(cut && text.ends_with("�xy"));
    }
}
