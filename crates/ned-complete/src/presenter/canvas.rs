// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Styled text for inline and floating completions. All ranges are byte offsets.
//! Overlays merge with the underlying syntax faces.

use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;

use ned_base::{BufferId, FaceId, FrameId, ViewId};
use ned_core::buffer::{BufferFlags, BufferKind, BufferSpec};
use ned_core::edit::{Caps, Origin};
use ned_core::view::float::{self, FloatAnchor};
use ned_core::{Cx, Editor};
use ned_text::{
    CursorRel, DecorKind, DecorScope, Decoration, Gravity, ProseStyle, Side, SpanKeys, SpanPatch, SpanProps,
    StyledText,
};

use super::render::RowId;

const CURRENT_NAMESPACE: &str = "complete.current";

const OVERLAY_NAMESPACE: &str = "complete.overlay";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Canvas {
    text: String,
    faces: Vec<(Range<usize>, FaceId)>,
    overlays: Vec<(Range<usize>, FaceId)>,
    prose: Vec<ProseSpan>,
    current: Option<usize>,
    menus: RowMenus,
    lines: usize,
    /// Virtual blanks after the first line, stored as (byte offset, count, face) and left out of the text.
    trail: Option<(usize, usize, FaceId)>,
}

/// Round variable-pitch advances up to whole cells so the next span starts
/// on a column boundary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ProseSpan {
    pub(crate) range: Range<usize>,
    pub(crate) face: FaceId,
    pub(crate) pct: u16,
    pub(crate) style: ProseStyle,
    pub(crate) cells: usize,
}

impl ProseSpan {
    fn at(&self, range: Range<usize>) -> ProseSpan {
        ProseSpan {
            range,
            ..self.clone()
        }
    }
}

/// Screen line, candidate and command. Group titles can offset the two indices.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct RowMenus(Vec<(usize, RowId, Option<&'static str>)>);

impl RowMenus {
    pub(super) fn get(&self, line: usize) -> Option<(RowId, Option<&'static str>)> {
        self.0
            .iter()
            .find(|(l, _, _)| *l == line)
            .map(|(_, row, cmd)| (*row, *cmd))
    }
}

impl Canvas {
    pub(super) fn row_menu(&mut self, row: RowId, name: Option<&'static str>) {
        self.menus.0.push((self.lines, row, name));
    }

    pub(crate) fn new() -> Canvas {
        Canvas::default()
    }

    pub(crate) fn push(&mut self, text: &str, face: Option<FaceId>) {
        let start = self.text.len();
        self.text.push_str(text);
        if let Some(face) = face
            && !text.is_empty()
        {
            self.faces.push((start..self.text.len(), face));
        }
    }

    pub(crate) fn push_styled(
        &mut self,
        text: &str,
        faces: impl IntoIterator<Item = (Range<usize>, FaceId)>,
    ) {
        let start = self.text.len();
        self.text.push_str(text);
        self.faces.extend(
            faces
                .into_iter()
                .map(|(r, face)| (start + r.start..start + r.end, face)),
        );
    }

    pub(crate) fn prose(&mut self, span: ProseSpan) {
        if span.range.start < span.range.end && span.range.end <= self.text.len() {
            self.prose.push(span);
        }
    }

    pub(crate) fn overlay(&mut self, range: Range<usize>, face: FaceId) {
        if range.start < range.end && range.end <= self.text.len() {
            self.overlays.push((range, face));
        }
    }

    pub(crate) fn newline(&mut self) {
        self.text.push('\n');
        self.lines += 1;
    }

    pub(crate) fn mark_current(&mut self) {
        self.current = Some(self.lines);
    }

    pub(crate) fn append(&mut self, other: &Canvas) {
        let base = self.text.len();
        let shift = |(r, face): &(Range<usize>, FaceId)| (base + r.start..base + r.end, *face);
        if let Some(line) = other.current {
            self.current = Some(self.lines + line);
        }
        self.menus.0.extend(
            other
                .menus
                .0
                .iter()
                .map(|(line, row, name)| (self.lines + line, *row, *name)),
        );
        self.text.push_str(&other.text);
        self.faces.extend(other.faces.iter().map(shift));
        self.overlays.extend(other.overlays.iter().map(shift));
        self.prose.extend(
            other
                .prose
                .iter()
                .map(|p| p.at(base + p.range.start..base + p.range.end)),
        );
        self.lines += other.lines;
    }

