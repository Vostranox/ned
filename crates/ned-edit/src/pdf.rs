// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The PDF viewer folds the read-only file bytes behind a rendered page.
//! Cache clean pages by page and width so search marks can change without rerunning Poppler.
//! PDFs remember their page even when `files.restore_cursor` is off.

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use futures_util::future::{self, Either, LocalBoxFuture};
use ned_base::{
    BufferId, CancelToken, Clock, ErrorKind, KeymapId, LanguageId, ModeId, RealClock, UnitId, ViewId,
};
use ned_core::buffer::BufferFlags;
use ned_core::command::{
    ArgSpec, ArgValue, Args, CmdError, CmdResult, CommandDef, Handler, Initial, Invocation, StaticPlace,
};
use ned_core::cx::{AsyncCx, Cx};
use ned_core::editor::Editor;
use ned_core::event::kinds::EventKind;
use ned_core::files::revert::REVERTED;
use ned_core::files::sync::{self, FileStamp, FileSync};
use ned_core::image::decode::{MAX_IMAGE_BYTES, MAX_SIDE};
use ned_core::image::{self, Display, Mark, Zoom};
use ned_core::keymap::map::{Predicate, define_predicate};
use ned_core::keymap::transient::is_active;
use ned_core::keymap::{Keep, KeyCtx, Transient, TransientId, pop_transient, push_transient};
use ned_core::mode::def::{Detect, ModeDef, ModeKind};
use ned_core::mode::named;
use ned_core::option::opt;
use ned_core::prompt::{self, Asker};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::task::TaskScope;
use ned_core::value::{Callback, Value};
use ned_platform::fs::{Bytes, ssh};
use ned_proc::spec::Capture;
use ned_proc::{ChildContext, JobError, JobIo, JobSpec, KillPolicy, Owner, Session};
use ned_text::{
    CursorRel, DecorKind, DecorScope, Decoration, FoldPlaceholder, Gravity, Reveal, Selection, Side,
    StyledText,
};
use smallvec::SmallVec;

ned_core::declare_options! {
    /// The program that renders a PDF's pages: poppler's `pdftoppm`. A path (`~` is your home
    /// directory), or a name looked up in `PATH` (`env.path_prepend` included); `pdftoppm` when empty.
    /// The PDF viewer runs poppler's `pdfinfo` (the page count) and `pdftotext` (`pdf.search`) from the
    /// same directory when this is a path, else from `PATH`; a picker's preview of a PDF uses it too.
    /// Without it a PDF's buffer says how to install poppler.
    pub PROGRAM: Arc<str> = "pdf.program", default Arc::from("pdftoppm"), scopes GLOBAL,
        example Arc::from("/opt/homebrew/bin/pdftoppm"), apply ned_core::exec::program_applier("pdftoppm");
}

pub const MODE: &str = "pdf";

const PDFTOPPM: &str = "pdftoppm";

const FOLD_NAMESPACE: &str = "pdf";

const ZOOM_STEP: f32 = 1.2;

const ZOOM_RANGE: (f32, f32) = (0.2, 8.0);

const WIDTH_RANGE: (u32, u32) = (32, MAX_SIDE);

/// Portrait A4 until the first render.
const ASSUMED_ASPECT: (u32, u32) = (595, 842);

const KEPT_BYTES: usize = 48 << 20;

const OUTPUT_LIMIT: usize = 256 << 20;

/// Pages remain readable without a count.
const COUNT_TIMEOUT: Duration = Duration::from_secs(30);

/// One line step (`pdf.next_line`) scrolls a tenth of the window.
const LINE_STEP: u32 = 10;

const HISTORY: &str = "pdf-search";

const SEARCH_MAP: &str = "pdf-search";

const FALLBACK_HIT: Colours = ([255, 214, 0], [0, 0, 0]);

