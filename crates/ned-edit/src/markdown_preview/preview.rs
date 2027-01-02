// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Schedule one render at a time per visible preview. Apply the text, scroll position
//! and visible decorations together, then yield between the remaining batches.

use std::cell::RefCell;
use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::ops::{Range, RangeInclusive};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, CancelToken, Cancelled, FaceId, Prio, Version, ViewId};
use ned_core::buffer::{Buffer, BufferFlags, BufferKind, BufferSpec};
use ned_core::command::CmdError;
use ned_core::cx::Cx;
use ned_core::decor;
use ned_core::edit::open_tx::{Caps, Origin};
use ned_core::editor::Editor;
use ned_core::image;
use ned_core::mode::activate::set_major;
use ned_core::option::{TAB_WIDTH, opt};
use ned_core::redisplay::NoCursor;
use ned_core::redisplay::modeline::{self, Span};
use ned_core::runtime::task::TaskScope;
use ned_core::syntax::decorator::{self, FaceTable};
use ned_core::syntax::languages;
use ned_core::syntax::state::{Blocked, state as syntax_state};
use ned_core::view::ops;
use ned_core::view::view::with_layout;
use ned_core::view::{DisplayAction, DisplayParams, display_buffer};
use ned_display::MetricsTable;
use ned_lang::inject::{InjectionResolver, LoadedLanguages, Resolution};
use ned_lang::parse::InjectionSetup;
use ned_lang::{Face, Highlighter, ParseJob, Parsed, QuerySet, run_parse};
use ned_layout::{LayoutParams, Top};
use ned_platform::remote::names;
use ned_text::{DecorFilter, HistoryPolicy, PreparedChange, Selection, Text, TxMap};
use smallvec::SmallVec;

use super::delta::{Batch, LineMarks, batches, changed_lines};
use super::map::BlockMap;
use super::render::{Anchor, Look, Prose, Rendered, Source, page_width, render_with_tail};
use super::{FOLLOW, KIND, LANGUAGE, MODE, WIDTH, look};

pub const NAMESPACE: &str = "markdown.preview";

/// Minimum time between render starts, even while the user keeps typing.
pub const DEBOUNCE: Duration = Duration::from_millis(120);

/// The page width used before the window has a body grid.
const DEFAULT_WIDTH: u32 = 80;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Page {
    width: u32,
    /// Tables and code blocks can use the full window width.
    window_cols: u32,
    /// Heading sizes depend on the grid even when the page fits the same number of columns.
    cell_w: u32,
    tab_width: u32,
    /// The font metrics epoch and text scale used to measure proportional runs.
    prose_font: Option<(u64, u16)>,
}

/// Tree version, syntax epoch, page and look hash. Loading a fence's language can change
/// the epoch without a text edit.
type Key = (Version, u64, Page, u64);

#[derive(Debug)]
struct Preview {
    source: BufferId,
    opening: Option<Arc<str>>,
    shown: Option<Key>,
    /// The ticket of the rendering under way, until its decorations are all in.
    pending: Option<u64>,
    cancel: Option<CancelToken>,
    next: Option<Instant>,
    map: Arc<BlockMap>,
    anchors: Arc<[Anchor]>,
    pictures: Vec<(u32, String)>,
    /// The text these marks and picture positions describe.
    stamp: u64,
    lines: Arc<LineMarks>,
    /// The source window, its top line and its point's line, as the preview followed them last.
    followed: Option<(ViewId, u32, u32)>,
}

#[derive(Clone, Copy, Debug)]
struct LookSignature {
    hash: u64,
    body_prose: bool,
    heading_prose: bool,
}

#[derive(Debug, Default)]
struct Previews {
    by_buffer: HashMap<BufferId, Preview>,
    ticket: u64,
    look: Option<(u64, LookSignature)>,
}

fn previews(ed: &mut Editor) -> &mut Previews {
    ed.ext.get_or_default::<Previews>()
}

/// A buffer saved as a file or edited by hand no longer belongs to the renderer.
fn live(ed: &Editor, preview: BufferId) -> Option<(&Preview, &Buffer)> {
    let p = ed.ext.get::<Previews>()?.by_buffer.get(&preview)?;
    let buffer = ed.buffers.get(preview)?;
    (buffer.file.is_none() && buffer.text().stamp() == p.stamp).then_some((p, buffer))
}

