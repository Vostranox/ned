// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The buffers that show a picture and the windows that show them.
//! Keep the old picture and animation running while a replacement decodes.
//! The fold's `data` field tells scripts when the picture has decoded.

use std::io;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use ned_base::{BufferId, CancelToken, Prio, TimerId, UnitId, ViewId, trace};
use ned_display::{Image, ImageFit, ImageId, MetricsTable, RectPx};
use ned_platform::fs::{Bytes, Stat};
use ned_text::{DecorKind, DecorScope, Decoration, FoldPlaceholder, Gravity, Reveal};
use rustc_hash::{FxHashMap, FxHashSet};
use xxhash_rust::xxh3::xxh3_128;

use super::CACHE_MB;
use super::cache::{Cache, InlineStamp, Key, Outcome, Ready, SizingKey, Slot, Stamp};
use super::decode::{
    DecodeError, Decoded, Format, Info, MAX_IMAGE_BYTES, Mark, Sizing, decode_marked, fit_scale,
    redraw_marks, shown_size, turned_size,
};
use super::inline;
use crate::buffer::BufferFlags;
use crate::cx::{AsyncCx, Cx};
use crate::decor::namespace;
use crate::editor::Editor;
use crate::files::sync::{FileStamp, FileSync};
use crate::option::opt;
use crate::redisplay::NoCursor;
use crate::redisplay::frame_layout;
use crate::redisplay::images::{ImageWriter, Placed as ViewPlaced, ViewImages};
use crate::registry::Registrar;
use crate::runtime::task::TaskScope;
use crate::value::{Callback, Value};

const FOLD_NAMESPACE: &str = "image";

/// Bound the encoded file before the decoder can check its dimensions.
const MAX_FILE_BYTES: u64 = 64 << 20;