#[derive(Clone, Copy, Debug, PartialEq)]
enum Fit {
    Width,
    Page,
    /// Multiple of window width.
    Zoom(f32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Want {
    page: u32,
    width: u32,
}

#[derive(Debug)]
struct Rendered {
    want: Want,
    path: Arc<Path>,
    png: Bytes,
    size: (u32, u32),
    bytes: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Request {
    WaitingForPlace,
    Saved,
    Wheel,
    Command,
}

#[derive(Debug)]
enum PageCount {
    Idle,
    Pending(CancelToken),
    Known(u32),
    Failed { program: Arc<str>, reason: String },
}

#[derive(Debug)]
struct Viewer {
    stamp: FileStamp,
    count: PageCount,
    /// Zero-based page.
    page: u32,
    fit: Fit,
    /// `u32::MAX` scrolls to the end.
    offset: (u32, u32),
    /// Search target as fractions of the page (left, top, right, bottom).
    aim: Option<[f32; 4]>,
    area: Option<(u32, u32)>,
    /// The rendered pages, the most recent last.
    rendered: Vec<Rendered>,
    rendering: Option<(Want, CancelToken)>,
    /// Present only while the requested page is rendering, including a prefetch the reader turned to.
    activity: Option<ned_core::redisplay::modeline::WorkerActivity>,
    shown: Option<Display>,
    /// Suppress automatic retries of this page and width. An explicit turn can retry it.
    failed: Option<Want>,
    missing: Option<Arc<str>>,
    request: Request,
    text: Option<Arc<[String]>>,
    words: HashMap<u32, Arc<Words>>,
    needle: Option<Arc<str>>,
    search: Option<Search>,
    searching: Option<TransientId>,
    marked: Option<Marked>,
}

/// Clean render, (page, current hit), marked render.
type Marked = (Arc<Path>, (u32, Option<usize>), Arc<Path>);

/// Paper, then ink.
type Colours = ([u8; 3], [u8; 3]);

#[derive(Debug)]
struct Search {
    needle: Arc<str>,
    page: u32,
    hits: Arc<[Found]>,
    /// `None` when the text matches but the word boxes don't.
    at: Option<usize>,
}

impl Viewer {
    fn new(page: u32, request: Request) -> Viewer {
        Viewer {
            stamp: FileStamp::default(),
            count: PageCount::Idle,
            page,
            fit: Fit::Width,
            offset: (0, 0),
            aim: None,
            area: None,
            rendered: Vec::new(),
            rendering: None,
            activity: None,
            shown: None,
            failed: None,
            missing: None,
            request,
            text: None,
            words: HashMap::new(),
            needle: None,
            search: None,
            searching: None,
            marked: None,
        }
    }

    fn shown_render(&self) -> Option<&Rendered> {
        let shown = self.shown.as_ref()?;
        let source = match &self.marked {
            Some((render, _, name)) if *name == shown.source => render,
            _ => &shown.source,
        };
        self.rendered.iter().find(|r| r.path == *source)
    }

    fn marking(&self) -> Option<(Option<usize>, &Arc<[Found]>)> {
        let search = self.search.as_ref()?;
        (self.searching.is_some() && search.page == self.page && !search.hits.is_empty())
            .then_some((search.at, &search.hits))
    }

    fn aspect(&self, page: u32) -> Option<(u32, u32)> {
        self.rendered
            .iter()
            .rev()
            .find(|r| r.want.page == page)
            .or(self.rendered.last())
            .map(|r| r.size)
            .filter(|(w, h)| *w > 0 && *h > 0)
    }

    fn shown_width(&self, page: u32, area: (u32, u32)) -> u32 {
        let width = match self.fit {
            Fit::Width => area.0,
            // Whole-page fit uses the window's width until a render gives the aspect ratio.
            Fit::Page => match self.aspect(page) {
                Some((w, h)) => {
                    let fitting = u64::from(area.1) * u64::from(w) / u64::from(h);
                    area.0.min(u32::try_from(fitting).unwrap_or(u32::MAX))
                }
                None => area.0,
            },
            Fit::Zoom(factor) => (area.0 as f32 * factor).round() as u32,
        };
        width.clamp(WIDTH_RANGE.0, WIDTH_RANGE.1)
    }

    fn want(&self, page: u32, area: (u32, u32)) -> Want {
        let aspect = self.aspect(page).unwrap_or(ASSUMED_ASPECT);
        Want {
            page,
            width: render_width(self.shown_width(page, area), aspect),
        }
    }

    /// Keep a prefetch only if the requested page is already cached.
    fn stale(&self, want: Want, next: Option<Want>) -> bool {
        self.rendering.as_ref().is_some_and(|(running, _)| {
            *running != want && !(Some(*running) == next && self.find(want).is_some())
        })
    }

    fn finish_render(&mut self, cancel: &CancelToken) -> bool {
        self.rendering
            .take_if(|(_, running)| running.same(cancel))
            .is_some()
    }

    fn pages(&self) -> Option<u32> {
        match self.count {
            PageCount::Known(n) => Some(n),
            _ => None,
        }
    }

    fn cancel_jobs(&mut self) {
        if let Some((_, cancel)) = self.rendering.take() {
            cancel.cancel();
        }
        if let PageCount::Pending(cancel) = &self.count {
            cancel.cancel();
        }
        self.count = PageCount::Idle;
    }

    fn stop_turn(&mut self, want: Want) {
        self.failed = Some(want);
        if self.page == want.page
            && let Some(shown) = self.shown_render()
        {
            self.page = shown.want.page;
            self.offset = self.shown.as_ref().and_then(|d| d.offset).unwrap_or_default();
            self.aim = None;
        }
    }

    /// Only report foreground failures. A saved place past the end gets one try at page one.
    fn render_failed(&mut self, want: Want) -> bool {
        let requested = self.page == want.page;
        self.stop_turn(want);
        if !requested {
            return false;
        }
        if self.request == Request::Saved && self.shown.is_none() && self.pages().is_none() && want.page > 0 {
            turn_to(self, 0, false);
            return false;
        }
        self.request != Request::Wheel || self.shown.is_none()
    }

    /// A wheel notch can reach the end before the page count arrives.
    fn wheel_turn(&mut self, page: u32, end: bool) -> bool {
        if self.pages().is_none()
            && self.request == Request::Wheel
            && page > self.page
            && self.rendering.is_some()
        {
            return false;
        }
        if let Some(failed) = self.failed
            && failed.page == page
            && self.area.is_some_and(|area| self.want(page, area) == failed)
        {
            return false;
        }
        turn_to(self, page, end);
        self.request = Request::Wheel;
        true
    }

    /// After a failed turn the last hit can be on a different page from the picture.
    fn search_from(&self, needle: &str, backward: bool) -> (u32, Option<usize>) {
        match &self.search {
            Some(s) if s.needle.as_ref() == needle => (s.page, Some(if backward { 0 } else { usize::MAX })),
            _ => (self.page, None),
        }
    }

    fn find(&self, want: Want) -> Option<&Rendered> {
        self.rendered.iter().find(|r| r.want == want)
    }

    fn shown_size(&self) -> Option<(u32, u32)> {
        let shown = self.shown.as_ref()?;
        let size = self.shown_render()?.size;
        Some(match shown.zoom {
            Zoom::Scale(scale) => scaled(size, scale),
            Zoom::Fit => size,
        })
    }

    fn room(&self) -> (u32, u32) {
        match (self.shown_size(), self.area) {
            (Some((w, h)), Some((aw, ah))) if self.fit != Fit::Page => {
                (w.saturating_sub(aw), h.saturating_sub(ah))
            }
            _ => (0, 0),
        }
    }

    fn caption(&self) -> String {
        let count = self.pages().map_or_else(|| String::from("?"), |n| n.to_string());
        let fit = match self.fit {
            Fit::Width => String::from("fit width"),
            Fit::Page => String::from("fit page"),
            Fit::Zoom(factor) => format!("{}%", (factor * 100.0).round()),
        };
        format!("Page {}/{count} · {fit}", self.page + 1)
    }
}

/// Cap the render at the decoder's RGBA and side limits. Wider views scale it up.
fn render_width(width: u32, (w, h): (u32, u32)) -> u32 {
    let (w, h) = (u64::from(w.max(1)), u64::from(h.max(1)));
    let height = |width: u64| (width * h).div_ceil(w);
    let fits = |width: u64| {
        width.max(height(width)) <= u64::from(MAX_SIDE) && width * height(width) * 4 <= MAX_IMAGE_BYTES
    };
    let mut cap = ((MAX_IMAGE_BYTES / 4 * w / h) as f64).sqrt() as u64;
    cap = cap.min(u64::from(MAX_SIDE) * w / h).min(u64::from(MAX_SIDE));
    // Allow for pdftoppm rounding the height up.
    while cap > 1 && !fits(cap) {
        cap -= 1;
    }
    u32::try_from(u64::from(width).min(cap)).unwrap_or(width).max(1)
}

fn scaled(size: (u32, u32), scale: f32) -> (u32, u32) {
    image::decode::shown_size(size, image::Sizing::Scale(scale))
}

#[derive(Debug, Default)]
struct Viewers {
    buffers: HashMap<BufferId, Viewer>,
    left: HashMap<PathBuf, u32>,
    /// PNG names must be unique across buffers.
    count: u64,
}

const COMMANDS: [(&str, StaticPlace, &str, Handler); 17] = [
    (
        "pdf.next_page",
        StaticPlace::Modes(&["pdf"]),
        "In a PDF buffer (a visited PDF file): show the next page.",
        Handler::Sync(next_page),
    ),
    (
        "pdf.previous_page",
        StaticPlace::Modes(&["pdf"]),
        "In a PDF buffer (a visited PDF file): show the previous page.",
        Handler::Sync(previous_page),
    ),
    (
        "pdf.scroll_up",
        StaticPlace::Modes(&["pdf"]),
        "In a PDF buffer (a visited PDF file): scroll the page up by a window, or show the next page \
         from its end.",
        Handler::Sync(scroll_up),
    ),
    (
        "pdf.scroll_down",
        StaticPlace::Modes(&["pdf"]),
        "In a PDF buffer (a visited PDF file): scroll the page down by a window, or show the previous \
         page's end from its top.",
        Handler::Sync(scroll_down),
    ),
    (
        "pdf.next_line",
        StaticPlace::Modes(&["pdf"]),
        "In a PDF buffer (a visited PDF file): scroll the page up by a tenth of the window.",
        Handler::Sync(next_line),
    ),
    (
        "pdf.previous_line",
        StaticPlace::Modes(&["pdf"]),
        "In a PDF buffer (a visited PDF file): scroll the page down by a tenth of the window.",
        Handler::Sync(previous_line),
    ),
    (
        "pdf.scroll_left",
        StaticPlace::Modes(&["pdf"]),
        "In a PDF buffer (a visited PDF file): scroll a page wider than the window left by a tenth of it.",
        Handler::Sync(scroll_left),
    ),
    (
        "pdf.scroll_right",
        StaticPlace::Modes(&["pdf"]),
        "In a PDF buffer (a visited PDF file): scroll a page wider than the window right by a tenth of it.",
        Handler::Sync(scroll_right),
    ),
    (
        "pdf.first_page",
        StaticPlace::Modes(&["pdf"]),
        "In a PDF buffer (a visited PDF file): show the first page.",
        Handler::Sync(first_page),
    ),
    (
        "pdf.last_page",
        StaticPlace::Modes(&["pdf"]),
        "In a PDF buffer (a visited PDF file): show the last page.",
        Handler::Sync(last_page),
    ),
    (
        "pdf.fit_width",
        StaticPlace::Modes(&["pdf"]),
        "In a PDF buffer (a visited PDF file): fit the page to the window's width.",
        Handler::Sync(fit_width),
    ),
    (
        "pdf.fit_page",
        StaticPlace::Modes(&["pdf"]),
        "In a PDF buffer (a visited PDF file): fit the whole page in the window.",
        Handler::Sync(fit_page),
    ),
    (
        "pdf.zoom_in",
        StaticPlace::Modes(&["pdf"]),
        "In a PDF buffer (a visited PDF file): show the page 1.2 times larger.",
        Handler::Sync(zoom_in),
    ),
    (
        "pdf.zoom_out",
        StaticPlace::Modes(&["pdf"]),
        "In a PDF buffer (a visited PDF file): show the page 1.2 times smaller.",
        Handler::Sync(zoom_out),
    ),
    (
        "pdf.zoom_adjust",
        StaticPlace::Modes(&["pdf"]),
        "In a PDF buffer (a visited PDF file), in place of `ui.text_scale_adjust` (its keys and their \
         repeat): show the page larger (+, =), smaller (-) or fitted to the window's width again (0).",
        Handler::Sync(zoom_adjust),
    ),
    (
        "pdf.search_backward",
        StaticPlace::Modes(&["pdf"]),
        "In a PDF buffer (a visited PDF file): ask for a string and mark its hits on the previous page \
         with it, its line in the echo area; an empty answer searches the last string again. While the \
         search lasts it goes to the previous hit without asking.",
        Handler::Async(search_backward),
    ),
    (
        "pdf.search_end",
        StaticPlace::States(&["pdf-search"]),
        "In a PDF buffer during a search (after `pdf.search`, while its keys step from hit to hit): end the \
         search, the page shown clean again.",
        Handler::Sync(search_end),
    ),
];

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    let page = named(reg.editor(), "page");
    reg.mode(major(page))?;
    for (name, place, doc, handler) in COMMANDS {
        reg.command(CommandDef::at(place, name, doc, handler))?;
    }
    reg.command(
        CommandDef::at(
            StaticPlace::Modes(&["pdf"]),
            "pdf.goto_page",
            "In a PDF buffer (a visited PDF file): ask for a page number and show that page.",
            Handler::Sync(goto_page),
        )
        .with_args([ArgSpec::Text {
            prompt: Arc::from("Go to page: "),
            history: None,
            initial: Initial::Empty,
        }]),
    )?;
    reg.command(CommandDef::at(
        StaticPlace::Modes(&["pdf"]),
        "pdf.search",
        "In a PDF buffer (a visited PDF file): ask for a string and mark its hits on the next page with \
         it, its line in the echo area; an empty answer searches the last string again. While the search \
         lasts it goes to the next hit without asking; any other key ends it.",
        Handler::Async(search_forward),
    ))?;
    reg.keymap(SEARCH_MAP);
    define_predicate(reg, SEARCHING, Predicate::Key(searching))?;
    image::add_wheeler(reg, Rc::new(on_wheel));
    let hooks: [(EventKind, crate::EventHandler); 4] = [
        (EventKind::BufferKillQuery, on_kill),
        (EventKind::Exit, on_exit),
        (EventKind::Feature(REVERTED.into()), on_sync),
        (EventKind::BufferSaved, on_sync),
    ];
    for (kind, hook) in hooks {
        reg.on(crate::global_subscription(reg.unit(), kind, false, hook));
    }
    reg.background("pdf", step);
    Ok(())
}

fn major(parent: Option<ModeId>) -> ModeDef {
    ModeDef {
        id: ModeId(0),
        name: Arc::from(MODE),
        kind: ModeKind::Major,
        parent,
        extra_parents: SmallVec::new(),
        lighter: Some(Arc::from("PDF")),
        keymap: KeymapId(0),
        options: Vec::new(),
        detect: Detect {
            files: vec![Arc::from("*.pdf"), Arc::from("*.PDF")],
            ..Detect::default()
        },
        language: None::<LanguageId>,
        initial_state: None,
        setup: Some(Callback::Rust(Rc::new(|cx, args| {
            if let Some(buffer) = args.first().and_then(Value::as_buffer) {
                open(cx, buffer);
            }
            Ok(Value::Nil)
        }))),
        teardown: Some(Callback::Rust(Rc::new(|cx, args| {
            if let Some(buffer) = args.first().and_then(Value::as_buffer) {
                close(cx.editor(), buffer);
            }
            Ok(Value::Nil)
        }))),
        globalize: None,
        owner: UnitId::default(),
        doc: Arc::from(
            "A PDF file shown a page at a time, rendered by poppler's `pdftoppm` (`pdf.program`) and fitted to \
             the window's width. `\\<pdf>\\[pdf.next_page]` and `\\[pdf.previous_page]` turn the page, \
             `\\[pdf.scroll_up]` and `\\[pdf.scroll_down]` scroll it and turn it at its end, \
             `\\[pdf.first_page]` and `\\[pdf.last_page]` go to the first and last page, `\\[pdf.goto_page]` to \
             a page by its number, `\\[pdf.fit_width]` and `\\[pdf.fit_page]` fit it to the width or whole, \
             `\\[pdf.zoom_in]` and `\\[pdf.zoom_out]` zoom (so do the text scale's keys), \
             `\\[pdf.search]` and `\\[pdf.search_backward]` mark a string's hits page by page. The wheel \
             scrolls the page and turns it at its ends. The page a PDF is left at is where it opens next.",
        ),
    }
}

fn file_of(ed: &Editor, buffer: BufferId) -> Option<(PathBuf, FileStamp)> {
    let b = ed.buffers.get(buffer)?;
    let file = b.file.as_ref()?;
    Some((file.path.clone(), FileStamp::of(b)))
}

fn open(cx: &mut Cx<'_>, buffer: BufferId) {
    let Some((path, stamp)) = file_of(cx.editor(), buffer) else {
        return;
    };
    let store = &cx.services().store;
    store.load_places();
    let stored = store
        .places_read()
        .then(|| store.place(&path).map(|(line, _)| line));
    let ed = cx.editor();
    if let Some(b) = ed.buffers.get_mut(buffer) {
        b.flags.insert(BufferFlags::READ_ONLY);
    }
    fold(ed, buffer, "Loading PDF…");
    let viewers = ed.ext.get_or_default::<Viewers>();
    let session = viewers.left.get(&path).copied();
    let (page, request) = match (session, stored) {
        (Some(page), _) | (None, Some(Some(page))) => (page, Request::Saved),
        (None, Some(None)) => (0, Request::Command),
        (None, None) => (0, Request::WaitingForPlace),
    };
    let mut viewer = Viewer::new(page.min(u32::MAX - 1), request);
    viewer.stamp = stamp;
    viewers.buffers.insert(buffer, viewer);
    if request == Request::WaitingForPlace {
        cx.spawn(
            TaskScope::Detached,
            "pdf.place",
            move |core| -> LocalBoxFuture<'static, ()> {
                Box::pin(async move {
                    let store = &core.services().store;
                    let _ = crate::places::place_document(store).read().await;
                    let saved = store.place(&path);
                    let _ = core.update(|cx| {
                        let ed = cx.editor();
                        if file_of(ed, buffer).is_some_and(|(p, _)| p == path)
                            && let Some(viewer) = viewer_mut(ed, buffer)
                            && viewer.request == Request::WaitingForPlace
                        {
                            if let Some((page, _)) = saved {
                                turn_to(viewer, page, false);
                                viewer.request = Request::Saved;
                                update(cx, buffer);
                            } else {
                                viewer.request = Request::Command;
                            }
                        }
                    });
                })
            },
        );
    }
}

fn close(ed: &mut Editor, buffer: BufferId) {
    leave(ed, buffer);
    if let Some(mut viewer) = ed
        .ext
        .get_mut::<Viewers>()
        .and_then(|v| v.buffers.remove(&buffer))
    {
        viewer.cancel_jobs();
        for rendered in viewer.rendered {
            image::withdraw(ed, &rendered.path);
        }
        if let Some((_, _, name)) = viewer.marked {
            image::withdraw(ed, &name);
        }
        if let Some(activity) = viewer.activity {
            activity.clear(ed);
        }
    }
    image::hide(ed, buffer);
    unfold(ed, buffer);
    let raw = sync::state(ed, buffer).is_some_and(FileSync::is_raw);
    if !raw && let Some(b) = ed.buffers.get_mut(buffer) {
        b.flags.remove(BufferFlags::READ_ONLY);
    }
}

fn fold(ed: &mut Editor, buffer: BufferId, message: &str) {
    ed.flush(buffer);
    let ns = ned_core::decor::namespace(ed, FOLD_NAMESPACE);
    let face = ed.reg.faces.id("shadow");
    let Some(b) = ed.buffers.get_mut(buffer) else {
        return;
    };
    let len = b.text().len();
    let text = StyledText::plain(message, face);
    let kind = if len == 0 {
        // A file truncated to zero bytes has no range to fold.
        DecorKind::Inline {
            text,
            side: Side::Before,
            cursor: CursorRel::AfterText,
        }
    } else {
        DecorKind::Fold {
            placeholder: FoldPlaceholder::Row(text),
            reveal: Reveal::Never,
        }
    };
    let fold = Decoration {
        range: 0..len,
        kind,
        priority: 0,
        scope: DecorScope::Buffer,
        gravity: (Gravity::Left, Gravity::Right),
        evaporate: false,
        data: None,
    };
    b.derived().decor.replace(ns, None, vec![fold]);
}

fn unfold(ed: &mut Editor, buffer: BufferId) {
    let ns = ned_core::decor::namespace(ed, FOLD_NAMESPACE);
    if let Some(b) = ed.buffers.get_mut(buffer) {
        b.derived().decor.replace(ns, None, Vec::new());
    }
}

/// Zero-based page for the places store.
pub(crate) fn page(ed: &Editor, buffer: BufferId) -> Option<u32> {
    let viewer = ed.ext.get::<Viewers>()?.buffers.get(&buffer)?;
    Some(viewer.shown_render().map_or(viewer.page, |shown| shown.want.page))
}

fn leave(ed: &mut Editor, buffer: BufferId) -> Option<(PathBuf, (u32, u32))> {
    let page = page(ed, buffer)?;
    let (path, _) = file_of(ed, buffer)?;
    ed.ext.get_or_default::<Viewers>().left.insert(path.clone(), page);
    Some((path, (page, 0)))
}

fn on_kill(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let buffer = match args.first() {
        Some(Value::Map(map)) => map.get("buffer").and_then(Value::as_buffer),
        other => other.and_then(Value::as_buffer),
    };
    if let Some(place) = buffer.and_then(|b| leave(cx.editor(), b)) {
        cx.services().store.keep_places(&[place], SystemTime::now());
    }
    Ok(Value::Bool(true))
}

fn on_exit(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    let ed = cx.editor();
    let buffers: Vec<BufferId> = ed
        .ext
        .get::<Viewers>()
        .map(|v| v.buffers.keys().copied().collect())
        .unwrap_or_default();
    let places: Vec<_> = buffers.into_iter().filter_map(|b| leave(ed, b)).collect();
    cx.services().store.keep_places(&places, SystemTime::now());
    Ok(Value::Nil)
}

fn step(cx: &mut Cx<'_>) {
    let ed = cx.editor();
    let Some(viewers) = ed.ext.get_mut::<Viewers>().filter(|v| !v.buffers.is_empty()) else {
        return;
    };
    let mut gone = Vec::new();
    for (&buffer, viewer) in &mut viewers.buffers {
        // Only a window measured on this turn can request more work.
        viewer.area = None;
        if ed.buffers.get(buffer).is_none() {
            gone.push(buffer);
        }
    }
    let mut paths: Vec<Arc<Path>> = Vec::new();
    let mut ended = Vec::new();
    for buffer in gone {
        if let Some(mut viewer) = viewers.buffers.remove(&buffer) {
            viewer.cancel_jobs();
            paths.extend(viewer.rendered.into_iter().map(|r| r.path));
            paths.extend(viewer.marked.map(|(_, _, name)| name));
            ended.extend(viewer.activity);
        }
    }
    for activity in ended {
        activity.clear(ed);
    }
    for path in paths {
        image::withdraw(ed, &path);
    }
    let Some(viewers) = ed.ext.get::<Viewers>() else {
        return;
    };
    let pdfs: HashSet<BufferId> = viewers.buffers.keys().copied().collect();
    if !ed.views.values().any(|view| pdfs.contains(&view.buffer)) {
        return;
    }
    let focused = ed.focused_frame().and_then(|f| ed.focused_view(f));
    let mut areas: HashMap<BufferId, (u32, u32)> = HashMap::new();
    for (view, buffer, size) in image::text_areas(cx, |b| pdfs.contains(&b)) {
        if Some(view) == focused || !areas.contains_key(&buffer) {
            areas.insert(buffer, size);
        }
    }
    for (buffer, area) in areas {
        if let Some(viewer) = viewer_mut(cx.editor(), buffer) {
            viewer.area = Some(area);
        }
        update(cx, buffer);
    }
}

fn viewer_mut(ed: &mut Editor, buffer: BufferId) -> Option<&mut Viewer> {
    ed.ext.get_mut::<Viewers>()?.buffers.get_mut(&buffer)
}

fn end_activity(ed: &mut Editor, buffer: BufferId) {
    if let Some(activity) = viewer_mut(ed, buffer).and_then(|viewer| viewer.activity.take()) {
        activity.clear(ed);
    }
}

fn next_png_path(ed: &mut Editor) -> Arc<Path> {
    let viewers = ed.ext.get_or_default::<Viewers>();
    viewers.count += 1;
    Arc::from(PathBuf::from(format!("/ned-pdf/{}.png", viewers.count)))
}

/// Invalidate a reload even if no window shows the PDF.
fn on_sync(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(buffer) = args.first().and_then(Value::as_buffer) {
        let _ = sync_viewer(cx.editor(), buffer);
    }
    Ok(Value::Nil)
}

/// Check the buffer itself before accepting a job. Its reload event may still be queued.
fn sync_viewer(ed: &mut Editor, buffer: BufferId) -> Option<&mut Viewer> {
    let b = ed.buffers.get(buffer)?;
    let stamp = FileStamp::of(b);
    let disk_differs = b.ext.get::<FileSync>().is_some_and(FileSync::disk_differs);
    let viewer = viewer_mut(ed, buffer)?;
    // Poppler opens the path itself. Keep the last picture during a conflict.
    if disk_differs {
        viewer.cancel_jobs();
        end_activity(ed, buffer);
        return None;
    }
    if viewer.stamp != stamp {
        let loading = viewer.missing.is_none();
        viewer.stamp = stamp;
        viewer.cancel_jobs();
        viewer.text = None;
        viewer.shown = None;
        viewer.failed = None;
        viewer.words.clear();
        viewer.search = None;
        viewer.aim = None;
        let mut paths: Vec<Arc<Path>> = viewer.rendered.drain(..).map(|r| r.path).collect();
        paths.extend(viewer.marked.take().map(|(_, _, name)| name));
        end_activity(ed, buffer);
        // A resize keeps the old page while rendering. A new file revision must hide it.
        if loading {
            image::hide(ed, buffer);
            fold(ed, buffer, "Loading PDF…");
        }
        for path in &paths {
            image::withdraw(ed, path);
        }
    }
    viewer_mut(ed, buffer)
}

fn update(cx: &mut Cx<'_>, buffer: BufferId) {
    let ed = cx.editor();
    let program = opt(ed, PROGRAM, BufferId::default(), ViewId::default());
    let Some(viewer) = sync_viewer(ed, buffer) else {
        return;
    };
    let Some(area) = viewer.area else {
        return;
    };
    match &viewer.missing {
        Some(missing) if **missing == *program => return,
        Some(_) => {
            // Changing pdftoppm can also change which pdfinfo runs.
            viewer.missing = None;
            viewer.cancel_jobs();
        }
        None => {}
    }
    let count = match &viewer.count {
        PageCount::Idle => true,
        PageCount::Failed { program: tried, .. } => tried != &program,
        PageCount::Pending(_) | PageCount::Known(_) => false,
    };
    let want = viewer.want(viewer.page, area);
    let shown_width = viewer.shown_width(viewer.page, area);
    // Skip prefetch when zoom exceeds the decoder's limits.
    let next =
        (want.page + 1 < viewer.pages().unwrap_or(u32::MAX) && want.width >= shown_width).then_some(Want {
            page: want.page + 1,
            width: want.width,
        });
    if viewer.stale(want, next)
        && let Some((_, cancel)) = viewer.rendering.take()
    {
        cancel.cancel();
        end_activity(ed, buffer);
    }
    let Some(viewer) = viewer_mut(ed, buffer) else {
        return;
    };
    let start = if let Some(rendered) = viewer.find(want) {
        let (size, render, png) = (rendered.size, Arc::clone(&rendered.path), rendered.png.clone());
        let source = marked_source(ed, buffer, render, png, size);
        let Some(viewer) = viewer_mut(ed, buffer) else {
            return;
        };
        if matches!(viewer.request, Request::Saved | Request::Wheel) {
            viewer.request = Request::Command;
        }
        let display = place(viewer, area, size, shown_width, source);
        if viewer.shown.as_ref() != Some(&display) {
            viewer.shown = Some(display.clone());
            image::show(ed, buffer, display);
            unfold(ed, buffer);
        }
        viewer_mut(ed, buffer).and_then(|viewer| {
            next.filter(|n| {
                viewer.rendering.is_none() && viewer.find(*n).is_none() && viewer.failed != Some(*n)
            })
        })
    } else {
        (viewer.rendering.is_none() && viewer.failed != Some(want)).then_some(want)
    };
    if (count || start.is_some())
        && let Some(file) = ed.buffers.get(buffer).and_then(|b| b.file.as_ref())
    {
        let path = file.path.clone();
        if count {
            start_count(cx, buffer, path.clone(), program);
        }
        if let Some(want) = start {
            start_render(cx, buffer, want, path);
        }
    }
    let Some(viewer) = viewer_mut(cx.editor(), buffer) else {
        return;
    };
    if viewer
        .rendering
        .as_ref()
        .is_some_and(|(running, _)| *running == want)
    {
        if viewer.activity.is_none() {
            let activity = ned_core::redisplay::modeline::WorkerActivity::begin(
                cx,
                format!("Rendering PDF page {}", want.page + 1),
                Some("keyboard.quit_dwim"),
            );
            if let Some(viewer) = viewer_mut(cx.editor(), buffer) {
                viewer.activity = Some(activity);
            }
        }
    } else {
        end_activity(cx.editor(), buffer);
    }
}

fn marked_source(
    ed: &mut Editor,
    buffer: BufferId,
    render: Arc<Path>,
    png: Bytes,
    size: (u32, u32),
) -> Arc<Path> {
    let Some(viewer) = viewer_mut(ed, buffer) else {
        return render;
    };
    let what = viewer.marking().map(|(at, hits)| (at, Arc::clone(hits)));
    let page = viewer.page;
    let words = viewer.words.get(&page).cloned();
    let (Some((at, hits)), Some(words)) = (what, words) else {
        if let Some((_, _, name)) = viewer.marked.take() {
            image::withdraw(ed, &name);
        }
        return render;
    };
    if let Some((r, w, name)) = &viewer.marked
        && *r == render
        && *w == (page, at)
    {
        return Arc::clone(name);
    }
    let current = hit_colours(ed, crate::isearch::CURRENT_FACE);
    let others = hit_colours(ed, crate::isearch::LAZY_FACE);
    let marks = marks(&words, &hits, at, size, (current, others));
    let name = next_png_path(ed);
    image::provide_marked(ed, Arc::clone(&name), Arc::clone(&render), png, marks.into());
    let Some(viewer) = viewer_mut(ed, buffer) else {
        return render;
    };
    if let Some((_, _, old)) = viewer.marked.replace((render, (page, at), Arc::clone(&name))) {
        image::withdraw(ed, &old);
    }
    name
}

/// Swap dark theme colours so highlights stand out on white paper.
fn hit_colours(ed: &mut Editor, face: &str) -> Colours {
    // `ui.minimum_contrast` assumes the theme's background, not the PDF page.
    let Some(style) = ed
        .reg
        .faces
        .id(face)
        .map(|id| ned_core::face::theme_style(ed, id))
    else {
        return FALLBACK_HIT;
    };
    let Some(bg) = style.bg else {
        return FALLBACK_HIT;
    };
    let (bg, fg) = ([bg.r, bg.g, bg.b], [style.fg.r, style.fg.g, style.fg.b]);
    let dark = ed
        .reg
        .faces
        .id("default")
        .and_then(|id| ned_core::face::face_style(ed, id))
        .and_then(|(d, _)| d.bg.map(|b| ([b.r, b.g, b.b], [d.fg.r, d.fg.g, d.fg.b])))
        .is_some_and(|(back, text)| luminance(back) < luminance(text));
    paper_and_ink(bg, fg, dark)
}

fn paper_and_ink(bg: [u8; 3], fg: [u8; 3], dark: bool) -> Colours {
    if dark { (fg, bg) } else { (bg, fg) }
}

/// Rec. 601 lightness, 0 to 255.
fn luminance([r, g, b]: [u8; 3]) -> u32 {
    (299 * u32::from(r) + 587 * u32::from(g) + 114 * u32::from(b)) / 1000
}

fn place(viewer: &mut Viewer, area: (u32, u32), size: (u32, u32), width: u32, source: Arc<Path>) -> Display {
    let zoom = if width > size.0 {
        Zoom::Scale(width as f32 / size.0.max(1) as f32)
    } else if viewer.fit == Fit::Page {
        Zoom::Fit
    } else {
        Zoom::Scale(1.0)
    };
    let shown = match zoom {
        Zoom::Scale(scale) => scaled(size, scale),
        Zoom::Fit => size,
    };
    let room = (shown.0.saturating_sub(area.0), shown.1.saturating_sub(area.1));
    if let Some([left, top, right, bottom]) = viewer.aim.take() {
        let at = |side: u32, fraction: f32| (side as f32 * fraction.clamp(0.0, 1.0)) as u32;
        let (top, bottom) = (at(shown.1, top), at(shown.1, bottom));
        if top < viewer.offset.1 || bottom > viewer.offset.1.saturating_add(area.1) {
            viewer.offset.1 = top.saturating_sub(area.1 / 3);
        }
        let (left, right) = (at(shown.0, left), at(shown.0, right));
        if right - left < shown.0
            && (left < viewer.offset.0 || right > viewer.offset.0.saturating_add(area.0))
        {
            viewer.offset.0 = (left + right).div_ceil(2).saturating_sub(area.0 / 2);
        }
    }
    viewer.offset = (viewer.offset.0.min(room.0), viewer.offset.1.min(room.1));
    let fitted = viewer.fit == Fit::Page;
    Display {
        stamp: None,
        zoom,
        turns: 0,
        offset: (!fitted).then_some(viewer.offset),
        caption: Some(Arc::from(viewer.caption())),
        ..Display::fit(source)
    }
}

#[derive(Debug)]
enum ToolError {
    Missing(String),
    Failed(String),
    Cancelled,
}

fn sibling(pdftoppm: &OsStr, tool: &str) -> OsString {
    if tool == PDFTOPPM {
        return pdftoppm.to_owned();
    }
    match Path::new(pdftoppm).parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.join(tool).into_os_string(),
        _ => OsString::from(tool),
    }
}