pub fn source_of(ed: &Editor, buffer: BufferId) -> Option<BufferId> {
    Some(live(ed, buffer)?.0.source)
}

pub fn preview_of(ed: &Editor, source: BufferId) -> Option<BufferId> {
    let previews = ed.ext.get::<Previews>()?;
    previews
        .by_buffer
        .iter()
        .find(|&(b, p)| p.source == source && live(ed, *b).is_some())
        .map(|(b, _)| *b)
}

fn windows_of(ed: &Editor, buffer: BufferId) -> SmallVec<[ViewId; 2]> {
    ops::visible_windows(ed)
        .into_iter()
        .filter(|view| ed.views.get(*view).is_some_and(|v| v.buffer == buffer))
        .collect()
}

pub fn shown(ed: &Editor, buffer: BufferId) -> bool {
    !windows_of(ed, buffer).is_empty()
}

/// The background step starts rendering once the preview is visible.
pub fn create(cx: &mut Cx<'_>, source: BufferId) -> Result<BufferId, CmdError> {
    let ed = cx.editor();
    let (name, dir) = ed
        .buffers
        .get(source)
        .map(|b| (format!("{} preview", b.name()), b.dir.clone()))
        .ok_or_else(|| CmdError::user("The buffer was killed"))?;
    let mode = ned_core::mode::named(ed, MODE).ok_or_else(|| CmdError::user("No Markdown preview mode"))?;
    let spec = BufferSpec {
        history: HistoryPolicy::None,
        ..BufferSpec::new(&name, BufferKind::Special)
            .tool(KIND)
            .in_dir(dir)
            .with_flags(BufferFlags::READ_ONLY)
    };
    let stamp = spec.text.stamp();
    let preview = ed.create_buffer(spec);
    ed.message(format!(r"Rendering {name}…  \[markdown.preview] to close"));
    let opening = ed.messages.last().cloned();
    modeline::set_running_process(ed, preview, vec![Span::new("Rendering", &[])]);
    if let Some(b) = ed.buffers.get_mut(preview) {
        b.ext.insert(NoCursor);
    }
    previews(ed).by_buffer.insert(
        preview,
        Preview {
            source,
            opening,
            shown: None,
            pending: None,
            cancel: None,
            next: None,
            map: Arc::default(),
            anchors: Arc::from([]),
            pictures: Vec::new(),
            stamp,
            lines: Arc::default(),
            followed: None,
        },
    );
    set_major(cx, preview, mode).map_err(|e| CmdError::user(e.to_string()))?;
    Ok(preview)
}

pub fn show(cx: &mut Cx<'_>, preview: BufferId) {
    let reused = display_buffer(cx, preview, DisplayAction::Reuse, DisplayParams::PLAIN);
    if reused.is_none() {
        display_buffer(cx, preview, DisplayAction::Right, DisplayParams::PLAIN);
    }
    if let Some(p) = previews(cx.editor()).by_buffer.get_mut(&preview) {
        p.followed = None;
    }
}

pub fn close(cx: &mut Cx<'_>, preview: BufferId) {
    let ed = cx.editor();
    let windows: SmallVec<[ViewId; 2]> = ed
        .views
        .iter()
        .filter(|(id, v)| v.buffer == preview && ops::locate(ed, *id).is_some())
        .map(|(id, _)| id)
        .collect();
    for view in windows {
        // A window that cannot go (the frame's last) shows another buffer once the preview is killed.
        let _ = ops::quit_window(cx, view, false);
    }
    let ed = cx.editor();
    if ed.buffers.get(preview).is_some() {
        ed.kill_buffer(preview);
    }
    forget(ed, preview);
}

fn forget(ed: &mut Editor, preview: BufferId) {
    if let Some(p) = previews(ed).by_buffer.remove(&preview) {
        if let Some(cancel) = p.cancel {
            cancel.cancel();
        }
        if let Some(message) = p.opening {
            ed.clear_echo_if(&message);
            modeline::set_process(ed, preview, Vec::new());
        }
        if let Some(b) = ed.buffers.get_mut(preview) {
            b.ext.remove::<NoCursor>();
        }
    }
}