    pub(crate) fn line_width(&self) -> usize {
        let start = self.text.rfind('\n').map_or(0, |at| at + 1);
        let width = |text: &str| unicode_width::UnicodeWidthStr::width(text);
        // Prose at a large size or in a wide font can take more columns than its text, as well as fewer.
        let (text, columns) = self
            .prose
            .iter()
            .filter(|span| span.range.start >= start)
            .fold((0, 0), |(text, columns), span| {
                (text + width(&self.text[span.range.clone()]), columns + span.cells)
            });
        width(&self.text[start..]) - text + columns
    }

    pub(crate) fn text(&self) -> &str {
        &self.text
    }

    pub(crate) fn line_count(&self) -> usize {
        self.lines + usize::from(!self.text.is_empty() && !self.text.ends_with('\n'))
    }

    pub(crate) fn current(&self) -> Option<usize> {
        self.current
    }

    pub(crate) fn faces(&self) -> &[(Range<usize>, FaceId)] {
        &self.faces
    }

    pub(crate) fn arranged(&self, blank: usize, reverse: bool) -> Canvas {
        let mut lines: Vec<(usize, Range<usize>)> = self.line_ranges().into_iter().enumerate().collect();
        if reverse {
            lines.reverse();
        }
        let mut out = Canvas::new();
        for _ in 0..blank {
            out.newline();
        }
        for (k, (line, range)) in lines.into_iter().enumerate() {
            if k > 0 {
                out.newline();
            }
            if let Some((row, name)) = self.menus.get(line) {
                out.row_menu(row, name);
            }
            if self.current == Some(line) {
                out.mark_current();
            }
            let Range { start: from, end: to } = range;
            let within = |(r, face): &(Range<usize>, FaceId)| {
                let (start, end) = (r.start.max(from), r.end.min(to));
                (start < end).then(|| (start - from..end - from, *face))
            };
            let base = out.text.len();
            out.push_styled(&self.text[from..to], self.faces.iter().filter_map(within));
            for (r, face) in self.overlays.iter().filter_map(within) {
                out.overlay(base + r.start..base + r.end, face);
            }
            for span in &self.prose {
                let (start, end) = (span.range.start.max(from), span.range.end.min(to));
                if start < end {
                    out.prose(span.at(base + start - from..base + end - from));
                }
            }
        }
        out
    }

    /// Use virtual padding so the overline spans the card without changing row text.
    pub(crate) fn ruled(mut self, width: usize, face: FaceId) -> Canvas {
        let end = self.text.find('\n').unwrap_or(self.text.len());
        let pad = width.saturating_sub(unicode_width::UnicodeWidthStr::width(&self.text[..end]));
        self.overlay(0..end, face);
        self.trail = (pad > 0).then_some((end, pad, face));
        self
    }

    fn line_ranges(&self) -> Vec<Range<usize>> {
        let mut ranges = Vec::with_capacity(self.line_count());
        let mut start = 0;
        for (at, _) in self.text.match_indices('\n') {
            ranges.push(start..at);
            start = at + 1;
        }
        if start < self.text.len() {
            ranges.push(start..self.text.len());
        }
        ranges
    }
}

#[derive(Debug)]
pub(crate) struct Surface {
    pub(crate) buffer: BufferId,
    pub(crate) view: ViewId,
    shown: Option<Canvas>,
    face: Option<FaceId>,
    /// The card fill keeps text faces from exposing the frame background.
    base: Option<FaceId>,
    rounded: bool,
}

impl Surface {
    pub(crate) fn open(
        ed: &mut Editor,
        frame: FrameId,
        name: &str,
        place: (FloatAnchor, u16, (u16, u16)),
        border: Option<FaceId>,
        current: Option<FaceId>,
    ) -> Option<Surface> {
        let (anchor, z, size) = place;
        let mut spec = BufferSpec::new(name, BufferKind::Special)
            .internal("picker")
            .in_dir(PathBuf::new())
            .with_flags(BufferFlags::READ_ONLY | BufferFlags::NO_LINE_NUMBERS);
        spec.history = ned_text::undo::HistoryPolicy::None;
        let buffer = ed.create_buffer(spec);
        let Some(view) = float::open_sized(ed, frame, buffer, anchor, z, size) else {
            ed.kill_buffer(buffer);
            return None;
        };
        set_float(ed, view, |f| f.border = border);
        Some(Surface {
            buffer,
            view,
            shown: None,
            face: current,
            base: None,
            rounded: false,
        })
    }