/// The job's directory selects the host. Poppler opens the file there, even if its name starts with `-`.
fn tool_args(
    tool: &str,
    path: &Path,
    mut args: Vec<OsString>,
) -> Result<(PathBuf, Vec<OsString>), ToolError> {
    let dir = ssh::parent(path).unwrap_or_else(|| path.to_path_buf());
    let remote = ssh::is_remote(path)
        .then(|| ssh::RemoteName::operand(path))
        .transpose()
        .map_err(|err| ToolError::Failed(err.to_string()))?;
    let source = remote.as_ref().map_or(path, ssh::RemoteName::path);
    let mut file = OsString::from("./");
    file.push(source.file_name().unwrap_or_default());
    args.push(file);
    if tool == "pdftotext" {
        args.push("-".into());
    }
    Ok((dir, args))
}

async fn run_tool(
    core: &AsyncCx,
    buffer: BufferId,
    tool: &str,
    args: Vec<OsString>,
    path: &Path,
    cancel: CancelToken,
) -> Result<ned_proc::Finished, ToolError> {
    let (dir, args) = tool_args(tool, path, args)?;
    let jobs = core.services().jobs.clone();
    let program = sibling(&jobs.program(OsStr::new(PDFTOPPM)), tool);
    let shown = program.to_string_lossy().into_owned();
    let spec = JobSpec {
        program,
        args,
        cwd: dir,
        context: ChildContext::Job,
        extra_env: Vec::new(),
        io: JobIo::Pipes {
            stdin: false,
            // One sentinel byte distinguishes excess output from a truncated diagnostic.
            stdout: Capture::Collect {
                limit: OUTPUT_LIMIT + 1,
            },
            stderr: Capture::Collect { limit: 64 << 10 },
        },
        input: None,
        label: format!("{shown} (pdf)"),
        session: Session::Group,
        owner: Owner::Buffer(buffer),
        kill: KillPolicy::immediate(),
        cancel: cancel.clone(),
        query_on_exit: false,
    };
    match jobs.run(spec).await {
        Ok(_) if cancel.is_cancelled() => Err(ToolError::Cancelled),
        Ok(finished) if finished.exit.success() && finished.stdout.len() > OUTPUT_LIMIT => Err(
            ToolError::Failed(format!("{shown}: output exceeds {OUTPUT_LIMIT} bytes")),
        ),
        Ok(finished) if finished.exit.success() => Ok(finished),
        Ok(finished) => {
            let why = String::from_utf8_lossy(&finished.stderr);
            let why = why.lines().rfind(|l| !l.trim().is_empty()).unwrap_or("failed");
            Err(ToolError::Failed(format!("{shown}: {}", why.trim())))
        }
        Err(JobError::Spawn {
            kind: ErrorKind::NotFound,
            ..
        }) => Err(ToolError::Missing(shown)),
        Err(_) if cancel.is_cancelled() => Err(ToolError::Cancelled),
        Err(err) => Err(ToolError::Failed(format!("{shown}: {err}"))),
    }
}