fn render_page(
    ed: &mut Editor,
    shared: &MetricsTable,
    buffer: BufferId,
    source: BufferId,
) -> Option<(Page, Option<Prose>, ViewId)> {
    let mut windows = windows_of(ed, buffer).into_iter().filter_map(|view| {
        let layout = &ed.views.get(view)?.layout;
        let cols = ops::body_grid(ed, view, shared).map_or(DEFAULT_WIDTH, |(cols, _)| {
            cols.saturating_sub(layout.gutter_cols()).max(1)
        });
        Some((view, cols))
    });
    // A transcript shares its rendered text across all the windows showing it.
    let (view, cols) = if buffer == source {
        windows.min_by_key(|&(_, cols)| cols)?
    } else {
        windows.next()?
    };
    let look = look_signature(ed);
    let variable = look.body_prose || look.heading_prose;
    if variable && ned_core::view::frame::hold_for_prose(ed) {
        return None;
    }
    let frame = ed.frames.get(ops::locate(ed, view)?.frame)?;
    let metrics = frame.metrics.as_deref().unwrap_or(shared);
    let layout = &ed.views.get(view)?.layout;
    let prose = if variable {
        prose_of(ed, metrics, layout.params())
    } else {
        None
    };
    let cell_w = layout.params().cell_w;
    let tab = opt(ed, TAB_WIDTH, buffer, view);
    let measure = opt(ed, WIDTH, source, view);
    let measure = prose
        .as_ref()
        .filter(|_| look.body_prose)
        .map_or(measure, |p| p.measure_cells(measure));
    let page = Page {
        width: page_width(cols, measure),
        window_cols: cols,
        cell_w,
        tab_width: tab,
        prose_font: prose.as_ref().map(|p| (metrics.epoch, p.sizes.scale)),
    };
    Some((page, prose, view))
}

/// The background step can run before redisplay has installed the new window's layout parameters.
fn prose_of(ed: &Editor, metrics: &MetricsTable, params: &LayoutParams) -> Option<Prose> {
    let measured = metrics.prose.as_ref()?;
    if params
        .sizes
        .prose
        .as_ref()
        .is_some_and(|p| Arc::ptr_eq(measured, p))
    {
        return Some(Prose {
            sizes: Arc::clone(&params.sizes),
            cell: params.grid().px(),
        });
    }
    let scaled = ned_core::face::scale::text_metrics(ed, metrics);
    let pct = if scaled.is_some() {
        ned_core::face::scale::text_pct(ed)
    } else {
        100
    };
    let text = scaled.as_ref().unwrap_or(metrics);
    Some(Prose {
        sizes: ned_core::redisplay::view::size_table(text, pct),
        cell: text.advance(),
    })
}

fn laid_out(ed: &Editor, view: ViewId) -> Option<&LayoutParams> {
    let view = ed.views.get(view)?;
    (view.layout.text_cols() > 0).then(|| view.layout.params())
}

/// Heading advance as a percentage of a cell. Missing sizes use one cell,
/// and zero means the window has no layout yet.
fn heading_cells(ed: &Editor, view: ViewId, pct: [u16; 6]) -> [u16; 6] {
    let Some(params) = laid_out(ed, view) else {
        return [0; 6];
    };
    let cell = params.grid().px();
    pct.map(|pct| {
        let sizes = &params.sizes;
        let advance = sizes.metrics(sizes.class_of(pct)).map_or(cell, |m| m.grid().px());
        (advance * 100.0 / cell).round() as u16
    })
}

/// Use a stale tree only when no newer parse is running.
fn wanted(ed: &mut Editor, source: BufferId, page: Page) -> Option<Key> {
    let look = look_signature(ed).hash;
    let buffer = ed.buffers.get(source)?;
    let state = syntax_state(ed, source).filter(|s| &*s.def().name == LANGUAGE)?;
    match state.tree() {
        Some(tree) => {
            let fresh = tree.version() == buffer.version();
            (fresh || !state.parsing()).then_some((tree.version(), state.epoch(), page, look))
        }
        None => state
            .blocked()
            .map(|_| (buffer.version(), state.epoch(), page, look)),
    }
}