    pub(crate) fn round_current(&mut self) {
        if !self.rounded {
            self.rounded = true;
            self.shown = None;
        }
    }

    pub(crate) fn set_base(&mut self, base: Option<FaceId>) {
        if self.base != base {
            self.base = base;
            self.shown = None;
        }
    }

    /// Moving just the current line must not rewrite the buffer.
    pub(crate) fn paint(&mut self, cx: &mut Cx<'_>, canvas: Canvas) {
        let same_text = self.shown.as_ref().is_some_and(|shown| {
            shown.text == canvas.text
                && shown.faces == canvas.faces
                && shown.overlays == canvas.overlays
                && shown.prose == canvas.prose
                && shown.trail == canvas.trail
                && shown.menus == canvas.menus
        });
        if same_text && self.shown.as_ref().map(Canvas::current) == Some(canvas.current()) {
            return;
        }
        if !same_text && !self.write(cx, &canvas) {
            return;
        }
        let ed = cx.editor();
        let ns = ned_core::decor::namespace(ed, CURRENT_NAMESPACE);
        let mut lines: Vec<Decoration> = Vec::new();
        for line in 0..canvas.line_count() {
            let current = canvas.current() == Some(line);
            if current && self.rounded {
                // Paint the card fill first so it shows through the rounded corners.
                let fill = self.base.map(|face| DecorKind::LineFace { face });
                let shape = self.face.map(|face| DecorKind::LineShape { face });
                let kinds = fill.into_iter().chain(shape);
                lines.extend(kinds.filter_map(|kind| current_line(ed, self.buffer, line, kind)));
                continue;
            }
            let face = if current { self.face } else { self.base };
            if let Some(face) = face {
                lines.extend(current_line(ed, self.buffer, line, DecorKind::LineFace { face }));
            }
        }
        if let Some(b) = ed.buffers.get_mut(self.buffer) {
            if canvas.menus.0.is_empty() {
                b.ext.remove::<RowMenus>();
            } else {
                b.ext.insert(canvas.menus.clone());
            }
            b.derived().decor.replace(ns, None, lines);
        }
        self.shown = Some(canvas);
    }