fn start_render(cx: &mut Cx<'_>, buffer: BufferId, want: Want, path: PathBuf) {
    let cancel = CancelToken::quit_scoped(&cx.services().interrupt.quit);
    if let Some(viewer) = viewer_mut(cx.editor(), buffer) {
        viewer.rendering = Some((want, cancel.clone()));
    }
    let page = (want.page + 1).to_string();
    let args: Vec<OsString> = vec![
        "-png".into(),
        "-f".into(),
        page.clone().into(),
        "-l".into(),
        page.into(),
        "-singlefile".into(),
        "-scale-to-x".into(),
        want.width.to_string().into(),
        "-scale-to-y".into(),
        "-1".into(),
    ];
    cx.spawn(
        TaskScope::Detached,
        "pdf.render",
        move |core| -> LocalBoxFuture<'static, ()> {
            Box::pin(async move {
                let made = run_tool(&core, buffer, PDFTOPPM, args, &path, cancel.clone()).await;
                let _ = core.update(|cx| rendered(cx, buffer, want, &cancel, made));
            })
        },
    );
}

fn png_size(bytes: &[u8]) -> Option<(u32, u32)> {
    let header = bytes.get(..24)?;
    if header[..8] != *b"\x89PNG\r\n\x1a\n" || header[12..16] != *b"IHDR" {
        return None;
    }
    let side = |at: usize| u32::from_be_bytes([header[at], header[at + 1], header[at + 2], header[at + 3]]);
    Some((side(16), side(20)))
}

fn rendered(
    cx: &mut Cx<'_>,
    buffer: BufferId,
    want: Want,
    cancel: &CancelToken,
    made: Result<ned_proc::Finished, ToolError>,
) {
    let ed = cx.editor();
    let program = opt(ed, PROGRAM, BufferId::default(), ViewId::default());
    let Some(viewer) = sync_viewer(ed, buffer) else {
        return;
    };
    if !viewer.finish_render(cancel) {
        return;
    }
    end_activity(ed, buffer);
    let Some(viewer) = viewer_mut(ed, buffer) else {
        return;
    };
    let made = made.and_then(|finished| {
        let size =
            png_size(&finished.stdout).ok_or_else(|| ToolError::Failed("pdftoppm gave no PNG".into()))?;
        Ok((finished.stdout, size))
    });
    match made {
        Ok((png, size)) => {
            let path = next_png_path(ed);
            let bytes = png.len();
            image::provide(ed, Arc::clone(&path), png.clone());
            let Some(viewer) = viewer_mut(ed, buffer) else {
                return;
            };
            viewer.rendered.push(Rendered {
                want,
                path,
                png,
                size,
                bytes,
            });
            let dropped = evict(viewer);
            for path in dropped {
                image::withdraw(ed, &path);
            }
        }
        Err(ToolError::Missing(shown)) => {
            viewer.missing = Some(program);
            viewer.shown = None;
            let message = missing_message(&shown);
            image::hide(ed, buffer);
            if let Some(b) = ed.buffers.get_mut(buffer) {
                b.flags.insert(BufferFlags::READ_ONLY);
            }
            fold(
                ed,
                buffer,
                &format!("{shown} is not installed: install poppler or set pdf.program"),
            );
            // Move cursors to the start so the placeholder is visible from the top.
            for view in ed.views.values_mut().filter(|v| v.buffer == buffer) {
                view.sels.set(
                    0,
                    Selection {
                        head: 0,
                        mark: None,
                        goal: None,
                    },
                );
            }
            ed.message(message);
            return;
        }
        Err(ToolError::Failed(why)) => {
            if viewer.render_failed(want) {
                if viewer.shown.is_none() {
                    fold(ed, buffer, &why);
                }
                ed.message(why);
            }
        }
        Err(ToolError::Cancelled) => {
            viewer.stop_turn(want);
            if viewer.shown.is_none() {
                fold(ed, buffer, "PDF rendering cancelled");
            }
            return;
        }
    }
    update(cx, buffer);
}