/// Only hash faces that affect the preview so unrelated changes don't trigger a render.
fn look_signature(ed: &mut Editor) -> LookSignature {
    let changes = ned_core::face::changes(ed);
    if let Some((seen, signature)) = previews(ed).look
        && seen == changes
    {
        return signature;
    }
    let mut hasher = DefaultHasher::new();
    let look = look(ed);
    (look.heading_pct, look.heading_prose, look.text_prose).hash(&mut hasher);
    look.copy.hash(&mut hasher);
    let faces = decorator::faces(ed);
    for face in Face::all() {
        faces.get(face).hash(&mut hasher);
    }
    let signature = LookSignature {
        hash: hasher.finish(),
        body_prose: look.text_prose.is_some(),
        heading_prose: look.heading_prose.iter().any(Option::is_some),
    };
    previews(ed).look = Some((changes, signature));
    signature
}

pub(super) fn step(cx: &mut Cx<'_>) {
    let metrics = cx.services().metrics.load();
    let ed = cx.editor();
    let Some(all) = ed.ext.get::<Previews>().filter(|p| !p.by_buffer.is_empty()) else {
        return;
    };
    let buffers: SmallVec<[BufferId; 2]> = all.by_buffer.keys().copied().collect();
    for preview in buffers {
        let ed = cx.editor();
        ed.flush(preview);
        let Some((p, buffer)) = live(ed, preview) else {
            forget(ed, preview);
            continue;
        };
        let (source, pending, shown) = (p.source, p.pending, p.shown);
        let Some(src) = ed.buffers.get(source) else {
            forget(ed, preview);
            ed.kill_buffer(preview);
            continue;
        };
        // A move changes relative links and pictures even if the source lost its Markdown mode.
        if buffer.dir != src.dir {
            let dir = src.dir.clone();
            if let Some(buffer) = ed.buffers.get_mut(preview) {
                buffer.dir = dir;
            }
            pictures(ed, preview);
        }
        if pending.is_some() {
            continue;
        }
        let Some((page, _, _)) = render_page(ed, &metrics, preview, source) else {
            continue;
        };
        let wanted = wanted(ed, source, page);
        if wanted.is_some() && wanted != shown {
            schedule(cx, preview);
        }
    }
    follow(cx.editor());
}

fn schedule(cx: &mut Cx<'_>, preview: BufferId) {
    let now = cx.services().clock.now();
    let cpu = cx.services().cpu.clone();
    let cancel = CancelToken::detached();
    let state = previews(cx.editor());
    state.ticket += 1;
    let ticket = state.ticket;
    let Some(p) = state.by_buffer.get_mut(&preview) else {
        return;
    };
    let priority = if p.shown.is_none() {
        Prio::Interactive
    } else {
        Prio::Background
    };
    let at = p.next.map_or(now, |next| next.max(now));
    p.pending = Some(ticket);
    p.cancel = Some(cancel.clone());
    p.next = Some(at + DEBOUNCE);
    cx.spawn(
        TaskScope::Detached,
        "markdown.preview",
        move |core| -> LocalBoxFuture<'static, ()> {
            Box::pin(async move {
                if at > now {
                    core.sleep_until(at).await;
                }
                let Ok(Some(job)) = core.update(|cx| gather(cx, preview)) else {
                    let _ = core.update(|cx| finish(cx.editor(), preview, ticket));
                    return;
                };
                let done = cpu
                    .run(priority, cancel, move |cancel| job.run(cancel))
                    .await
                    .and_then(|done| done);
                let rest = core
                    .update(|cx| landed(cx, preview, ticket, done))
                    .unwrap_or_default();
                for batch in rest {
                    crate::YieldOnce::default().await;
                    let current = core.update(|cx| decorate(cx.editor(), preview, ticket, batch));
                    if !matches!(current, Ok(true)) {
                        break;
                    }
                }
                let _ = core.update(|cx| finish(cx.editor(), preview, ticket));
            })
        },
    );
}