    fn write(&self, cx: &mut Cx<'_>, canvas: &Canvas) -> bool {
        let ed = cx.editor();
        ed.flush(self.buffer);
        let Some(len) = ed.buffers.get(self.buffer).map(|b| b.text().len()) else {
            return false;
        };
        let (range, insert) = match &self.shown {
            Some(shown) => ned_core::files::diff::changed_text(shown.text(), canvas.text()),
            None => (0..len, canvas.text()),
        };
        // A clock digit can change without moving any face boundaries.
        let keep_faces = range.len() == insert.len()
            && self
                .shown
                .as_ref()
                .is_some_and(|shown| shown.faces == canvas.faces && shown.prose == canvas.prose);
        let paint = if keep_faces {
            range.clone()
        } else {
            0..canvas.text.len()
        };
        if (!range.is_empty() || !insert.is_empty())
            && let Err(err) = cx
                .edit_with(self.buffer, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
                .and_then(|mut tx| tx.replace(range, insert))
        {
            tracing::warn!(target: "ned_complete", "a presenter cannot write its rows: {err}");
            return false;
        }
        let ed = cx.editor();
        ed.flush(self.buffer);
        let ns = ned_core::decor::namespace(ed, OVERLAY_NAMESPACE);
        let overlays = canvas.overlays.iter().map(|(range, face)| Decoration {
            range: range.clone(),
            kind: DecorKind::Highlight { face: *face },
            priority: 0,
            scope: DecorScope::Buffer,
            gravity: (Gravity::Right, Gravity::Left),
            evaporate: false,
            data: None,
        });
        let trail = canvas.trail.map(|(at, blanks, face)| {
            let text: Arc<str> = Arc::from(" ".repeat(blanks));
            let len = u32::try_from(text.len()).unwrap_or(u32::MAX);
            Decoration {
                range: at..at,
                kind: DecorKind::Inline {
                    text: StyledText {
                        text,
                        faces: Arc::from([(0..len, face)]),
                    },
                    side: Side::After,
                    cursor: CursorRel::BeforeText,
                },
                priority: 0,
                scope: DecorScope::Buffer,
                gravity: (Gravity::Right, Gravity::Right),
                evaporate: false,
                data: None,
            }
        });
        let prose = canvas.prose.iter().map(|span| Decoration {
            range: span.range.clone(),
            kind: DecorKind::Sized {
                face: span.face,
                height_pct: span.pct,
                prose: Some(span.style),
            },
            priority: 0,
            scope: DecorScope::Buffer,
            gravity: (Gravity::Right, Gravity::Left),
            evaporate: false,
            data: None,
        });
        if let Some(b) = ed.buffers.get_mut(self.buffer) {
            let derived = b.derived();
            // Unchanged text can lose a face, for example when a match moves.
            if !keep_faces {
                *derived.spans = Default::default();
            }
            // The sized decoration already applies the prose face. Applying it again
            // would scale the text twice (90% of 90%).
            let sized = |range: &Range<usize>, face: FaceId| {
                canvas.prose.iter().any(|span| {
                    span.face == face && span.range.start <= range.start && range.end <= span.range.end
                })
            };
            for (range, face) in &canvas.faces {
                let part = range.start.max(paint.start)..range.end.min(paint.end);
                if !part.is_empty() && !sized(range, *face) {
                    derived.spans.set(part, &face_patch(*face));
                }
            }
            derived
                .decor
                .replace(ns, None, overlays.chain(trail).chain(prose).collect());
        }
        if let Some(v) = ed.views.get_mut(self.view) {
            v.sels = ned_text::SelectionSet::new(0);
        }
        true
    }

    pub(crate) fn resize(&self, ed: &mut Editor, size: (u16, u16)) {
        float::resize(ed, self.view, size);
    }

    pub(crate) fn close(self, ed: &mut Editor) {
        float::close(ed, self.view);
        ed.kill_buffer(self.buffer);
    }
}

fn current_line(ed: &Editor, buffer: BufferId, line: usize, kind: DecorKind) -> Option<Decoration> {
    let text = ed.buffers.get(buffer)?.text();
    let line = u32::try_from(line).ok()?;
    if line >= text.line_count() {
        return None;
    }
    let range = text.line_range(line);
    Some(Decoration {
        range,
        kind,
        priority: 0,
        scope: DecorScope::Buffer,
        gravity: (Gravity::Left, Gravity::Right),
        evaporate: false,
        data: None,
    })
}

fn face_patch(face: FaceId) -> SpanPatch {
    SpanPatch {
        keys: SpanKeys::FACE,
        props: SpanProps {
            face: Some(face),
            ..SpanProps::default()
        },
    }
}

pub(crate) fn set_float(ed: &mut Editor, view: ViewId, f: impl FnOnce(&mut float::Float)) {
    let found = ed
        .frames
        .iter_mut()
        .find_map(|(_, frame)| frame.floats.iter_mut().find(|fl| fl.view == view));
    if let Some(float) = found {
        f(float);
    }
}

pub(crate) fn float_of(ed: &Editor, view: ViewId) -> Option<&float::Float> {
    ed.frames
        .iter()
        .find_map(|(_, frame)| frame.floats.iter().find(|fl| fl.view == view))
}

pub(crate) fn frame_cells(cx: &mut Cx<'_>, frame: FrameId) -> (u32, u32) {
    let metrics = ned_core::view::frame::metrics_of(cx, frame);
    cx.editor()
        .frames
        .get(frame)
        .map_or((80, 24), |f| f.cells(&metrics))
}

/// The prompt wraps between the echo area's fringes.
pub(crate) fn echo_cols(cx: &mut Cx<'_>, frame: FrameId) -> u32 {
    let metrics = ned_core::view::frame::metrics_of(cx, frame);
    cx.editor().frames.get(frame).map_or(78, |f| {
        ned_core::redisplay::frame_layout::echo_text_cols(f, &metrics)
    })
}

/// Echo and float layouts use the frame's font size even when text is scaled.
/// New prose metrics can change how many candidates fit without a resize.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Room {
    frame: (u32, u32),
    echo: u32,
    prose: bool,
}

impl Room {
    pub(crate) fn of(cx: &mut Cx<'_>, frame: FrameId) -> Room {
        Room {
            frame: frame_cells(cx, frame),
            echo: echo_cols(cx, frame),
            prose: ned_core::view::frame::metrics_of(cx, frame).prose.is_some(),
        }
    }

    pub(crate) fn changed(laid: Option<Room>, cx: &mut Cx<'_>, frame: FrameId) -> bool {
        laid.is_some_and(|laid| laid != Room::of(cx, frame))
    }
}