fn missing_message(program: &str) -> String {
    format!(
        "Showing a PDF needs poppler's pdftoppm, and {program} is not installed: install poppler \
         (poppler-utils on Debian and Ubuntu, poppler on Arch, Fedora and Homebrew) or set pdf.program"
    )
}

/// Keep the visible page and the newest render even when over budget.
fn evict(viewer: &mut Viewer) -> Vec<Arc<Path>> {
    let shown = viewer.shown_render().map(|r| Arc::clone(&r.path));
    let mut total: usize = viewer.rendered.iter().map(|r| r.bytes).sum();
    let mut dropped = Vec::new();
    let mut at = 0;
    while total > KEPT_BYTES && at + 1 < viewer.rendered.len() {
        if shown.as_ref() == Some(&viewer.rendered[at].path) {
            at += 1;
            continue;
        }
        let gone = viewer.rendered.remove(at);
        total -= gone.bytes;
        dropped.push(gone.path);
    }
    dropped
}

fn start_count(cx: &mut Cx<'_>, buffer: BufferId, path: PathBuf, program: Arc<str>) {
    let Some(viewer) = viewer_mut(cx.editor(), buffer) else {
        return;
    };
    let cancel = CancelToken::detached();
    viewer.count = PageCount::Pending(cancel.clone());
    cx.spawn(
        TaskScope::Detached,
        "pdf.count",
        move |core| -> LocalBoxFuture<'static, ()> {
            Box::pin(async move {
                let info = run_tool(&core, buffer, "pdfinfo", Vec::new(), &path, cancel.clone());
                // Dropping Jobs::run on timeout stops the process group.
                let timeout = RealClock.sleep(COUNT_TIMEOUT);
                let result = match future::select(std::pin::pin!(info), timeout).await {
                    Either::Left((Ok(f), _)) => page_count(&String::from_utf8_lossy(&f.stdout))
                        .ok_or_else(|| "pdfinfo returned no valid page count".to_owned()),
                    Either::Left((Err(ToolError::Missing(name)), _)) => {
                        Err(format!("{name} is not installed"))
                    }
                    Either::Left((Err(ToolError::Failed(why)), _)) => Err(why),
                    Either::Left((Err(ToolError::Cancelled), _)) => Err("pdfinfo was cancelled".to_owned()),
                    Either::Right(_) => Err(format!(
                        "pdfinfo timed out after {} seconds",
                        COUNT_TIMEOUT.as_secs()
                    )),
                };
                let _ = core.update(|cx| counted(cx, buffer, &cancel, program, result));
            })
        },
    );
}

fn page_count(info: &str) -> Option<u32> {
    info.lines()
        .find_map(|line| line.strip_prefix("Pages:"))
        .and_then(|n| n.trim().parse().ok())
        .filter(|&n| n > 0)
}

fn counted(
    cx: &mut Cx<'_>,
    buffer: BufferId,
    cancel: &CancelToken,
    program: Arc<str>,
    result: Result<u32, String>,
) {
    let Some(viewer) = sync_viewer(cx.editor(), buffer) else {
        return;
    };
    if !matches!(&viewer.count, PageCount::Pending(running) if running.same(cancel)) {
        return;
    }
    viewer.count = match result {
        Ok(pages) => {
            viewer.page = viewer.page.min(pages.saturating_sub(1));
            PageCount::Known(pages)
        }
        Err(reason) => PageCount::Failed { program, reason },
    };
    update(cx, buffer);
}

fn viewer_of<'a>(ed: &'a mut Editor, inv: &Invocation) -> Result<&'a mut Viewer, CmdError> {
    viewer_mut(ed, inv.buffer).ok_or_else(|| CmdError::user("This buffer shows no PDF"))
}

fn turn_to(viewer: &mut Viewer, page: u32, end: bool) {
    viewer.request = Request::Command;
    let page = page.min(u32::MAX - 1);
    let page = viewer.pages().map_or(page, |n| page.min(n.saturating_sub(1)));
    if viewer.page != page {
        viewer.search = None;
    }
    viewer.page = page;
    if viewer.failed.is_some_and(|want| want.page == viewer.page) {
        viewer.failed = None;
    }
    viewer.offset.1 = if end { u32::MAX } else { 0 };
    viewer.aim = None;
}

fn changed(cx: &mut Cx<'_>, inv: &Invocation) -> CmdResult {
    update(cx, inv.buffer);
    Ok(())
}

fn next_page(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let viewer = viewer_of(cx.editor(), inv)?;
    if viewer.page + 1 >= viewer.pages().unwrap_or(u32::MAX) {
        return Err(CmdError::user("Last page"));
    }
    turn_to(viewer, viewer.page + 1, false);
    changed(cx, inv)
}

fn previous_page(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let viewer = viewer_of(cx.editor(), inv)?;
    let Some(page) = viewer.page.checked_sub(1) else {
        return Err(CmdError::user("First page"));
    };
    turn_to(viewer, page, false);
    changed(cx, inv)
}

fn first_page(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    turn_to(viewer_of(cx.editor(), inv)?, 0, false);
    changed(cx, inv)
}

fn last_page(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let viewer = viewer_of(cx.editor(), inv)?;
    let n = match &viewer.count {
        PageCount::Known(n) => *n,
        PageCount::Failed { reason, .. } => {
            let error = CmdError::user(reason.clone());
            // Count independently of the renderer. Both tools may have been installed
            // at the same paths since the last attempt.
            let ed = cx.editor();
            if let Some((path, _)) = file_of(ed, inv.buffer)
                && let Some(viewer) = sync_viewer(ed, inv.buffer)
                && viewer.area.is_some()
            {
                viewer.missing = None;
                let program = opt(ed, PROGRAM, BufferId::default(), ViewId::default());
                start_count(cx, inv.buffer, path, program);
            }
            return Err(error);
        }
        PageCount::Idle | PageCount::Pending(_) => {
            return Err(CmdError::user("The page count is not known yet"));
        }
    };
    viewer.missing = None;
    turn_to(viewer, n.saturating_sub(1), false);
    changed(cx, inv)
}

fn goto_page(cx: &mut Cx<'_>, inv: &Invocation, args: &Args) -> CmdResult {
    let number = match args.get(0) {
        Some(ArgValue::Number(n)) => Some(*n),
        Some(ArgValue::Text(text)) => text.trim().parse().ok(),
        _ => None,
    }
    .filter(|n| (1..=i64::from(u32::MAX)).contains(n))
    .ok_or_else(|| CmdError::user("Not a page number"))?;
    let viewer = viewer_of(cx.editor(), inv)?;
    if let Some(n) = viewer.pages()
        && number > i64::from(n)
    {
        return Err(CmdError::user(format!("The PDF has {n} pages")));
    }
    turn_to(viewer, u32::try_from(number - 1).unwrap_or(u32::MAX), false);
    changed(cx, inv)
}

fn window_height(viewer: &Viewer) -> u32 {
    viewer.area.map_or(0, |a| a.1)
}

fn scroll_up(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let viewer = viewer_of(cx.editor(), inv)?;
    let room = viewer.room().1;
    if viewer.offset.1 < room {
        let step = window_height(viewer) * 9 / 10;
        viewer.offset.1 = (viewer.offset.1 + step.max(1)).min(room);
    } else if viewer.page + 1 >= viewer.pages().unwrap_or(u32::MAX) {
        return Err(CmdError::user("End of the PDF"));
    } else {
        turn_to(viewer, viewer.page + 1, false);
    }
    changed(cx, inv)
}

fn scroll_down(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let viewer = viewer_of(cx.editor(), inv)?;
    if viewer.offset.1 > 0 && viewer.room().1 > 0 {
        let step = window_height(viewer) * 9 / 10;
        viewer.offset.1 = viewer.offset.1.min(viewer.room().1).saturating_sub(step.max(1));
    } else if viewer.page == 0 {
        return Err(CmdError::user("Beginning of the PDF"));
    } else {
        turn_to(viewer, viewer.page - 1, true);
    }
    changed(cx, inv)
}

fn nudge(cx: &mut Cx<'_>, inv: &Invocation, (x, y): (i8, i8)) -> CmdResult {
    let viewer = viewer_of(cx.editor(), inv)?;
    let (room, area) = (viewer.room(), viewer.area.unwrap_or_default());
    let shift = |at: u32, way: i8, side: u32, room: u32| match way {
        1 => (at.min(room) + (side / LINE_STEP).max(1)).min(room),
        -1 => at.min(room).saturating_sub((side / LINE_STEP).max(1)),
        _ => at,
    };
    viewer.offset = (
        shift(viewer.offset.0, x, area.0, room.0),
        shift(viewer.offset.1, y, area.1, room.1),
    );
    changed(cx, inv)
}

fn next_line(cx: &mut Cx<'_>, inv: &Invocation, args: &Args) -> CmdResult {
    let viewer = viewer_of(cx.editor(), inv)?;
    if viewer.offset.1 >= viewer.room().1 {
        return scroll_up(cx, inv, args);
    }
    nudge(cx, inv, (0, 1))
}

fn previous_line(cx: &mut Cx<'_>, inv: &Invocation, args: &Args) -> CmdResult {
    let viewer = viewer_of(cx.editor(), inv)?;
    if viewer.offset.1.min(viewer.room().1) == 0 {
        return scroll_down(cx, inv, args);
    }
    nudge(cx, inv, (0, -1))
}

fn scroll_left(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    nudge(cx, inv, (-1, 0))
}

fn scroll_right(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    nudge(cx, inv, (1, 0))
}

fn refit(cx: &mut Cx<'_>, inv: &Invocation, fit: impl FnOnce(&Viewer) -> Fit) -> CmdResult {
    let viewer = viewer_of(cx.editor(), inv)?;
    viewer.fit = fit(viewer);
    viewer.offset.0 = 0;
    changed(cx, inv)
}

fn fit_width(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    refit(cx, inv, |_| Fit::Width)
}

fn fit_page(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    refit(cx, inv, |_| Fit::Page)
}

fn factor(viewer: &Viewer) -> f32 {
    match (viewer.fit, viewer.area) {
        (Fit::Zoom(factor), _) => factor,
        (Fit::Page, Some(area)) if area.0 > 0 => viewer.shown_width(viewer.page, area) as f32 / area.0 as f32,
        (Fit::Width | Fit::Page, _) => 1.0,
    }
}

fn zoom_in(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    refit(cx, inv, |viewer| zoomed(factor(viewer) * ZOOM_STEP))
}

fn zoom_out(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    refit(cx, inv, |viewer| smaller(factor(viewer)))
}