enum Input {
    Tree {
        parsed: Parsed,
        queries: Arc<QuerySet>,
        faces: FaceTable,
    },
    Notice(&'static str),
}

struct Job {
    input: Input,
    look: Look,
    key: Key,
    old: Text,
    base: Version,
    lines: Arc<LineMarks>,
    asked: Instant,
}

struct Done {
    key: Key,
    change: PreparedChange,
    lines: LineMarks,
    batches: Vec<Batch>,
    map: BlockMap,
    anchors: Vec<Anchor>,
    pictures: Vec<(u32, String)>,
    asked: Instant,
}

fn gather(cx: &mut Cx<'_>, preview: BufferId) -> Option<Job> {
    let asked = cx.services().clock.now();
    let metrics = cx.services().metrics.load();
    let ed = cx.editor();
    ed.flush(preview);
    let (p, buffer) = live(ed, preview)?;
    let (source, lines) = (p.source, Arc::clone(&p.lines));
    let (old, base) = (buffer.text().clone(), buffer.version());
    let (page, prose, view) = render_page(ed, &metrics, preview, source)?;
    let key = wanted(ed, source, page)?;
    let (parsed, queries, blocked) = syntax_state(ed, source).map(|state| {
        (
            state.parsed().cloned(),
            state.queries().cloned(),
            state.blocked().cloned(),
        )
    })?;
    let input = match (parsed, queries) {
        (Some(parsed), Some(queries)) => Input::Tree {
            parsed,
            queries,
            faces: decorator::faces(ed),
        },
        _ => Input::Notice(match blocked {
            Some(Blocked::TooLarge) => "The file is too large for a preview (syntax.whole_tree_max_bytes).",
            _ => "The file has no Markdown tree to preview.",
        }),
    };
    let mut look = look(ed);
    look.heading_cells = heading_cells(ed, view, look.heading_pct);
    look.prose = prose;
    look.tab_width = page.tab_width;
    Some(Job {
        input,
        look,
        key,
        old,
        base,
        lines,
        asked,
    })
}

fn draw(
    parsed: &Parsed,
    queries: &QuerySet,
    faces: &FaceTable,
    look: &Look,
    page: Page,
    cancel: &CancelToken,
    copy_code: bool,
) -> (Rendered, (u32, usize)) {
    let text = parsed.tree.text().slice(0..parsed.tree.text().len()).to_cow();
    let highlighter = RefCell::new(Highlighter::new());
    let code = |range: Range<usize>| -> Vec<(Range<usize>, FaceId)> {
        let mut spans = Vec::new();
        highlighter
            .borrow_mut()
            .highlight_viewport(parsed, queries, &[] as &[TxMap], range, &mut spans);
        spans
            .into_iter()
            .filter_map(|span| Some((span.range, faces.get(span.face)?)))
            .collect()
    };
    let source = Source {
        text: &text,
        parsed,
        code: &code,
        cancel,
    };
    render_with_tail(&source, look, page.width, page.window_cols, copy_code)
}

// Fragments have no source buffer whose syntax scheduler could prepare a pending injection.
struct Injections(LoadedLanguages);

impl InjectionResolver for Injections {
    fn resolve(&self, name: &str) -> Resolution {
        let loaded = &self.0;
        let resolution = loaded.resolve(name);
        if matches!(resolution, Resolution::Pending)
            && let Some(id) = loaded.languages.for_injection(name)
            && let Some(def) = loaded.languages.get(id)
            && loaded.queries.prepare(&def, &loaded.grammars).is_ok()
        {
            return loaded.resolve(name);
        }
        resolution
    }
}

fn page_key(ed: &mut Editor, page: Page) -> u64 {
    let mut hash = DefaultHasher::new();
    (page, look_signature(ed).hash).hash(&mut hash);
    hash.finish()
}

fn marks_key(out: &Rendered) -> u64 {
    let mut hash = DefaultHasher::new();
    out.marks.hash(&mut hash);
    out.anchors.hash(&mut hash);
    // A block shares one source across all of its rows. Read it only once.
    let mut previous = None;
    for (index, row) in &out.code_rows {
        if previous.is_none_or(|block| !Arc::ptr_eq(block, &row.block)) {
            row.block.hash(&mut hash);
            previous = Some(&row.block);
        }
        (index, &row.parts).hash(&mut hash);
    }
    hash.finish()
}

pub(super) fn fragment_page(cx: &mut Cx<'_>, buffer: BufferId) -> Option<u64> {
    let metrics = cx.services().metrics.load();
    let ed = cx.editor();
    let (page, _, _) = render_page(ed, &metrics, buffer, buffer)?;
    Some(page_key(ed, page))
}

pub(super) fn fragment(cx: &mut Cx<'_>, buffer: BufferId) -> (Option<u64>, decor::RenderMarkdown) {
    let sv = cx.services().clone();
    let metrics = sv.metrics.load();
    let ed = cx.editor();
    let visible = render_page(ed, &metrics, buffer, buffer);
    let key = visible.as_ref().map(|(page, _, _)| page_key(ed, *page));
    let (page, prose, view) = visible.unwrap_or((
        Page {
            width: DEFAULT_WIDTH,
            window_cols: DEFAULT_WIDTH,
            cell_w: 0,
            tab_width: 4,
            prose_font: None,
        },
        None,
        ViewId::default(),
    ));
    let mut look = look(ed);
    look.heading_cells = heading_cells(ed, view, look.heading_pct);
    look.prose = prose;
    look.tab_width = page.tab_width;
    let faces = decorator::faces(ed);
    let all = Arc::clone(languages::languages(ed));
    let loaded = languages::service(ed, &sv).resolver(all);
    let render: decor::RenderMarkdown = Box::new(move |text, cancel| {
        let id = loaded.languages.by_name(LANGUAGE)?;
        let def = loaded.languages.get(id)?;
        let queries = loaded.queries.prepare(&def, &loaded.grammars).ok()?;
        let mut job = ParseJob::new(id, queries.grammar().clone(), Text::from(text), Version(1));
        job.injections = Some(InjectionSetup {
            queries: Arc::clone(&queries),
            resolver: Arc::new(Injections(loaded)),
        });
        let parsed = run_parse(job, cancel).ok()?.parsed;
        let (out, tail) = draw(&parsed, &queries, &faces, &look, page, cancel, true);
        let marks_key = marks_key(&out);
        let mut marks: Vec<_> = out
            .marks
            .iter()
            .map(|mark| super::delta::decoration(mark, 0))
            .collect();
        // A heading in a fragment moves with its decoration as earlier items grow.
        if !out.anchors.is_empty() {
            let starts = super::render::line_starts(&out.text);
            let mut next = marks.iter_mut();
            for anchor in out.anchors {
                let from = starts[anchor.line as usize];
                if let Some(mark) = next.find(|m| m.range.start >= from) {
                    mark.data = Some(Arc::new(anchor));
                }
            }
        }
        for (index, row) in out.code_rows {
            marks[index].data = Some(Arc::new(row));
        }
        Some(decor::MarkdownBlock {
            text: out.text,
            marks,
            marks_key,
            tail,
        })
    });
    (key, render)
}

impl Job {
    /// Drop the parse on the pool too. Freeing thousands of layers can take milliseconds.
    fn run(self, cancel: &CancelToken) -> Result<Done, Cancelled> {
        let rendered = match &self.input {
            Input::Tree {
                parsed,
                queries,
                faces,
            } => draw(parsed, queries, faces, &self.look, self.key.2, cancel, false).0,
            Input::Notice(message) => Rendered::notice(message),
        };
        cancel.check()?;
        let text = Text::from(rendered.text.as_str());
        // A line diff preserves the window's position on unchanged lines.
        let changes = ned_text::diff::line_diff_within(&self.old, &text, cancel)?;
        let lines = LineMarks::new(&rendered.text, rendered.marks);
        let changed = changed_lines(&changes, self.old.len(), &self.lines, &lines);
        let batches = batches(&lines, &changed);
        Ok(Done {
            key: self.key,
            change: PreparedChange::from_edits(&self.old, self.base, changes),
            lines,
            batches,
            map: rendered.map,
            anchors: rendered.anchors,
            pictures: rendered.pictures,
            asked: self.asked,
        })
    }
}

fn landed(cx: &mut Cx<'_>, preview: BufferId, ticket: u64, done: Result<Done, Cancelled>) -> Vec<Batch> {
    let now = cx.services().clock.now();
    let ed = cx.editor();
    ed.flush(preview);
    if live(ed, preview).and_then(|(p, _)| p.pending) != Some(ticket) {
        return Vec::new();
    }
    let Ok(done) = done else {
        return Vec::new();
    };
    let put = put_text(cx, preview, done.change);
    let ed = cx.editor();
    ed.flush(preview);
    let Some(text) = ed.buffers.get(preview).map(|b| b.text().clone()) else {
        return Vec::new();
    };
    let Some(p) = previews(ed).by_buffer.get_mut(&preview) else {
        return Vec::new();
    };
    // Wait as long as rendering took to cap sustained use at half a pool thread.
    p.next = p
        .next
        .map(|next| next.max(now + now.saturating_duration_since(done.asked)));
    if put.is_err() {
        return Vec::new();
    }
    p.shown = Some(done.key);
    p.map = Arc::new(done.map);
    p.anchors = Arc::from(done.anchors);
    p.pictures = done.pictures;
    // Freeing a large document's marks on the core can stall the editor.
    ned_base::defer_drop(std::mem::replace(&mut p.lines, Arc::new(done.lines)));
    p.stamp = text.stamp();
    p.followed = None;
    if let Some(message) = p.opening.take() {
        ed.clear_echo_if(&message);
    }
    pictures(ed, preview);
    follow(ed);
    let metrics = cx.services().metrics.load_full();
    let ed = cx.editor();
    let pages = preview_pages(ed, preview, &text, &metrics);
    let (visible, rest) = super::delta::page_first(done.batches, pages);
    decorate(ed, preview, ticket, visible);
    modeline::set_process(ed, preview, Vec::new());
    rest
}

/// Byte ranges the windows can expose when the text lands, including a recenter on point.
fn preview_pages(
    ed: &Editor,
    preview: BufferId,
    text: &Text,
    metrics: &MetricsTable,
) -> Vec<RangeInclusive<usize>> {
    let mut pages = Vec::new();
    for view in windows_of(ed, preview) {
        let Some(v) = ed.views.get(view) else { continue };
        let rows = ops::body_grid(ed, view, metrics)
            .map_or(v.layout.rows(), |(_, rows)| rows)
            .max(1);
        // Styled headings, rules and pictures can only reduce the number of text lines on screen.
        let last = text.line_count().saturating_sub(1);
        let top = v.layout.top().block.min(last);
        let point = text.line_of(v.sels.primary().head.min(text.len()));
        for (from, to) in [
            (top, top.saturating_add(rows)),
            (point.saturating_sub(rows), point.saturating_add(rows)),
        ] {
            pages.push(text.line_range(from.min(last)).start..=text.line_range(to.min(last)).end);
        }
    }
    pages
}

pub const PICTURE_ROWS: u16 = 12;

/// Keep files on other hosts as buttons to avoid connecting without permission.
fn pictures(ed: &mut Editor, preview: BufferId) {
    let Some((p, buffer)) = live(ed, preview) else {
        return;
    };
    let (dir, text) = (&buffer.dir, buffer.text());
    let mut wanted = Vec::with_capacity(p.pictures.len());
    for (line, name) in &p.pictures {
        let path = ned_core::files::visit::resolve_path(dir, std::path::Path::new(name));
        if *line < text.line_count() && names::stays_on_host(&path, dir) {
            let at = text.line_range(*line).start;
            wanted.push((at, Arc::from(path)));
        }
    }
    image::inline::update(ed, preview, &wanted, PICTURE_ROWS);
}

fn put_text(cx: &mut Cx<'_>, preview: BufferId, change: PreparedChange) -> Result<(), CmdError> {
    let mut tx = cx
        .edit_with(preview, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
        .map_err(|e| CmdError::user(e.to_string()))?;
    tx.apply_prepared(change)
        .map_err(|err| err.on_stale(|| CmdError::user("The preview changed under its rendering")))
}

fn decorate(ed: &mut Editor, preview: BufferId, ticket: u64, batch: Batch) -> bool {
    ed.flush(preview);
    if live(ed, preview).and_then(|(p, _)| p.pending) != Some(ticket) {
        return false;
    }
    let ns = decor::namespace(ed, NAMESPACE);
    let Some(b) = ed.buffers.get_mut(preview) else {
        return false;
    };
    let decor = &mut b.derived().decor;
    for (within, decorations) in batch {
        decor.replace(ns, Some(within), decorations);
    }
    true
}

fn finish(ed: &mut Editor, preview: BufferId, ticket: u64) {
    if let Some(p) = previews(ed)
        .by_buffer
        .get_mut(&preview)
        .filter(|p| p.pending == Some(ticket))
    {
        p.pending = None;
        p.cancel = None;
    }
}

/// Preserve manual scrolling until the source moves or the preview refreshes.
fn follow(ed: &mut Editor) {
    let Some(view) = ed.focused_frame().and_then(|f| ops::selected(ed, f)) else {
        return;
    };
    let Some(source) = ed.views.get(view).map(|v| v.buffer) else {
        return;
    };
    let Some(preview) = preview_of(ed, source) else {
        return;
    };
    if !opt(ed, FOLLOW, source, view) {
        return;
    }
    ed.flush(source);
    let Some((top, point)) = position(ed, view) else {
        return;
    };
    let Some(p) = previews(ed).by_buffer.get_mut(&preview) else {
        return;
    };
    if p.shown.is_none() || p.followed == Some((view, top, point)) {
        return;
    }
    p.followed = Some((view, top, point));
    let map = Arc::clone(&p.map);
    // At the top, include the blank row above the first block.
    let preview_top = match top {
        0 => 0,
        line => map.preview_line(line),
    };
    scroll(ed, preview, preview_top, map.preview_line(point));
}

fn position(ed: &Editor, view: ViewId) -> Option<(u32, u32)> {
    let v = ed.views.get(view)?;
    let text = ed.buffers.get(v.buffer)?.text();
    Some((v.layout.top().block, text.line_of(v.sels.primary().head)))
}

fn scroll(ed: &mut Editor, preview: BufferId, top: u32, point: u32) {
    let Some(at) = ed.buffers.get(preview).map(|b| {
        let text = b.text();
        text.line_range(point.min(text.line_count().saturating_sub(1)))
            .start
    }) else {
        return;
    };
    for view in windows_of(ed, preview) {
        with_layout(ed, view, |layout, _| layout.set_top(Top::at(top)));
        if let Some(v) = ed.views.get_mut(view) {
            let i = v.sels.primary_index();
            v.sels.set(i, Selection::at(at));
        }
    }
}

pub fn go_to_anchor(ed: &mut Editor, preview: BufferId, view: ViewId, slug: &str) -> Result<(), CmdError> {
    ed.flush(preview);
    let slug = slug.to_lowercase();
    let line = ed
        .ext
        .get::<Previews>()
        .and_then(|all| all.by_buffer.get(&preview))
        .and_then(|p| p.anchors.iter().find(|a| *a.slug == *slug))
        .map(|a| a.line)
        .or_else(|| {
            let buffer = ed.buffers.get(preview)?;
            let point = ed.views.get(view)?.sels.primary().head;
            let range = buffer.items.range(buffer.items.at(point)?)?;
            buffer
                .decor()
                .query(range, &DecorFilter::default())
                .find_map(|(r, _, d)| {
                    let anchor = d.data.as_ref()?.downcast_ref::<Anchor>()?;
                    (*anchor.slug == *slug).then(|| buffer.text().line_of(r.start))
                })
        })
        .ok_or_else(|| CmdError::user(format!("No heading #{slug}")))?;
    let at = ed
        .buffers
        .get(preview)
        .map(|b| b.text().line_range(line).start)
        .ok_or_else(|| CmdError::user("The preview was killed"))?;
    with_layout(ed, view, |layout, _| layout.set_top(Top::at(line)));
    if let Some(v) = ed.views.get_mut(view) {
        let i = v.sels.primary_index();
        v.sels.set(i, Selection::at(at));
    }
    Ok(())
}