/// Display rows below the viewport to read once every visible image has landed.
const INLINE_LOOKAHEAD_ROWS: u32 = 8;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Zoom {
    Fit,
    Scale(f32),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Display {
    pub source: Arc<Path>,
    /// Previews supply modification time and size. Visits use the buffer's own stamp.
    pub stamp: Option<(SystemTime, u64)>,
    pub zoom: Zoom,
    /// Quarter turns clockwise.
    pub turns: u8,
    /// Pixel offsets from the top left. Centre axes that fit, or both axes for `None`.
    pub offset: Option<(u32, u32)>,
    /// The mode line's text in place of the picture's format, size and scale (the PDF viewer's page).
    pub caption: Option<Arc<str>>,
}

impl Display {
    pub fn fit(source: impl Into<Arc<Path>>) -> Display {
        Display {
            source: source.into(),
            stamp: None,
            zoom: Zoom::Fit,
            turns: 0,
            offset: None,
            caption: None,
        }
    }
}

#[derive(Default)]
struct Memory(FxHashMap<Arc<Path>, Held>);

#[derive(Clone)]
struct Held {
    bytes: Bytes,
    marks: Arc<[Mark]>,
    /// The name of the unmarked picture, for reusing its cached pixels at the same size.
    clean: Option<Arc<Path>>,
}

/// In-memory pictures such as PDF pages take precedence over files at the same path.
/// Use a fresh path when the bytes change because decoded pictures are cached by name.
pub fn provide(ed: &mut Editor, path: Arc<Path>, bytes: Bytes) {
    hold(
        ed,
        path,
        Held {
            bytes,
            marks: Arc::from([]),
            clean: None,
        },
    );
}

/// Each set of marks gets its own `path` and shares the same `bytes` as the unmarked picture `clean`.
pub fn provide_marked(ed: &mut Editor, path: Arc<Path>, clean: Arc<Path>, bytes: Bytes, marks: Arc<[Mark]>) {
    hold(
        ed,
        path,
        Held {
            bytes,
            marks,
            clean: Some(clean),
        },
    );
}

fn hold(ed: &mut Editor, path: Arc<Path>, held: Held) {
    if let Some(shown) = ed.ext.get_mut::<Shown>() {
        shown.withdrawn.remove(&path);
    }
    ed.ext.get_or_default::<Memory>().0.insert(path, held);
}

/// Drops what [`provide`] gave `path`. A window can keep showing a picture decoded from it.
pub fn withdraw(ed: &mut Editor, path: &Path) {
    let held = ed
        .ext
        .get_mut::<Memory>()
        .and_then(|memory| memory.0.remove_entry(path));
    if let Some((path, _)) = held {
        ed.ext.get_or_default::<Shown>().withdrawn.insert(path);
    }
}

pub type Resolver = Rc<dyn Fn(&mut Cx<'_>, BufferId)>;

#[derive(Default)]
struct Resolvers {
    list: Vec<(UnitId, Resolver)>,
    asked: FxHashSet<BufferId>,
}

/// A resolver gets one chance per visible buffer without a picture and may supply it later.
pub fn add_resolver(reg: &mut Registrar<'_>, resolver: Resolver) {
    let unit = reg.unit();
    let ed = reg.editor();
    ed.ext.get_or_default::<Resolvers>().list.push((unit, resolver));
    ed.units.record(
        unit,
        Box::new(move |cx| {
            if let Some(resolvers) = cx.editor().ext.get_mut::<Resolvers>() {
                resolvers.list.retain(|(owner, _)| *owner != unit);
            }
        }),
    );
}

/// Return whether the handler consumed the pixel deltas. Positive means right and down.
pub type Wheeler = Rc<dyn Fn(&mut Cx<'_>, BufferId, (i64, i64)) -> bool>;

#[derive(Default)]
struct Wheelers(Vec<(UnitId, Wheeler)>);

pub fn add_wheeler(reg: &mut Registrar<'_>, wheeler: Wheeler) {
    let unit = reg.unit();
    let ed = reg.editor();
    ed.ext.get_or_default::<Wheelers>().0.push((unit, wheeler));
    ed.units.record(
        unit,
        Box::new(move |cx| {
            if let Some(wheelers) = cx.editor().ext.get_mut::<Wheelers>() {
                wheelers.0.retain(|(owner, _)| *owner != unit);
            }
        }),
    );
}

/// Pictures consume the wheel even when they fit. `cells` already includes `mouse.wheel_scroll_lines`.
pub fn wheel(cx: &mut Cx<'_>, view: ViewId, cells: (f32, f32)) -> bool {
    let ed = cx.editor();
    let Some(v) = ed.views.get(view) else {
        return false;
    };
    let buffer = v.buffer;
    if shown(ed, buffer).is_none() {
        return false;
    }
    let params = v.layout.params();
    let pixels = |cells: f32, cell: u32| {
        let px = (cells * cell.max(1) as f32).round();
        if px.is_finite() { px as i64 } else { 0 }
    };
    let by = (pixels(cells.0, params.cell_w), pixels(cells.1, params.cell_h));
    if by == (0, 0) {
        return true;
    }
    let wheelers: Vec<Wheeler> = ed
        .ext
        .get::<Wheelers>()
        .map(|w| w.0.iter().map(|(_, w)| Rc::clone(w)).collect())
        .unwrap_or_default();
    if wheelers.iter().any(|wheeler| wheeler(cx, buffer, by)) {
        return true;
    }
    let metrics = cx.services().metrics.load_full();
    let mut found = Vec::new();
    areas(cx.editor(), |b| b == buffer, &metrics, &mut found);
    let Some(area) = found.iter().find(|a| a.view == view).map(|a| a.size) else {
        return true;
    };
    if let Some(showing) = cx
        .editor()
        .ext
        .get_mut::<Shown>()
        .and_then(|s| s.buffers.get_mut(&buffer))
        && let Some(size) = showing.views.get(&view).and_then(Placed::size)
    {
        let room = (size.0.saturating_sub(area.0), size.1.saturating_sub(area.1));
        if room != (0, 0) {
            // Start at the centred position so the first scroll doesn't jump to the edge.
            let from = showing.display.offset.unwrap_or((room.0 / 2, room.1 / 2));
            showing.display.offset = Some(scrolled_offset(from, by, room));
        }
    }
    true
}

pub fn scrolled_offset(from: (u32, u32), by: (i64, i64), room: (u32, u32)) -> (u32, u32) {
    let shift = |at: u32, by: i64, room: u32| {
        u32::try_from((i64::from(at.min(room)).saturating_add(by)).clamp(0, i64::from(room))).unwrap_or(0)
    };
    (shift(from.0, by.0, room.0), shift(from.1, by.1, room.1))
}

fn resolve(cx: &mut Cx<'_>) {
    let ed = cx.editor();
    let Some(resolvers) = ed.ext.get::<Resolvers>().filter(|r| !r.list.is_empty()) else {
        return;
    };
    let showing = ed.ext.get::<Shown>();
    let mut new: Vec<BufferId> = ed
        .views
        .values()
        .map(|view| view.buffer)
        .filter(|buffer| !resolvers.asked.contains(buffer))
        .filter(|buffer| showing.is_none_or(|s| !s.buffers.contains_key(buffer)))
        .collect();
    if new.is_empty() {
        return;
    }
    new.sort_unstable();
    new.dedup();
    let list: Vec<Resolver> = resolvers.list.iter().map(|(_, r)| Rc::clone(r)).collect();
    let Editor { buffers, ext, .. } = ed;
    if let Some(resolvers) = ext.get_mut::<Resolvers>() {
        resolvers.asked.retain(|buffer| buffers.get(*buffer).is_some());
        resolvers.asked.extend(new.iter().copied());
    }
    for buffer in new {
        for resolver in &list {
            resolver(cx, buffer);
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct Shown {
    buffers: FxHashMap<BufferId, Showing>,
    inline: FxHashMap<ViewId, Vec<ViewPlaced>>,
    pub(super) cache: Cache,
    checking_inline: bool,
    withdrawn: FxHashSet<Arc<Path>>,
    /// All windows share one timer for the earliest frame due.
    wake: Option<(Instant, TimerId)>,
    scratch: Scratch,
}

#[derive(Debug, Default)]
struct Scratch {
    areas: Vec<Area>,
    /// Keep both the requested key and the pixels still on screen until the replacement is ready.
    wanted: FxHashSet<Key>,
    current: FxHashSet<(BufferId, ViewId)>,
}

#[derive(Debug)]
struct Showing {
    display: Display,
    info: Option<Info>,
    /// The quarter turns of the decode `info` comes from.
    info_turns: u8,
    error: Option<Arc<str>>,
    views: FxHashMap<ViewId, Placed>,
    text_look: TextLook,
}

#[derive(Clone, Copy, Debug, Default)]
struct TextLook {
    numbered: bool,
    cursor: bool,
}

impl TextLook {
    fn take(ed: &mut Editor, buffer: BufferId) -> TextLook {
        let Some(b) = ed.buffers.get_mut(buffer) else {
            return TextLook::default();
        };
        let look = TextLook {
            numbered: !b.flags.contains(BufferFlags::NO_LINE_NUMBERS),
            cursor: b.ext.get::<NoCursor>().is_none(),
        };
        b.flags.insert(BufferFlags::NO_LINE_NUMBERS);
        b.ext.insert(NoCursor);
        look
    }

    fn give_back(self, ed: &mut Editor, buffer: BufferId) {
        let Some(b) = ed.buffers.get_mut(buffer) else {
            return;
        };
        if self.numbered {
            b.flags.remove(BufferFlags::NO_LINE_NUMBERS);
        }
        if self.cursor {
            b.ext.remove::<NoCursor>();
        }
    }
}

#[derive(Debug)]
struct Placed {
    key: Key,
    image: Option<Image>,
    visible: bool,
    /// The caption stays with these pixels while another page decodes.
    caption: Option<Arc<str>>,
    frame: usize,
    since: Instant,
}

impl Placed {
    fn size(&self) -> Option<(u32, u32)> {
        let rect = self.image?.rect;
        Some((rect.w, rect.h))
    }
}

pub fn show(ed: &mut Editor, buffer: BufferId, display: Display) {
    let info = match ed
        .ext
        .get_mut::<Shown>()
        .and_then(|shown| shown.buffers.get_mut(&buffer))
    {
        Some(showing) => {
            if showing.display.source != display.source || showing.display.stamp != display.stamp {
                showing.info = None;
                showing.error = None;
            }
            showing.display = display;
            showing.info
        }
        None => {
            let text_look = TextLook::take(ed, buffer);
            ed.ext.get_or_default::<Shown>().buffers.insert(
                buffer,
                Showing {
                    display,
                    info: None,
                    info_turns: 0,
                    error: None,
                    views: FxHashMap::default(),
                    text_look,
                },
            );
            None
        }
    };
    fold(ed, buffer, true, info);
}

pub fn hide(ed: &mut Editor, buffer: BufferId) {
    fold(ed, buffer, false, None);
    let Some(showing) = ed
        .ext
        .get_mut::<Shown>()
        .and_then(|shown| shown.buffers.remove(&buffer))
    else {
        return;
    };
    for view in showing.views.keys() {
        ViewImages::clear(ed, *view, ImageWriter::Show);
    }
    showing.text_look.give_back(ed, buffer);
}

pub(crate) fn file_moved(ed: &mut Editor, buffer: BufferId, old: &Path, new: &Path) {
    let Some(showing) = ed
        .ext
        .get_mut::<Shown>()
        .and_then(|shown| shown.buffers.get_mut(&buffer))
    else {
        return;
    };
    if *showing.display.source == *old {
        showing.display.source = Arc::from(new);
    }
}

pub fn display(ed: &Editor, buffer: BufferId) -> Option<&Display> {
    shown(ed, buffer).map(|s| &s.display)
}

pub fn info(ed: &Editor, buffer: BufferId) -> Option<Info> {
    shown(ed, buffer).and_then(|s| s.info)
}

/// Use current geometry and rotation. The last placement may predate a split or turn.
pub fn fitted_scale(cx: &mut Cx<'_>, buffer: BufferId) -> Option<f32> {
    let metrics = cx.services().metrics.load_full();
    let ed = cx.editor();
    let view = crate::list::target::selected_window(ed)?;
    let showing = shown(ed, buffer)?;
    let info = showing.info?;
    let natural = turned_size(
        (info.width, info.height),
        showing.info_turns.abs_diff(showing.display.turns),
    );
    let mut found = Vec::new();
    areas(ed, |b| b == buffer, &metrics, &mut found);
    let space = found.iter().find(|a| a.view == view)?.size;
    let scale = fit_scale(natural, space) as f32;
    (scale > 0.0).then_some(scale)
}

/// Hide all text because a picture may cover only part of the window.
fn fold(ed: &mut Editor, buffer: BufferId, on: bool, info: Option<Info>) {
    let ns = namespace(ed, FOLD_NAMESPACE);
    let Some(b) = ed.buffers.get_mut(buffer) else {
        return;
    };
    let len = b.text().len();
    let fold = (on && len > 0).then(|| Decoration {
        range: 0..len,
        kind: DecorKind::Fold {
            placeholder: FoldPlaceholder::None,
            reveal: Reveal::Never,
        },
        priority: 0,
        scope: DecorScope::Buffer,
        gravity: (Gravity::Left, Gravity::Right),
        evaporate: false,
        data: info.map(|info| Arc::new(info) as ned_base::Payload),
    });
    b.derived().decor.replace(ns, None, fold.into_iter().collect());
}

fn shown(ed: &Editor, buffer: BufferId) -> Option<&Showing> {
    ed.ext.get::<Shown>()?.buffers.get(&buffer)
}

#[derive(Debug)]
struct Area {
    view: ViewId,
    buffer: BufferId,
    /// The text area's size in pixels.
    size: (u32, u32),
}

pub(crate) fn sync(cx: &mut Cx<'_>) {
    resolve(cx);
    let ed = cx.editor();
    let pictures = inline::retain(ed);
    let busy = ed
        .ext
        .get::<Shown>()
        .is_some_and(|shown| in_windows(ed, shown) || !shown.inline.is_empty());
    if !busy && !pictures {
        return;
    }
    let now = cx.services().clock.now();
    let metrics = cx.services().metrics.load_full();
    let ed = cx.editor();
    let mut shown = ed.ext.remove::<Shown>().unwrap_or_default();
    let mut scratch = std::mem::take(&mut shown.scratch);
    areas(
        ed,
        |buffer| shown.buffers.contains_key(&buffer),
        &metrics,
        &mut scratch.areas,
    );
    let mut starts = Vec::new();
    place_all(ed, &mut shown, &mut scratch, now, &mut starts);
    place_inline(ed, &mut shown, &mut scratch, &mut starts);
    let cap = u64::try_from(opt(ed, CACHE_MB, BufferId::default(), ViewId::default()))
        .unwrap_or(1)
        .saturating_mul(1024 * 1024);
    shown.cache.trim(&scratch.wanted, cap);
    let cache = &mut shown.cache;
    shown
        .withdrawn
        .retain(|path| cache.forget(path, |key| scratch.wanted.contains(key)));
    scratch.areas.clear();
    scratch.wanted.clear();
    let starts: Vec<(Key, CancelToken, u64)> = starts
        .into_iter()
        .map(|(key, cancel)| {
            let ticket = shown.cache.begin(key.clone(), cancel.clone());
            (key, cancel, ticket)
        })
        .collect();
    shown.scratch = scratch;
    if !shown.checking_inline {
        let checks = shown.cache.inline_checks();
        if !checks.is_empty() {
            shown.checking_inline = true;
            check_inline(cx, checks);
        }
    }
    cx.editor().ext.insert(shown);
    for (key, cancel, ticket) in starts {
        start(cx, key, cancel, ticket);
    }
    schedule_animation(cx.editor());
}

/// Include previous windows so the last picture can be cleared before we skip layout.
fn in_windows(ed: &Editor, shown: &Shown) -> bool {
    !shown.withdrawn.is_empty()
        || shown.buffers.values().any(|showing| !showing.views.is_empty())
        || ed
            .views
            .values()
            .any(|view| shown.buffers.contains_key(&view.buffer))
}

/// Text area sizes in pixels, including floating windows.
pub fn text_areas(cx: &mut Cx<'_>, wants: impl Fn(BufferId) -> bool) -> Vec<(ViewId, BufferId, (u32, u32))> {
    let metrics = cx.services().metrics.load_full();
    let mut out = Vec::new();
    areas(cx.editor(), wants, &metrics, &mut out);
    out.into_iter()
        .map(|area| (area.view, area.buffer, area.size))
        .collect()
}

fn areas(ed: &Editor, wants: impl Fn(BufferId) -> bool, fallback: &MetricsTable, out: &mut Vec<Area>) {
    for frame in crate::view::ops::visible_frames(ed) {
        let metrics = frame.metrics.as_deref().unwrap_or(fallback);
        let ch = u32::from(metrics.cell_h.max(1));
        // Until redisplay the gutter may belong to the previous buffer. Pictures hide line
        // numbers unless the window overrides that setting.
        let showing = |view: ViewId| {
            ed.views
                .get(view)
                .filter(|v| wants(v.buffer))
                .map(|v| (v.buffer, v.numbers.map_or(0, |_| v.layout.gutter_cols())))
        };
        let mode_line = |view| crate::redisplay::mode_line_rows(ed, view);
        for place in frame_layout::layout(frame, metrics, &mode_line).views {
            if let Some((buffer, gutter)) = showing(place.view) {
                out.push(Area {
                    view: place.view,
                    buffer,
                    size: (metrics.col_x(place.cols.saturating_sub(gutter)), place.rows * ch),
                });
            }
        }
        for float in &frame.floats {
            if let Some((buffer, gutter)) = showing(float.view) {
                let (cols, rows) = (u32::from(float.size.0), u32::from(float.size.1));
                out.push(Area {
                    view: float.view,
                    buffer,
                    size: (metrics.col_x(cols.saturating_sub(gutter)), rows * ch),
                });
            }
        }
    }
}

/// When a window switches buffers, both use the same [`ImageWriter::Show`] entry in [`ViewImages`].
/// Clearing the previous picture last would erase a cached picture placed immediately on return.
fn place_all(
    ed: &mut Editor,
    shown: &mut Shown,
    scratch: &mut Scratch,
    now: Instant,
    starts: &mut Vec<(Key, CancelToken)>,
) {
    forget_gone(ed, shown, &scratch.areas, &mut scratch.current);
    for area in &scratch.areas {
        place(ed, shown, area, now, starts, &mut scratch.wanted);
    }
}

fn place(
    ed: &mut Editor,
    shown: &mut Shown,
    area: &Area,
    now: Instant,
    starts: &mut Vec<(Key, CancelToken)>,
    wanted: &mut FxHashSet<Key>,
) {
    let Some(showing) = shown.buffers.get_mut(&area.buffer) else {
        return;
    };
    ed.flush(area.buffer);
    let display = &showing.display;
    let visit = ed.buffers.get(area.buffer).filter(|b| {
        b.file
            .as_ref()
            .is_some_and(|file| file.path == display.source.as_ref())
    });
    let stamp = match visit {
        Some(b) if b.modified() => Stamp::Buffer(area.buffer, b.version()),
        Some(b) => Stamp::Display(FileStamp::of(b)),
        None => Stamp::Display(FileStamp {
            stat: display.stamp,
            fingerprint: None,
        }),
    };
    let offset = display.offset;
    let sizing = match display.zoom {
        Zoom::Fit => Sizing::Fit {
            width: area.size.0,
            height: area.size.1,
        },
        Zoom::Scale(factor) => Sizing::Scale(factor),
    };
    let key = shown.cache.display_key(Key {
        path: Arc::clone(&display.source),
        stamp,
        sizing: SizingKey::of(sizing),
        turns: display.turns % 4,
    });
    let placed = showing.views.entry(area.view).or_insert_with(|| Placed {
        key: key.clone(),
        image: None,
        visible: true,
        caption: None,
        frame: 0,
        since: now,
    });
    match shown.cache.get(&key) {
        Some(Slot::Ready(ready)) => {
            if placed.key != key {
                placed.key = key.clone();
                placed.frame = 0;
                placed.since = now;
            }
            advance(placed, ready, now);
            let info = ready.decoded.info;
            showing.info_turns = key.turns;
            if showing.info != Some(info) {
                showing.info = Some(info);
                fold(ed, area.buffer, true, Some(info));
            }
            if placed.caption != display.caption {
                placed.caption.clone_from(&display.caption);
            }
            showing.error = None;
            let image = image(ready, placed.frame, ready.decoded.shown, area.size, offset);
            if placed.image != Some(image) {
                placed.image = Some(image);
                ViewImages::set(
                    ed,
                    area.view,
                    ImageWriter::Show,
                    vec![ViewPlaced { image, rows: None }],
                );
            }
        }
        Some(Slot::Failed(message)) => {
            let message = Arc::clone(message);
            // On failure reuse the old pixels only if the size alone changed.
            if placed.key != key
                && placed.key.same_picture(&key)
                && keep_showing(ed, &shown.cache, placed, &key, area, now, offset)
            {
                wanted.insert(placed.key.clone());
            } else {
                showing.error = Some(message);
                if placed.image.take().is_some() {
                    ViewImages::clear(ed, area.view, ImageWriter::Show);
                }
            }
        }
        pending => {
            let missing = pending.is_none();
            let disk_differs = visit
                .and_then(|b| b.ext.get::<FileSync>())
                .is_some_and(FileSync::disk_differs);
            if placed.key != key {
                wanted.insert(placed.key.clone());
                keep_showing(ed, &shown.cache, placed, &key, area, now, offset);
            }
            // A zoom can stretch the cached picture until the conflict is settled.
            if disk_differs && !matches!(stamp, Stamp::Buffer(..)) {
                return;
            }
            if missing && !starts.iter().any(|(k, _)| *k == key) {
                starts.push((key.clone(), CancelToken::detached()));
            }
        }
    }
    wanted.insert(key);
}

fn place_inline(
    ed: &mut Editor,
    shown: &mut Shown,
    scratch: &mut Scratch,
    starts: &mut Vec<(Key, CancelToken)>,
) {
    let mut placed: FxHashMap<ViewId, Vec<ViewPlaced>> = FxHashMap::default();
    let mut failures = Vec::new();
    let mut ahead = Vec::new();
    let mut waiting = scratch
        .wanted
        .iter()
        .any(|key| matches!(shown.cache.peek(key), None | Some(Slot::Pending { .. })));
    for view in crate::view::ops::visible_windows(ed) {
        let Some(buffer) = ed.views.get(view).map(|v| v.buffer) else {
            continue;
        };
        if inline::of(ed, buffer).is_none() {
            continue;
        }
        let Some((page, width, cell_h)) = crate::view::view::with_layout(ed, view, |layout, doc| {
            let page = layout.page_decorations(doc, INLINE_LOOKAHEAD_ROWS);
            let width = layout.params().grid().col_x(layout.text_cols());
            (page, width, layout.params().cell_h.max(1))
        }) else {
            continue;
        };
        let images = placed.entry(view).or_default();
        let Some(pictures) = inline::of(ed, buffer) else {
            continue;
        };
        for (decor, visible) in page {
            let Some(picture) = pictures.get(&decor) else {
                continue;
            };
            // The error row stays until the preview is reloaded.
            if picture.failed {
                continue;
            }
            let size = (width, u32::from(picture.rows) * cell_h);
            let key = Key {
                path: Arc::clone(&picture.path),
                stamp: Stamp::Inline,
                sizing: SizingKey::of(Sizing::Fit {
                    width: size.0,
                    height: size.1,
                }),
                turns: 0,
            };
            if !visible {
                ahead.push(key);
                continue;
            }
            match shown.cache.get(&key) {
                Some(Slot::Ready(ready)) => images.push(ViewPlaced {
                    image: image(ready, 0, ready.decoded.shown, size, None),
                    rows: Some(decor),
                }),
                Some(Slot::Failed(reason)) => failures.push((buffer, decor, Arc::clone(reason))),
                pending => {
                    waiting = true;
                    if pending.is_none() && !starts.iter().any(|(k, _)| *k == key) {
                        starts.push((key.clone(), CancelToken::detached()));
                    }
                }
            }
            scratch.wanted.insert(key);
        }
    }
    // Read ahead only after every window has its visible pictures. A scroll discards obsolete reads
    // through the cache's wanted set, without disturbing the decorations reserving their rows.
    if !waiting {
        for key in ahead {
            if scratch.wanted.insert(key.clone()) && shown.cache.get(&key).is_none() {
                starts.push((key, CancelToken::detached()));
            }
        }
    }
    for (buffer, decor, reason) in failures {
        inline::show_error(ed, buffer, decor, &reason);
        // Another window may already have a decode for its width. The rows are gone there too.
        for (view, images) in &mut placed {
            if ed.views.get(*view).is_some_and(|v| v.buffer == buffer) {
                images.retain(|image| image.rows != Some(decor));
            }
        }
    }
    let gone: Vec<ViewId> = shown
        .inline
        .keys()
        .filter(|view| !placed.contains_key(view))
        .copied()
        .collect();
    for view in gone {
        shown.inline.remove(&view);
        ViewImages::clear(ed, view, ImageWriter::Inline);
    }
    for (view, images) in placed {
        if shown.inline.get(&view) != Some(&images) {
            ViewImages::set(ed, view, ImageWriter::Inline, images.clone());
            shown.inline.insert(view, images);
        }
    }
}

fn keep_showing(
    ed: &mut Editor,
    cache: &Cache,
    placed: &mut Placed,
    key: &Key,
    area: &Area,
    now: Instant,
    offset: Option<(u32, u32)>,
) -> bool {
    let Some(Slot::Ready(ready)) = cache.peek(&placed.key) else {
        return false;
    };
    if placed.image.is_none() {
        return false;
    }
    advance(placed, ready, now);
    let size = if placed.key.same_picture(key) {
        let info = ready.decoded.info;
        shown_size((info.width, info.height), key.sizing.sizing())
    } else {
        ready.decoded.shown
    };
    let image = image(ready, placed.frame, size, area.size, offset);
    if placed.image != Some(image) {
        placed.image = Some(image);
        ViewImages::set(
            ed,
            area.view,
            ImageWriter::Show,
            vec![ViewPlaced { image, rows: None }],
        );
    }
    true
}

fn image(
    ready: &Ready,
    frame: usize,
    shown: (u32, u32),
    area: (u32, u32),
    offset: Option<(u32, u32)>,
) -> Image {
    let (w, h) = shown;
    let place = |area: u32, side: u32, from: Option<u32>| {
        let at = match from {
            Some(from) if side > area => -i64::from(from.min(side - area)),
            _ => (i64::from(area) - i64::from(side)) / 2,
        };
        i32::try_from(at).unwrap_or(if at < 0 { i32::MIN } else { i32::MAX })
    };
    Image {
        id: ready.ids[frame.min(ready.ids.len().saturating_sub(1))],
        rect: RectPx {
            x: place(area.0, w, offset.map(|o| o.0)),
            y: place(area.1, h, offset.map(|o| o.1)),
            w,
            h,
        },
        fit: ImageFit::Stretch,
    }
}

fn advance(placed: &mut Placed, ready: &Ready, now: Instant) {
    let frames = &ready.decoded.frames;
    if frames.len() < 2 {
        return;
    }
    let cycle: Duration = frames.iter().map(|f| f.delay).sum();
    let mut elapsed = now.saturating_duration_since(placed.since);
    if cycle > Duration::ZERO && elapsed >= cycle {
        // Skip whole cycles to avoid replaying every missed frame after a long pause.
        let skipped = cycle * u32::try_from(elapsed.as_nanos() / cycle.as_nanos()).unwrap_or(u32::MAX);
        placed.since += skipped;
        elapsed = elapsed.saturating_sub(skipped);
    }
    while let Some(frame) = frames.get(placed.frame)
        && elapsed >= frame.delay
        && frame.delay > Duration::ZERO
    {
        elapsed -= frame.delay;
        placed.since += frame.delay;
        placed.frame = (placed.frame + 1) % frames.len();
    }
}

fn next_due(shown: &Shown) -> Option<Instant> {
    shown
        .buffers
        .values()
        .flat_map(|showing| showing.views.values())
        .filter(|placed| placed.visible && placed.image.is_some())
        .filter_map(|placed| match shown.cache.peek(&placed.key) {
            Some(Slot::Ready(ready)) if ready.decoded.frames.len() > 1 => {
                let frame = ready.decoded.frames.get(placed.frame)?;
                Some(placed.since + frame.delay)
            }
            _ => None,
        })
        .min()
}

fn forget_gone(
    ed: &mut Editor,
    shown: &mut Shown,
    areas: &[Area],
    current: &mut FxHashSet<(BufferId, ViewId)>,
) {
    current.clear();
    current.extend(areas.iter().map(|a| (a.buffer, a.view)));
    let mut gone = Vec::new();
    for (buffer, showing) in &mut shown.buffers {
        showing.views.retain(|view, placed| {
            let keep = current.contains(&(*buffer, *view));
            if !keep && placed.image.is_some() {
                gone.push(*view);
            }
            keep
        });
    }
    shown
        .buffers
        .retain(|buffer, _| ed.buffers.get(*buffer).is_some());
    for view in gone {
        ViewImages::clear(ed, view, ImageWriter::Show);
    }
}

/// The mode line hashes these inputs before formatting the text.
#[derive(Debug, Hash)]
pub(crate) enum PictureLine<'a> {
    Text(&'a str),
    Image(Info, u32),
}

impl PictureLine<'_> {
    pub(crate) fn text(&self) -> String {
        match self {
            Self::Text(text) => format!(" {text}"),
            Self::Image(info, width) => {
                let natural = u64::from(info.width.max(1));
                let percent = (u64::from(*width) * 100 + natural / 2) / natural;
                let frames = if info.more_frames {
                    format!(" {}+ frames", info.frames)
                } else if info.frames > 1 {
                    format!(" {} frames", info.frames)
                } else {
                    String::new()
                };
                format!(
                    " {} {}x{} {percent}%{frames}",
                    info.format.name(),
                    info.width,
                    info.height
                )
            }
        }
    }
}

/// The picture in this window can differ from the one the buffer has requested.
pub(crate) fn picture_line(ed: &Editor, buffer: BufferId, view: ViewId) -> Option<PictureLine<'_>> {
    let shown = ed.ext.get::<Shown>()?;
    let showing = shown.buffers.get(&buffer)?;
    if let Some(error) = &showing.error {
        return Some(PictureLine::Text(error.trim()));
    }
    let placed = showing.views.get(&view)?;
    let (width, _) = placed.size()?;
    if let Some(caption) = &placed.caption {
        return Some(PictureLine::Text(caption));
    }
    let Slot::Ready(ready) = shown.cache.peek(&placed.key)? else {
        return None;
    };
    Some(PictureLine::Image(ready.decoded.info, width))
}

async fn inline_stamp(core: &AsyncCx, path: &Path, stat: Stat) -> io::Result<InlineStamp> {
    if let Some(stamp) = InlineStamp::metadata(stat) {
        return Ok(stamp);
    }
    let services = core.services();
    let bytes = services.vfs.read_max(path, MAX_FILE_BYTES).await?;
    services
        .cpu
        .run(Prio::Background, CancelToken::detached(), move |_| {
            InlineStamp::Fingerprint(xxh3_128(&bytes))
        })
        .await
        .map_err(|_| io::ErrorKind::Interrupted.into())
}

fn check_inline(cx: &mut Cx<'_>, checks: Vec<(Key, ImageId)>) {
    cx.spawn(TaskScope::Detached, "image.check", move |core| {
        Box::pin(async move {
            // Windows at different widths share a single read of the encoded file.
            let mut files: FxHashMap<Arc<Path>, Vec<_>> = FxHashMap::default();
            for (key, id) in checks {
                files.entry(Arc::clone(&key.path)).or_default().push((key, id));
            }
            let files: Vec<_> = files.into_iter().collect();
            let paths = files.iter().map(|(path, _)| path.to_path_buf()).collect();
            let mut checked = Vec::new();
            if let Ok(stats) = core.services().vfs.stat_many_checked(paths).await {
                for ((path, entries), stat) in files.into_iter().zip(stats) {
                    let stamp = match stat {
                        Ok(stat) => inline_stamp(&core, &path, stat).await,
                        Err(err) => Err(err),
                    };
                    let now = match stamp.map_err(|err| err.kind()) {
                        Ok(now) => Some(now),
                        Err(io::ErrorKind::NotFound | io::ErrorKind::FileTooLarge) => None,
                        Err(_) => continue,
                    };
                    checked.push((entries, now));
                }
            }
            let _ = core.update(|cx| {
                let Some(shown) = cx.editor().ext.get_mut::<Shown>() else {
                    return;
                };
                shown.checking_inline = false;
                for (entries, stamp) in checked {
                    for (key, id) in entries {
                        shown.cache.checked_inline(&key, id, stamp.as_ref());
                    }
                }
                sync(cx);
            });
        })
    });
}

fn start(cx: &mut Cx<'_>, key: Key, cancel: CancelToken, ticket: u64) {
    // Snapshot the same revision that supplied the cache key. Flatten it on the decoder thread.
    enum Source {
        Text(ned_text::Text),
        Bytes(Bytes),
    }
    let text = match key.stamp {
        Stamp::Buffer(buffer, _) => cx.editor().buffers.get(buffer).map(|b| b.text().clone()),
        _ => None,
    };
    cx.spawn(TaskScope::Detached, "image.decode", move |core| {
        Box::pin(async move {
            let services = core.services();
            let (vfs, cpu) = (Arc::clone(&services.vfs), services.cpu.clone());
            let (held, clean) = core
                .read(|r| {
                    let ed = r.editor();
                    let held = ed.ext.get::<Memory>()?.0.get(&key.path).cloned()?;
                    let clean = held
                        .clean
                        .as_ref()
                        .filter(|_| !held.marks.is_empty())
                        .and_then(|clean| {
                            let clean = Key {
                                path: Arc::clone(clean),
                                ..key
                            };
                            match ed.ext.get::<Shown>()?.cache.peek(&clean)? {
                                Slot::Ready(ready) => Some(Arc::clone(&ready.decoded)),
                                _ => None,
                            }
                        });
                    Some((Some(held), clean))
                })
                .ok()
                .flatten()
                .unwrap_or((None, None));
            // Stamp before reading so a concurrent replacement is noticed on the next render.
            let inline_stamp = if held.is_none() && key.stamp == Stamp::Inline {
                let Ok(stat) = crate::command::args::cancellable(&cancel, vfs.stat(&key.path)).await else {
                    return;
                };
                stat.ok().and_then(InlineStamp::metadata)
            } else {
                None
            };
            let (read, marks): (_, Arc<[Mark]>) = match (text, held) {
                (Some(text), _) if text.len() as u64 > MAX_FILE_BYTES => {
                    (Err(io::ErrorKind::FileTooLarge.into()), Arc::from([]))
                }
                (Some(text), _) => (Ok(Source::Text(text)), Arc::from([])),
                (_, Some(held)) => (Ok(Source::Bytes(held.bytes)), held.marks),
                (_, None) => {
                    let read = vfs.read_max(&key.path, MAX_FILE_BYTES);
                    match crate::command::args::cancellable(&cancel, read).await {
                        Ok(read) => (read.map(Source::Bytes), Arc::from([])),
                        Err(_) => return,
                    }
                }
            };
            let outcome = match read {
                Ok(source) => {
                    let (named, sizing, turns) = (Format::of_path(&key.path), key.sizing.sizing(), key.turns);
                    let fingerprint =
                        key.is_preview() || (key.stamp == Stamp::Inline && inline_stamp.is_none());
                    let decoded = cpu
                        .run(Prio::Interactive, cancel, move |tok| {
                            if let Some(marked) = clean.and_then(|clean| redraw_marks(&clean, turns, &marks))
                            {
                                return Ok((marked, None));
                            }
                            let bytes = match source {
                                Source::Text(text) => Bytes::from(text.slice(0..text.len()).to_string()),
                                Source::Bytes(bytes) => bytes,
                            };
                            let decoded =
                                contained(|| decode_marked(&bytes, named, sizing, turns, &marks, tok))?;
                            Ok((decoded, fingerprint.then(|| xxh3_128(&bytes))))
                        })
                        .await;
                    match decoded {
                        Ok(Ok((decoded, hash))) => Outcome::Decoded(decoded, hash),
                        Err(_) | Ok(Err(DecodeError::Cancelled)) => Outcome::Cancelled,
                        Ok(Err(err)) => Outcome::Failed(err.to_string()),
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => Outcome::Failed(gone(&key.path)),
                Err(err) => Outcome::Failed(err.to_string()),
            };
            let _ = core.update(|cx| arrived(cx, &key, ticket, outcome, inline_stamp));
        })
    });
}

fn gone(path: &Path) -> String {
    let name = path
        .file_name()
        .map_or_else(|| path.to_string_lossy(), |n| n.to_string_lossy());
    format!("{name} is gone from disk")
}

/// An uncaught decoder panic would leave the cache entry pending indefinitely.
fn contained(decode: impl FnOnce() -> Result<Decoded, DecodeError>) -> Result<Decoded, DecodeError> {
    trace::catch(decode).unwrap_or_else(|panic| {
        tracing::error!("image.decode: the decoder panicked: {panic}");
        let message = panic.message;
        Err(DecodeError::Invalid(format!("the decoder failed: {message}")))
    })
}

fn arrived(cx: &mut Cx<'_>, key: &Key, ticket: u64, outcome: Outcome, inline_stamp: Option<InlineStamp>) {
    let reduced = match &outcome {
        Outcome::Decoded(decoded, _) => reduced(decoded),
        _ => None,
    };
    let finished = cx
        .editor()
        .ext
        .get_mut::<Shown>()
        .is_some_and(|shown| shown.cache.finish(key, ticket, outcome, inline_stamp));
    if !finished {
        return;
    }
    if let Some((width, height)) = reduced {
        let name = key
            .path
            .file_name()
            .map_or_else(|| key.path.to_string_lossy(), |n| n.to_string_lossy());
        cx.editor().message(format!(
            "{name}: decoded at {width}x{height} to stay within {} MB",
            MAX_IMAGE_BYTES / (1024 * 1024)
        ));
    }
    sync(cx);
}

/// Only warn about blur from decode limits. Zooming past a raster's natural size is expected.
fn reduced(decoded: &Decoded) -> Option<(u32, u32)> {
    let pixels = &decoded.frames.first()?.pixels;
    let (mut width, mut height) = decoded.shown;
    if decoded.info.format != Format::Svg {
        width = width.min(decoded.info.width);
        height = height.min(decoded.info.height);
    }
    (pixels.width < width || pixels.height < height).then_some((pixels.width, pixels.height))
}

/// An occluded frame can share the redraw clock with another frame still on screen.
pub(crate) fn animation_visibility(ed: &mut Editor, windows: &[ViewId]) {
    let Some(shown) = ed.ext.get_mut::<Shown>() else {
        return;
    };
    let mut changed = false;
    for showing in shown.buffers.values_mut() {
        for (view, placed) in &mut showing.views {
            let visible = windows.contains(view);
            changed |= visible != placed.visible;
            placed.visible = visible;
        }
    }
    if changed {
        schedule_animation(ed);
    }
}

fn schedule_animation(ed: &mut Editor) {
    let Some(shown) = ed.ext.get_mut::<Shown>() else {
        return;
    };
    let due = next_due(shown);
    if shown.wake.map(|(at, _)| at) == due {
        return;
    }
    if let Some((_, timer)) = shown.wake.take() {
        ed.timers.cancel(timer);
    }
    let Some(due) = due else {
        return;
    };
    let tick = Callback::Rust(Rc::new(move |cx, _| {
        if let Some(shown) = cx.editor().ext.get_mut::<Shown>()
            && shown.wake.is_some_and(|(at, _)| at == due)
        {
            shown.wake = None;
            sync(cx);
        }
        Ok(Value::Nil)
    }));
    shown.wake = Some((due, ed.timers.add_redraw(due, tick)));
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::image::cache::tests::picture;

    #[test]
    fn preview_edits_keep_anchors_and_decodes_until_the_picture_changes() {
        let mut ed = Editor::new(ned_display::RouteEpoch::new());
        let buf = ed.create_buffer(crate::buffer::BufferSpec::scratch("preview"));
        let wanted = [(0, Arc::<Path>::from(Path::new("a.png")))];
        let update = |ed: &mut Editor| inline::update(ed, buf, &wanted, 12);
        update(&mut ed);
        let id = *inline::of(&ed, buf).unwrap().keys().next().unwrap();
        let key = Key {
            path: Arc::clone(&wanted[0].1),
            stamp: Stamp::Inline,
            sizing: SizingKey::Fit(40, 40),
            turns: 0,
        };
        let cancel = CancelToken::detached();
        let ticket = ed
            .ext
            .get_or_default::<Shown>()
            .cache
            .begin(key.clone(), cancel.clone());
        update(&mut ed);
        assert!(!cancel.is_cancelled());
        let cache = &mut ed.ext.get_mut::<Shown>().unwrap().cache;
        assert!(cache.inline_checks().is_empty());
        let stamp = InlineStamp::metadata(Stat {
            entry_time: Some(SystemTime::UNIX_EPOCH + Duration::from_millis(1)),
            ..Stat::default()
        })
        .unwrap();
        assert!(cache.finish(
            &key,
            ticket,
            Outcome::Decoded(picture(1), None),
            Some(stamp.clone())
        ));
        let (checked, first) = cache.inline_checks().pop().unwrap();
        cache.checked_inline(&checked, first, Some(&stamp));
        update(&mut ed);
        assert!(inline::of(&ed, buf).unwrap().contains_key(&id));
        let cache = &mut ed.ext.get_mut::<Shown>().unwrap().cache;
        assert!(matches!(cache.peek(&key), Some(Slot::Ready(_))));
        let (checked, same) = cache.inline_checks().pop().unwrap();
        assert_eq!(first, same);
        cache.checked_inline(&checked, same, None);
        assert!(cache.peek(&key).is_none());
    }

    #[test]
    fn a_render_during_a_failed_read_retries_before_showing_an_error() {
        let mut ed = Editor::new(ned_display::RouteEpoch::new());
        let text = ned_text::Text::from("picture\n");
        let buf = ed.create_buffer(crate::buffer::BufferSpec::scratch("preview").with_text(text));
        let frame = ed.create_frame(buf, (640, 480), 1.0);
        let view = ed.focused_view(frame).unwrap();
        ed.views[view].layout.set_rows(3);
        let wanted = [(0, Arc::<Path>::from(Path::new("fixed.png")))];
        inline::update(&mut ed, buf, &wanted, 12);
        let mut shown = Shown::default();
        let mut starts = Vec::new();
        place_inline(&mut ed, &mut shown, &mut Scratch::default(), &mut starts);
        let (key, cancel) = starts.pop().unwrap();
        let ticket = shown.cache.begin(key.clone(), cancel);
        ed.ext.insert(shown);
        inline::update(&mut ed, buf, &wanted, 12);
        let mut shown = ed.ext.remove::<Shown>().unwrap();
        assert!(
            shown
                .cache
                .finish(&key, ticket, Outcome::Failed("old bytes".into()), None)
        );
        place_inline(&mut ed, &mut shown, &mut Scratch::default(), &mut starts);
        assert_eq!(starts.len(), 1);
        let (retry, cancel) = starts.pop().unwrap();
        assert_eq!(retry, key);
        let ticket = shown.cache.begin(retry, cancel);
        assert!(
            shown
                .cache
                .finish(&key, ticket, Outcome::Decoded(picture(1), None), None)
        );
        place_inline(&mut ed, &mut shown, &mut Scratch::default(), &mut starts);
        assert_eq!(shown.inline[&view].len(), 1);
        assert!(shown.cache.inline_checks().is_empty());
        assert!(starts.is_empty());
    }

    #[test]
    fn inline_decodes_follow_the_page_and_release_the_old_page() {
        let mut ed = Editor::new(ned_display::RouteEpoch::new());
        let text = ned_text::Text::from("a\nb\nc\n");
        let buf = ed.create_buffer(crate::buffer::BufferSpec::scratch("illustrated").with_text(text));
        let frame = ed.create_frame(buf, (640, 480), 1.0);
        let view = ed.focused_view(frame).expect("window");
        ed.views[view].layout.set_rows(3);
        // Two pictures share a line. Only the first one's reserved rows are visible.
        for (at, path) in [(0, "a.png"), (0, "b.png"), (4, "c.png")] {
            inline::place_inline(&mut ed, buf, at, Path::new(path), 8).expect("picture placed");
        }
        let mut shown = Shown::default();
        let mut scratch = Scratch::default();
        let mut starts = Vec::new();
        place_inline(&mut ed, &mut shown, &mut scratch, &mut starts);
        let paths = |starts: &[(Key, CancelToken)]| {
            starts
                .iter()
                .map(|(k, _)| k.path.to_path_buf())
                .collect::<Vec<_>>()
        };
        assert_eq!(paths(&starts), [PathBuf::from("a.png")]);
        let (first, cancel) = starts.pop().expect("the visible read");
        let ticket = shown.cache.begin(first.clone(), cancel);
        shown
            .cache
            .finish(&first, ticket, Outcome::Decoded(picture(1), None), None);
        scratch.wanted.clear();
        place_inline(&mut ed, &mut shown, &mut scratch, &mut starts);
        assert_eq!(
            paths(&starts),
            [PathBuf::from("b.png")],
            "read ahead only after a.png landed"
        );
        let (near, cancel) = starts.pop().expect("read ahead");
        shown.cache.begin(near, cancel.clone());

        ed.views[view].layout.set_top(ned_layout::Top::at(2));
        scratch.wanted.clear();
        place_inline(&mut ed, &mut shown, &mut scratch, &mut starts);
        assert_eq!(paths(&starts), [PathBuf::from("c.png")]);
        shown.cache.trim(&scratch.wanted, 0);
        assert!(cancel.is_cancelled());
        assert!(
            shown.cache.peek(&first).is_none(),
            "the old page's pixels can be evicted"
        );
        assert_eq!(inline::of(&ed, buf).expect("reserved rows").len(), 3);
    }
}