/// A tall page fitted whole can already be below the minimum zoom.
fn smaller(factor: f32) -> Fit {
    if factor <= ZOOM_RANGE.0 {
        Fit::Zoom(factor)
    } else {
        zoomed(factor / ZOOM_STEP)
    }
}

fn zoomed(factor: f32) -> Fit {
    let factor = factor.clamp(ZOOM_RANGE.0, ZOOM_RANGE.1);
    if (factor - 1.0).abs() < 0.01 {
        Fit::Width
    } else {
        Fit::Zoom(factor)
    }
}

fn search_forward(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move { search(&core, &inv, false).await })
}

fn search_backward(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move { search(&core, &inv, true).await })
}

#[derive(Debug, PartialEq, Eq)]
struct Hit {
    page: u32,
    line: usize,
    lines: usize,
    text: String,
    wrapped: bool,
}

async fn search(core: &AsyncCx, inv: &Invocation, backward: bool) -> CmdResult {
    let (file, last, cached, lasting) = core.read(|r| {
        let ed = r.editor();
        let viewer = ed.ext.get::<Viewers>().and_then(|v| v.buffers.get(&inv.buffer));
        let lasting = viewer
            .and_then(|v| v.searching)
            .is_some_and(|id| is_active(ed, id));
        (
            file_of(ed, inv.buffer),
            viewer.and_then(|v| v.needle.clone()),
            viewer.map(|v| (v.stamp, v.text.clone())),
            lasting,
        )
    })?;
    let Some((stamp, text)) = cached else {
        return Err(CmdError::user("This buffer shows no PDF"));
    };
    let (path, _) = file.ok_or_else(|| CmdError::user("This buffer visits no file"))?;
    let needle: Arc<str> = match last.clone().filter(|_| lasting) {
        Some(needle) => needle,
        None => ask_needle(core, inv, backward, last).await?,
    };
    let activity =
        ned_core::redisplay::modeline::RunningActivity::begin(core, "pdf", "Searching PDF".to_owned())?;
    let current = |ed: &Editor| -> CmdResult {
        crate::stale::check_view(ed, inv)?;
        if sync::state(ed, inv.buffer).is_some_and(FileSync::disk_differs)
            || !file_of(ed, inv.buffer).is_some_and(|(p, s)| p == path && s == stamp)
            || !ed
                .ext
                .get::<Viewers>()
                .and_then(|v| v.buffers.get(&inv.buffer))
                .is_some_and(|v| v.stamp == stamp)
        {
            return Err(CmdError::Cancelled);
        }
        Ok(())
    };
    core.read(|r| current(r.editor()))??;
    let pages = match text {
        Some(pages) => pages,
        None => {
            let args = vec!["-layout".into()];
            let text = tool_output(core, inv, "pdftotext", args, &path).await?;
            let pages: Arc<[String]> = activity
                .wait(
                    inv,
                    core.services()
                        .cpu
                        .run(ned_base::Prio::Interactive, inv.cancel.clone(), move |_| {
                            split_pages(&String::from_utf8_lossy(&text)).into()
                        }),
                )
                .await??;
            core.update(|cx| {
                if let Some(viewer) = sync_viewer(cx.editor(), inv.buffer)
                    && viewer.stamp == stamp
                {
                    viewer.text = Some(Arc::clone(&pages));
                }
            })?;
            pages
        }
    };
    let next = core.update(|cx| {
        current(cx.editor())?;
        let viewer = viewer_of(cx.editor(), inv)?;
        viewer.needle = Some(Arc::clone(&needle));
        if let Some(search) = viewer
            .search
            .as_mut()
            .filter(|s| s.needle == needle && s.page == viewer.page)
            && let Some(at) = search.at
        {
            let step = if backward {
                at.checked_sub(1)
            } else {
                Some(at + 1).filter(|n| *n < search.hits.len())
            };
            if let Some(at) = step {
                search.at = Some(at);
                let found = search.hits[at].clone();
                show_hit(cx, inv.buffer, &found, None, false);
                return Ok(None);
            }
        }
        Ok::<_, CmdError>(Some(viewer.search_from(&needle, backward)))
    })??;
    let Some(from) = next else {
        return Ok(());
    };
    let query = needle.clone();
    let hit = activity
        .wait(
            inv,
            core.services()
                .cpu
                .run(ned_base::Prio::Interactive, inv.cancel.clone(), move |cancel| {
                    find_cancellable(&pages, &query, from, backward, cancel)
                }),
        )
        .await??
        .ok_or_else(|| CmdError::user(format!("No page has “{needle}”")))?;
    core.read(|r| current(r.editor()))??;
    let cached = core.read(|r| {
        r.editor()
            .ext
            .get::<Viewers>()
            .and_then(|v| v.buffers.get(&inv.buffer))
            .and_then(|v| v.words.get(&hit.page).cloned())
    })?;
    let words = match cached {
        Some(words) => words,
        None => {
            let page = (hit.page + 1).to_string();
            let args = vec![
                "-bbox-layout".into(),
                "-f".into(),
                page.clone().into(),
                "-l".into(),
                page.into(),
            ];
            let xml = tool_output(core, inv, "pdftotext", args, &path).await?;
            let words = activity
                .wait(
                    inv,
                    core.services()
                        .cpu
                        .run(ned_base::Prio::Interactive, inv.cancel.clone(), move |_| {
                            Arc::new(parse_words(&String::from_utf8_lossy(&xml)))
                        }),
                )
                .await??;
            core.update(|cx| {
                if let Some(viewer) = sync_viewer(cx.editor(), inv.buffer)
                    && viewer.stamp == stamp
                {
                    viewer.words.insert(hit.page, Arc::clone(&words));
                }
            })?;
            words
        }
    };
    let query = needle.clone();
    let found: Arc<[Found]> = activity
        .wait(
            inv,
            core.services()
                .cpu
                .run(ned_base::Prio::Interactive, inv.cancel.clone(), move |_| {
                    hits(&words, &query).into()
                }),
        )
        .await??;
    core.update(|cx| {
        current(cx.editor())?;
        let viewer = viewer_of(cx.editor(), inv)?;
        let at = (!found.is_empty()).then(|| if backward { found.len() - 1 } else { 0 });
        turn_to(viewer, hit.page, false);
        viewer.search = Some(Search {
            needle: Arc::clone(&needle),
            page: hit.page,
            hits: Arc::clone(&found),
            at,
        });
        lasts(cx, inv.buffer);
        match at {
            Some(at) => show_hit(cx, inv.buffer, &found[at], None, hit.wrapped),
            None => show_hit(cx, inv.buffer, &Found::default(), Some(&hit), hit.wrapped),
        }
        Ok(())
    })?
}

async fn ask_needle(
    core: &AsyncCx,
    inv: &Invocation,
    backward: bool,
    last: Option<Arc<str>>,
) -> Result<Arc<str>, CmdError> {
    let spec = ArgSpec::Text {
        prompt: Arc::from(if backward {
            "Search the PDF backward: "
        } else {
            "Search the PDF: "
        }),
        history: Some(Arc::from(HISTORY)),
        initial: Initial::Empty,
    };
    let asker = Asker::of(inv);
    let answer = match &last {
        Some(last) => prompt::ask_with_default(core, asker, &spec, last).await?,
        None => prompt::ask(core, asker, &spec, None).await?,
    };
    match answer {
        ArgValue::Text(text) if !text.is_empty() => Ok(text),
        _ => last.ok_or_else(|| CmdError::user("Nothing to search for")),
    }
}

async fn tool_output(
    core: &AsyncCx,
    inv: &Invocation,
    tool: &str,
    args: Vec<OsString>,
    path: &Path,
) -> Result<Bytes, CmdError> {
    match run_tool(core, inv.buffer, tool, args, path, inv.cancel.clone()).await {
        Ok(finished) => Ok(finished.stdout),
        Err(ToolError::Missing(shown)) => Err(CmdError::user(format!(
            "Searching a PDF needs poppler's {tool}, and {shown} is not installed"
        ))),
        Err(ToolError::Failed(why)) => Err(CmdError::user(why)),
        Err(ToolError::Cancelled) => Err(CmdError::Cancelled),
    }
}

fn show_hit(cx: &mut Cx<'_>, buffer: BufferId, found: &Found, line: Option<&Hit>, wrapped: bool) {
    let ed = cx.editor();
    let Some(viewer) = viewer_mut(ed, buffer) else {
        return;
    };
    let words = viewer.words.get(&viewer.page).cloned();
    let (aim, text) = match (line, words) {
        (Some(hit), _) => {
            let at = hit.line as f32 / hit.lines.max(1) as f32;
            ([0.0, at, 1.0, at], hit.text.trim().to_owned())
        }
        (None, Some(words)) => (aim_of(&words, found), line_text(&words, found.line)),
        (None, None) => return,
    };
    viewer.aim = Some(aim);
    let count = viewer
        .pages()
        .map_or_else(|| String::from("?"), |n| n.to_string());
    let wrapped = if wrapped { "Wrapped: " } else { "" };
    let message = format!("{wrapped}page {}/{count}: {text}", viewer.page + 1);
    update(cx, buffer);
    cx.editor().message(message);
}

fn lasts(cx: &mut Cx<'_>, buffer: BufferId) {
    let ed = cx.editor();
    if viewer_mut(ed, buffer)
        .and_then(|v| v.searching)
        .is_some_and(|id| is_active(ed, id))
    {
        return;
    }
    let Some(keymap) = ed.reg.keymaps.id(SEARCH_MAP) else {
        return;
    };
    let id = push_transient(
        cx,
        Transient {
            keymap,
            keep: Keep::WhileInMap,
            timeout: None,
            on_exit: Some(Callback::Rust(Rc::new(move |cx: &mut Cx<'_>, _: &[Value]| {
                ended(cx, buffer);
                Ok(Value::Nil)
            }))),
            echo: None,
        },
    );
    if let Some(viewer) = viewer_mut(cx.editor(), buffer) {
        viewer.searching = Some(id);
    }
}

const SEARCHING: &str = "pdf.searching";

/// Keys in another buffer end the search and run that buffer's own bindings.
fn searching(k: &KeyCtx<'_>) -> bool {
    let ed = k.editor();
    ed.ext
        .get::<Viewers>()
        .and_then(|v| v.buffers.get(&k.buffer()))
        .and_then(|v| v.searching)
        .is_some_and(|id| is_active(ed, id))
}

fn ended(cx: &mut Cx<'_>, buffer: BufferId) {
    let Some(viewer) = viewer_mut(cx.editor(), buffer) else {
        return;
    };
    viewer.searching = None;
    viewer.search = None;
    update(cx, buffer);
}

fn search_end(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let id = viewer_of(cx.editor(), inv)?.searching;
    match id {
        Some(id) => {
            pop_transient(cx, id);
            Ok(())
        }
        None => Err(CmdError::user("No PDF search to end")),
    }
}

/// `pdftotext` ends each page with a form feed, including the last page.
fn split_pages(text: &str) -> Vec<String> {
    let mut pages: Vec<String> = text.split('\u{c}').map(str::to_owned).collect();
    if pages.last().is_some_and(|p| p.trim().is_empty()) && pages.len() > 1 {
        pages.pop();
    }
    pages
}

#[cfg(test)]
fn find(pages: &[String], needle: &str, from: (u32, Option<usize>), backward: bool) -> Option<Hit> {
    find_cancellable(pages, needle, from, backward, &CancelToken::never())
}

fn find_cancellable(
    pages: &[String],
    needle: &str,
    from: (u32, Option<usize>),
    backward: bool,
    cancel: &CancelToken,
) -> Option<Hit> {
    let fold = !needle.chars().any(char::is_uppercase);
    let wanted = needle
        .split_whitespace()
        .map(|word| folded(word, fold))
        .collect::<Vec<_>>()
        .join(" ");
    if wanted.is_empty() {
        return None;
    }
    let first = usize::try_from(from.0).ok()?.min(pages.len());
    for wrapped in [false, true] {
        let range = if backward != wrapped {
            0..(first + 1).min(pages.len())
        } else {
            first..pages.len()
        };
        for k in 0..range.len() {
            let i = if backward {
                range.end - 1 - k
            } else {
                range.start + k
            };
            let page = u32::try_from(i).ok()?;
            let starts = starting_lines(&pages[i], &wanted, fold, || cancel.is_cancelled())?;
            let lines = starts.len();
            let mut iter = pages[i].lines();
            for j in 0..lines {
                if cancel.is_cancelled() {
                    return None;
                }
                let (line, text) = if backward {
                    (lines - 1 - j, iter.next_back()?)
                } else {
                    (j, iter.next()?)
                };
                if page == from.0
                    && from.1.is_none_or(|l| if backward { line < l } else { line > l }) == wrapped
                {
                    continue;
                }
                if starts.get(line).copied().unwrap_or(false) {
                    return Some(Hit {
                        page,
                        line,
                        lines,
                        text: text.to_owned(),
                        wrapped,
                    });
                }
            }
        }
    }
    None
}

/// Lowercase whole words as in [`hits`] to preserve final sigma.
fn folded(word: &str, fold: bool) -> String {
    if fold {
        word.to_lowercase()
    } else {
        word.to_owned()
    }
}

/// Bytes between cancellation checks, including blanks.
const CANCEL_EVERY: usize = 1 << 16;

/// Join words across line breaks as [`hits`] does, so wrapped phrases match on their first line.
fn starting_lines(
    page: &str,
    wanted: &str,
    fold: bool,
    mut cancelled: impl FnMut() -> bool,
) -> Option<Vec<bool>> {
    let mut text = String::with_capacity(page.len());
    // Blank lines can share an offset. A hit belongs to the last line starting at or before it.
    let mut line_starts = Vec::new();
    let push_word = |text: &mut String, word: &str| {
        if !text.is_empty() {
            text.push(' ');
        }
        if fold {
            text.push_str(&word.to_lowercase());
        } else {
            text.push_str(word);
        }
    };
    let mut check_at = 0;
    let mut word = None;
    let mut line_start = true;
    for (i, c) in page.char_indices() {
        if i >= check_at {
            if cancelled() {
                return None;
            }
            check_at = i + CANCEL_EVERY;
        }
        if line_start {
            line_starts.push(text.len());
            line_start = false;
        }
        if c.is_whitespace() {
            if let Some(from) = word.take() {
                push_word(&mut text, &page[from..i]);
            }
            line_start = c == '\n';
        } else if word.is_none() {
            word = Some(i);
        }
    }
    if let Some(from) = word {
        push_word(&mut text, &page[from..]);
    }
    let mut starts = vec![false; line_starts.len()];
    let mut at = 0;
    loop {
        if cancelled() {
            return None;
        }
        // Overlap windows to catch matches across cancellation boundaries.
        let mut end = (at + CANCEL_EVERY + wanted.len()).min(text.len());
        while !text.is_char_boundary(end) {
            end += 1;
        }
        let Some(found) = text[at..end].find(wanted) else {
            if end == text.len() {
                break;
            }
            at = end + 1 - wanted.len();
            while !text.is_char_boundary(at) {
                at += 1;
            }
            continue;
        };
        let start = at + found;
        let line = line_starts.partition_point(|&s| s <= start).saturating_sub(1);
        if let Some(slot) = starts.get_mut(line) {
            *slot = true;
        }
        match line_starts.get(line + 1) {
            Some(&next) => at = next,
            None => break,
        }
    }
    Some(starts)
}

#[derive(Clone, Debug, PartialEq)]
struct Word {
    text: String,
    line: u32,
    /// Left, top, right, bottom in points from the page's top left.
    rect: [f32; 4],
}

#[derive(Debug, Default, PartialEq)]
struct Words {
    size: (f32, f32),
    words: Vec<Word>,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Found {
    rects: Vec<[f32; 4]>,
    line: u32,
}

fn attr(tag: &str, name: &str) -> Option<f32> {
    let key = format!(" {name}=\"");
    let from = tag.find(&key)? + key.len();
    let len = tag[from..].find('"')?;
    tag[from..from + len].parse().ok()
}

fn unescape(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
}

fn parse_words(xml: &str) -> Words {
    let mut out = Words::default();
    let Some(start) = xml.find("<page ") else {
        return out;
    };
    let rest = &xml[start..];
    let head = &rest[..rest.find('>').unwrap_or(rest.len())];
    out.size = (
        attr(head, "width").unwrap_or(0.0),
        attr(head, "height").unwrap_or(0.0),
    );
    let rest = &rest[head.len()..];
    let rest = &rest[..rest.find("</page>").unwrap_or(rest.len())];
    let mut line: Option<u32> = None;
    let mut at = 0;
    while at < rest.len() {
        let next_line = rest[at..].find("<line").map(|i| at + i);
        let next_word = rest[at..].find("<word").map(|i| at + i);
        match (next_line, next_word) {
            (Some(l), w) if w.is_none_or(|w| l < w) => {
                line = Some(line.map_or(0, |n| n + 1));
                at = l + "<line".len();
            }
            (_, Some(w)) => {
                let Some(gt) = rest[w..].find('>').map(|i| w + i) else {
                    break;
                };
                let Some(close) = rest[gt..].find("</word>").map(|i| gt + i) else {
                    break;
                };
                let tag = &rest[w..gt];
                let corners = ["xMin", "yMin", "xMax", "yMax"].map(|name| attr(tag, name));
                if let [Some(x0), Some(y0), Some(x1), Some(y1)] = corners {
                    out.words.push(Word {
                        text: unescape(&rest[gt + 1..close]),
                        line: line.unwrap_or(0),
                        rect: [x0, y0, x1, y1],
                    });
                }
                at = close + "</word>".len();
            }
            _ => break,
        }
    }
    out
}

/// Estimate partial word boxes assuming equal character widths.
fn part_of(word: &Word, text: &str, from: usize, to: usize) -> [f32; 4] {
    let chars = |s: &str| s.chars().count() as f32;
    let total = chars(text).max(1.0);
    let [x0, y0, x1, y1] = word.rect;
    let width = x1 - x0;
    [
        x0 + width * chars(&text[..from]) / total,
        y0,
        x0 + width * chars(&text[..to]) / total,
        y1,
    ]
}

/// Only the first and last words of a phrase may match partial words.
fn hits(words: &Words, needle: &str) -> Vec<Found> {
    let fold = !needle.chars().any(char::is_uppercase);
    let norm = |s: &str| if fold { s.to_lowercase() } else { s.to_owned() };
    let tokens: Vec<String> = needle.split_whitespace().map(norm).collect();
    let texts: Vec<String> = words.words.iter().map(|w| norm(&w.text)).collect();
    let mut out = Vec::new();
    let n = tokens.len();
    if n == 0 {
        return out;
    }
    if n == 1 {
        for (word, text) in words.words.iter().zip(&texts) {
            for (from, found) in text.match_indices(tokens[0].as_str()) {
                out.push(Found {
                    rects: vec![part_of(word, text, from, from + found.len())],
                    line: word.line,
                });
            }
        }
        return out;
    }
    for i in 0..texts.len().saturating_sub(n - 1) {
        let run = &texts[i..i + n];
        let matched = run[0].ends_with(tokens[0].as_str())
            && run[n - 1].starts_with(tokens[n - 1].as_str())
            && (1..n - 1).all(|k| run[k] == tokens[k]);
        if !matched {
            continue;
        }
        let mut found = Found {
            rects: Vec::new(),
            line: words.words[i].line,
        };
        let mut last_line = None;
        for (k, text) in run.iter().enumerate() {
            let word = &words.words[i + k];
            let (from, to) = match k {
                0 => (text.len() - tokens[0].len(), text.len()),
                k if k == n - 1 => (0, tokens[k].len()),
                _ => (0, text.len()),
            };
            let rect = part_of(word, text, from, to);
            // A phrase highlights the spaces between words too.
            match found.rects.last_mut() {
                Some(joined) if last_line == Some(word.line) => {
                    joined[0] = joined[0].min(rect[0]);
                    joined[1] = joined[1].min(rect[1]);
                    joined[2] = joined[2].max(rect[2]);
                    joined[3] = joined[3].max(rect[3]);
                }
                _ => found.rects.push(rect),
            }
            last_line = Some(word.line);
        }
        out.push(found);
    }
    out
}

fn line_text(words: &Words, line: u32) -> String {
    let parts: Vec<&str> = words
        .words
        .iter()
        .filter(|w| w.line == line)
        .map(|w| w.text.as_str())
        .collect();
    parts.join(" ")
}

fn aim_of(words: &Words, found: &Found) -> [f32; 4] {
    let (w, h) = (words.size.0.max(1.0), words.size.1.max(1.0));
    found
        .rects
        .first()
        .map_or([0.0, 0.0, 1.0, 0.0], |[x0, y0, x1, y1]| {
            [x0 / w, y0 / h, x1 / w, y1 / h]
        })
}

/// Draw the current hit last so it stays visible where hits overlap.
fn marks(
    words: &Words,
    found: &[Found],
    at: Option<usize>,
    size: (u32, u32),
    (current, others): (Colours, Colours),
) -> Vec<Mark> {
    let sx = size.0 as f32 / words.size.0.max(1.0);
    let sy = size.1 as f32 / words.size.1.max(1.0);
    let mark = |rect: &[f32; 4], (paper, ink): Colours| {
        let left = (rect[0] * sx).floor().max(0.0) as u32;
        let top = (rect[1] * sy).floor().max(0.0) as u32;
        let right = ((rect[2] * sx).ceil().max(0.0) as u32).max(left);
        let bottom = ((rect[3] * sy).ceil().max(0.0) as u32).max(top);
        Mark {
            rect: (left, top, right - left, bottom - top),
            paper,
            ink,
        }
    };
    let mut out: Vec<Mark> = found
        .iter()
        .enumerate()
        .filter(|(i, _)| Some(*i) != at)
        .flat_map(|(_, f)| f.rects.iter().map(|r| mark(r, others)))
        .collect();
    if let Some(f) = at.and_then(|i| found.get(i)) {
        out.extend(f.rects.iter().map(|r| mark(r, current)));
    }
    out
}

fn zoom_adjust(cx: &mut Cx<'_>, inv: &Invocation, args: &Args) -> CmdResult {
    ned_core::keymap::repeat::group_when_named(cx.editor(), inv);
    match ned_core::face::scale::wanted(&inv.keys) {
        Some(steps) if steps < 0 => zoom_out(cx, inv, args),
        Some(_) => zoom_in(cx, inv, args),
        None => fit_width(cx, inv, args),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Wheeled {
    Scroll((u32, u32)),
    /// `true` lands at the previous page's end.
    Turn(u32, bool),
    Stay,
}

/// Reaching the edge stops the scroll. Only the next notch turns the page.
fn wheeled(offset: (u32, u32), room: (u32, u32), by: (i64, i64), page: u32, pages: Option<u32>) -> Wheeled {
    let at = (offset.0.min(room.0), offset.1.min(room.1));
    if by.1 > 0 && at.1 >= room.1 {
        return if page + 1 >= pages.unwrap_or(u32::MAX) {
            Wheeled::Stay
        } else {
            Wheeled::Turn(page + 1, false)
        };
    }
    if by.1 < 0 && at.1 == 0 {
        return match page.checked_sub(1) {
            Some(previous) => Wheeled::Turn(previous, true),
            None => Wheeled::Stay,
        };
    }
    Wheeled::Scroll(image::scrolled_offset(at, by, room))
}

fn on_wheel(cx: &mut Cx<'_>, buffer: BufferId, by: (i64, i64)) -> bool {
    let Some(viewer) = viewer_mut(cx.editor(), buffer) else {
        return false;
    };
    match wheeled(viewer.offset, viewer.room(), by, viewer.page, viewer.pages()) {
        Wheeled::Scroll(offset) => viewer.offset = offset,
        Wheeled::Turn(page, end) => {
            if !viewer.wheel_turn(page, end) {
                return true;
            }
        }
        Wheeled::Stay => return true,
    }
    update(cx, buffer);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn on_page_two(y: u32) -> Viewer {
        let mut viewer = Viewer::new(1, Request::Command);
        let area = (400, 300);
        viewer.area = Some(area);
        let path: Arc<Path> = Arc::from(Path::new("two.png"));
        let shown = viewer.want(viewer.page, area);
        viewer.rendered.push(Rendered {
            want: shown,
            path: Arc::clone(&path),
            png: Bytes::new(),
            size: (400, 600),
            bytes: 0,
        });
        viewer.offset = (0, y);
        viewer.shown = Some(place(&mut viewer, area, (400, 600), 400, path));
        viewer
    }

    #[test]
    fn a_failed_jump_returns_directly_to_the_shown_page() {
        let mut viewer = on_page_two(80);
        turn_to(&mut viewer, 999_999, false);
        let jump = viewer.want(viewer.page, (400, 300));
        assert!(viewer.render_failed(jump));
        assert_eq!((viewer.page, viewer.offset), (1, (0, 80)));
        assert!(!viewer.render_failed(jump), "a prefetch stays quiet");
    }

    #[test]
    fn only_a_saved_position_gets_one_fallback_before_the_first_page_shows() {
        let mut viewer = Viewer::new(17, Request::Saved);
        let saved = viewer.want(viewer.page, (400, 300));
        assert!(!viewer.render_failed(saved));
        assert_eq!(viewer.page, 0);
        let first = viewer.want(viewer.page, (400, 300));
        assert!(viewer.render_failed(first));
        assert_eq!(viewer.failed, Some(first));

        let mut viewer = Viewer::new(17, Request::Saved);
        turn_to(&mut viewer, 999_999, false);
        let jump = viewer.want(viewer.page, (400, 300));
        assert!(viewer.render_failed(jump), "report an explicit jump");
        assert_eq!(viewer.page, jump.page);
        assert_eq!(viewer.failed, Some(jump));
    }

    #[test]
    fn the_wheel_stops_at_a_failed_page_until_a_deliberate_retry() {
        let mut viewer = on_page_two(300);
        assert!(viewer.wheel_turn(2, false));
        let next = viewer.want(2, (400, 300));
        viewer.rendering = Some((next, CancelToken::detached()));
        assert!(!viewer.wheel_turn(3, false), "wait for the page at the edge");
        viewer.rendering = None;
        assert!(!viewer.render_failed(next), "the wheel stays quiet");
        assert!(!viewer.wheel_turn(2, false));
        assert_eq!((viewer.page, viewer.offset), (1, (0, 300)));
        turn_to(&mut viewer, 2, false);
        assert_eq!(viewer.failed, None);
        assert!(
            viewer.render_failed(next),
            "an explicit request reports the error"
        );
        viewer.area = Some((500, 300));
        assert!(viewer.wheel_turn(2, false), "a different render width");
    }

    #[test]
    fn a_search_continues_past_a_page_that_could_not_render() {
        let mut viewer = on_page_two(80);
        viewer.count = PageCount::Known(4);
        turn_to(&mut viewer, 2, false);
        viewer.search = Some(Search {
            needle: Arc::from("hit"),
            page: 2,
            hits: Arc::from([]),
            at: None,
        });
        let failed = viewer.want(2, (400, 300));
        assert!(viewer.render_failed(failed));
        assert_eq!(viewer.page, 1);
        let pages = split_pages("hit\u{c}two\u{c}hit\u{c}hit");
        let from = viewer.search_from("hit", false);
        assert_eq!(find(&pages, "hit", from, false).unwrap().page, 3);
    }

    #[test]
    fn leaving_pdf_mode_stops_the_page_count() {
        let mut ed = Editor::new(ned_display::RouteEpoch::new());
        let buffer = ed.create_buffer(ned_core::buffer::BufferSpec::scratch("book.pdf"));
        let cancel = CancelToken::detached();
        let mut viewer = Viewer::new(0, Request::Command);
        viewer.count = PageCount::Pending(cancel.clone());
        ed.ext.get_or_default::<Viewers>().buffers.insert(buffer, viewer);
        close(&mut ed, buffer);
        assert!(cancel.is_cancelled());
    }

    #[test]
    fn finding_447_a_phrase_wrapped_onto_the_next_line_is_found_in_both_stages() {
        let pages = split_pages("intro\nthe needle is\n   in the haystack\n\u{c}");
        let hit = find(&pages, "is  in", (0, None), false).expect("a hit across the break");
        assert_eq!((hit.page, hit.line), (0, 1), "on the line the phrase starts");
        assert!(find(&pages, "the needle is in the", (0, None), true).is_some());
        assert!(find(&pages, "is in a", (0, None), false).is_none());
        let words = parse_words(BBOX);
        assert_eq!(
            hits(&words, "in  the").len(),
            1,
            "the boxes read the break as a space too"
        );
    }

    #[test]
    fn a_page_search_checks_for_cancellation_while_reading_and_matching() {
        let blanks = format!("{}word\n", " \n".repeat(CANCEL_EVERY));
        let line = format!("{}word", " ".repeat(3 * CANCEL_EVERY));
        let page = "word ".repeat(1 << 16);
        let words = "ab ".repeat(CANCEL_EVERY);
        for (source, needle, cancel_at, stage) in [
            (&page, "word", 1, "reading the page"),
            (&blanks, "word", 2, "between blank lines"),
            (&line, "word", 3, "inside a blank line"),
            // Three checks read the page, then each step through the words checks again.
            (&words, "zz", 5, "the second step through the words"),
        ] {
            let mut checks = 0;
            let hits = starting_lines(source, needle, true, || {
                checks += 1;
                checks >= cancel_at
            });
            assert_eq!(hits, None, "{stage}");
        }
        let hits =
            |page: &str, needle: &str| starting_lines(page, needle, true, || false).expect("not cancelled");
        assert_eq!(hits("a\n\n  \nb c\nb\n", "b"), [false, false, false, true, true]);
        let lines = hits(&blanks, "word");
        assert_eq!(lines.len(), blanks.lines().count(), "one entry per line");
        assert_eq!(lines.iter().position(|&hit| hit), Some(CANCEL_EVERY));
        assert_eq!(hits(&line, "word"), [true]);
        let page = format!("{} needle in", "a".repeat(CANCEL_EVERY + 2));
        assert_eq!(hits(&page, "needle in"), [true], "a hit across two steps");
    }

    #[test]
    fn poppler_opens_the_file_in_its_directory_on_the_host() {
        for (path, dir) in [
            ("/ssh:h:/home/u/-a b.pdf", "/ssh:h:/home/u"),
            ("/ssh:h:-a b.pdf", "/ssh:h:~"),
            ("/ssh:h:/-a b.pdf", "/ssh:h:/"),
            ("/docs/-a b.pdf", "/docs"),
        ] {
            let path = Path::new(path);
            for tool in [PDFTOPPM, "pdfinfo"] {
                let (cwd, args) = tool_args(tool, path, Vec::new()).unwrap();
                assert_eq!(cwd, Path::new(dir));
                assert_eq!(args, [OsString::from("./-a b.pdf")]);
            }
            for option in ["-layout", "-bbox-layout"] {
                let (cwd, args) = tool_args("pdftotext", path, vec![option.into()]).unwrap();
                assert_eq!(cwd, Path::new(dir));
                assert_eq!(args, [option, "./-a b.pdf", "-"].map(OsString::from));
            }
        }
    }

    #[test]
    fn poppler_s_tools_sit_beside_the_program() {
        assert_eq!(
            sibling(OsStr::new("pdftoppm"), "pdfinfo"),
            OsString::from("pdfinfo")
        );
        assert_eq!(
            Path::new(&sibling(OsStr::new("/opt/poppler/bin/pdftoppm"), "pdftotext")),
            Path::new("/opt/poppler/bin/pdftotext")
        );
        assert_eq!(
            sibling(OsStr::new("/x/pdftoppm-24"), PDFTOPPM),
            OsString::from("/x/pdftoppm-24")
        );
    }

    #[test]
    fn a_render_is_no_larger_than_the_decoder_keeps() {
        let a4 = (595, 842);
        assert_eq!(
            render_width(1600, a4),
            1600,
            "a render within the caps is the width asked"
        );
        for aspect in [a4, (842, 595), (36, 144), (144, 36), (1, 1000), (1000, 1)] {
            let w = render_width(u32::MAX, aspect);
            let size = (
                w,
                (u64::from(w) * u64::from(aspect.1)).div_ceil(u64::from(aspect.0)),
            );
            assert!(
                u64::from(size.0).max(size.1) <= u64::from(MAX_SIDE),
                "{aspect:?}: {size:?}"
            );
            assert!(
                u64::from(size.0) * size.1 * 4 <= MAX_IMAGE_BYTES,
                "{aspect:?}: {size:?}"
            );
            assert!(w >= 1);
        }
    }

    const BBOX: &str = r#"<doc>
  <page width="200.000000" height="100.000000">
    <flow>
      <block xMin="10.0" yMin="10.0" xMax="190.0" yMax="40.0">
        <line xMin="10.0" yMin="10.0" xMax="190.0" yMax="20.0">
          <word xMin="10.000000" yMin="10.000000" xMax="50.000000" yMax="20.000000">A</word>
          <word xMin="60.000000" yMin="10.000000" xMax="100.000000" yMax="20.000000">Needle,</word>
          <word xMin="110.000000" yMin="10.000000" xMax="150.000000" yMax="20.000000">in</word>
        </line>
        <line xMin="10.0" yMin="30.0" xMax="190.0" yMax="40.0">
          <word xMin="10.000000" yMin="30.000000" xMax="50.000000" yMax="40.000000">the</word>
          <word xMin="60.000000" yMin="30.000000" xMax="100.000000" yMax="40.000000">needle&amp;</word>
        </line>
      </block>
    </flow>
  </page>
</doc>"#;
}
