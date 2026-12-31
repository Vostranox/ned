// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The completion popup keeps its widest row's width as the list changes.
//! Rows follow Zed's completion menu (`docs/legal/THIRD_PARTY.d/completion.md`).
//! Dim only unstyled text after the name. Bold matches must preserve syntax colours.

use std::borrow::Cow;

use ned_base::{FaceId, FrameId, ViewId};
use ned_core::Cx;
use ned_core::face::{FaceSpec, Weight};
use ned_core::registry::Registrar;
use ned_core::syntax::snippet::SnippetFaces;
use ned_core::view::float::{self, FloatAnchor, Z_POPUP};
use ned_match::{Highlight, Pattern};
use smallvec::smallvec;
use unicode_width::UnicodeWidthStr;

use super::{ItemInfo, ItemKind};
use crate::presenter::canvas::{Canvas, Surface, frame_cells, set_float};
use crate::presenter::popup::{MIN_WIDTH, thumb};
use crate::presenter::render::Shown;
use crate::presenter::style;
use crate::source::Candidate;

pub const KIND_FACE: &str = "completion-kind";

pub const MATCH_FACE: &str = "completion-popup-match";

pub const DIM_FACE: &str = "completion-popup-dim";

pub(super) struct Row<'a> {
    pub(super) candidate: &'a Candidate,
    pub(super) info: Option<ItemInfo>,
}

pub(super) struct Rows<'a> {
    pub(super) rows: &'a [Row<'a>],
    /// The index of `rows[0]` among all the candidates.
    pub(super) first: usize,
    pub(super) total: usize,
    /// Index among all candidates.
    pub(super) selected: Option<usize>,
    pub(super) pattern: Option<&'a Pattern>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct RowLook {
    pub(super) tags: bool,
}

#[derive(Default)]
struct RowFaces {
    kind: Option<FaceId>,
    matched: Option<FaceId>,
    dim: Option<FaceId>,
    kinds: KindFaces,
}

#[derive(Default)]
struct KindFaces {
    function: Option<FaceId>,
    ty: Option<FaceId>,
    constant: Option<FaceId>,
    keyword: Option<FaceId>,
    variant: Option<FaceId>,
}

impl KindFaces {
    fn of(cx: &mut Cx<'_>) -> KindFaces {
        let ed = cx.editor();
        KindFaces {
            function: SnippetFaces::capture(ed, "function"),
            ty: SnippetFaces::capture(ed, "type"),
            constant: SnippetFaces::capture(ed, "constant"),
            keyword: SnippetFaces::capture(ed, "keyword"),
            variant: SnippetFaces::capture(ed, "constructor"),
        }
    }

    fn get(&self, kind: ItemKind) -> Option<FaceId> {
        use ItemKind as K;
        match kind {
            K::Function | K::Method | K::Constructor | K::Macro => self.function,
            K::Class | K::Struct | K::Interface | K::Enum | K::TypeParameter => self.ty,
            K::Constant | K::Value => self.constant,
            K::Keyword => self.keyword,
            K::EnumMember => self.variant,
            _ => None,
        }
    }
}

#[derive(Debug)]
pub(super) struct Menu {
    surface: Option<Surface>,
    frame: FrameId,
    count: usize,
    width: usize,
    look: RowLook,
}

impl Menu {
    pub(super) fn open(cx: &mut Cx<'_>, frame: FrameId, origin: ViewId, count: usize, look: RowLook) -> Menu {
        let ed = cx.editor();
        let current = ed.reg.faces.id("completion-popup-current");
        let border = ed.reg.faces.id("completion-popup-border");
        let size = (u16::try_from(MIN_WIDTH).unwrap_or(15), 1);
        let place = (FloatAnchor::Cursor, Z_POPUP, size);
        let mut surface = Surface::open(ed, frame, "completion-popup", place, border, current);
        if let Some(surface) = &mut surface {
            set_float(ed, surface.view, |f| f.origin = Some(origin));
            style::apply_popup(ed, surface.view);
            surface.set_base(style::popup_fill(ed));
        }
        Menu {
            surface,
            frame,
            count: count.max(1),
            width: MIN_WIDTH,
            look,
        }
    }

    /// Offset the margin and tags so names line up with the start of the completed text.
    pub(super) fn align(&mut self, cx: &mut Cx<'_>, cols: u16, rows: &[Row<'_>]) {
        if let Some(surface) = &self.surface {
            let lead = i16::try_from(1 + tag_column(rows, self.look)).unwrap_or(1);
            let shift = i16::try_from(cols).map_or(i16::MIN, |cols| -cols.saturating_add(lead));
            set_float(cx.editor(), surface.view, |f| f.shift = shift);
        }
    }

    pub(super) fn show(&mut self, cx: &mut Cx<'_>, rows: &Rows<'_>) {
        let frame_cols = usize::try_from(frame_cells(cx, self.frame).0).unwrap_or(usize::MAX);
        let (min, max) = style::width_cells(cx, self.frame, style::POPUP_WIDTH_PX);
        let max = max.min(frame_cols.saturating_sub(4)).max(1);
        let kinds = KindFaces::of(cx);
        let ed = cx.editor();
        let faces = RowFaces {
            kind: ed.reg.faces.id(KIND_FACE),
            matched: ed.reg.faces.id(MATCH_FACE),
            dim: ed.reg.faces.id(DIM_FACE),
            kinds,
        };
        let tags = tag_column(rows.rows, self.look);
        let wanted = rows
            .rows
            .iter()
            .take(self.count)
            .map(|row| row_width(row, tags))
            .max()
            .unwrap_or(0);
        self.width = self.width.max(wanted).min(max).max(min.min(max));
        let canvas = layout(rows, self.count, self.width, &faces, tags);
        let bar = thumb(rows.first, rows.total, self.count);
        let size = (
            u16::try_from(self.width).unwrap_or(u16::MAX),
            u16::try_from(canvas.line_count().max(1)).unwrap_or(1),
        );
        if let Some(surface) = &mut self.surface {
            surface.resize(cx.editor(), size);
            float::set_scrollbar(cx.editor(), surface.view, bar);
            surface.paint(cx, canvas);
        }
    }

    pub(super) fn view(&self) -> Option<ViewId> {
        self.surface.as_ref().map(|s| s.view)
    }

    pub(super) fn close(self, cx: &mut Cx<'_>) {
        if let Some(surface) = self.surface {
            surface.close(cx.editor());
        }
    }
}

fn tag_column(rows: &[Row<'_>], look: RowLook) -> usize {
    if !look.tags {
        return 0;
    }
    rows.iter()
        .filter_map(|row| row.info.as_ref()?.kind)
        .map(|kind| kind.tag().width() + 1)
        .max()
        .unwrap_or(0)
}

/// The kind already has a tag. Use the annotation only when the provider supplies no item info.
fn detail<'a>(row: &'a Row<'_>) -> Option<&'a str> {
    match &row.info {
        Some(info) => info.detail.as_deref(),
        None => row.candidate.annotation.as_deref(),
    }
    .map(str::trim)
    .filter(|d| !d.is_empty())
}

fn signature<'a>(row: &'a Row<'_>) -> Option<&'a str> {
    row.info
        .as_ref()
        .and_then(|info| info.signature.as_deref())
        .filter(|s| !s.trim().is_empty())
}

struct Label<'a> {
    text: Cow<'a, str>,
    name: std::ops::Range<usize>,
    runs: Cow<'a, [(std::ops::Range<usize>, FaceId)]>,
    aside: Option<&'a str>,
}

fn label<'a>(row: &'a Row<'_>, kinds: &KindFaces) -> Label<'a> {
    let code = row.info.as_ref().and_then(|info| info.label.as_deref());
    if let Some(code) = code {
        return Label {
            text: Cow::Borrowed(&code.text),
            name: code.name.clone(),
            runs: Cow::Borrowed(&code.runs),
            aside: code.detail.as_deref().map(str::trim).filter(|d| !d.is_empty()),
        };
    }
    let name = &*row.candidate.text;
    let text = match signature(row) {
        Some(signature) => Cow::Owned(format!("{name}{signature}")),
        None => Cow::Borrowed(name),
    };
    let face = row
        .info
        .as_ref()
        .and_then(|info| info.kind)
        .and_then(|k| kinds.get(k));
    Label {
        text,
        name: 0..name.len(),
        runs: Cow::Owned(face.map(|face| (0..name.len(), face)).into_iter().collect()),
        aside: detail(row),
    }
}

fn row_width(row: &Row<'_>, tags: usize) -> usize {
    let label = label(row, &KindFaces::default());
    let aside = label.aside.map_or(0, |d| 2 + d.width());
    1 + tags + label.text.width() + aside + 1
}

fn push_tag(canvas: &mut Canvas, row: &Row<'_>, tags: usize, face: Option<FaceId>) {
    if tags > 0 {
        let tag = row
            .info
            .as_ref()
            .and_then(|info| info.kind)
            .map_or("", |k| k.tag());
        canvas.push(tag, face);
        canvas.push(&" ".repeat(tags - tag.width()), None);
    }
}

/// Leave two cells between the label and type, plus one for the right margin.
fn push_aside(canvas: &mut Canvas, note: &str, width: usize, face: Option<FaceId>) {
    let used = canvas.line_width();
    let room = width.saturating_sub(used + 3);
    let note = Shown::of(note, room, true);
    let note_width = note.text.width();
    if note_width > 0 {
        let gap = width.saturating_sub(used + note_width + 1).max(2);
        canvas.push(&" ".repeat(gap), None);
        canvas.push(&note.text, face);
    }
}

/// Reserve space through the name, then give the type at most half the remaining cells.
fn layout(rows: &Rows<'_>, count: usize, width: usize, faces: &RowFaces, tags: usize) -> Canvas {
    let mut canvas = Canvas::new();
    let mut spans: Vec<Highlight> = Vec::new();
    let shown = rows.rows.iter().take(count).enumerate();
    let count = rows.rows.len().min(count);
    for (i, row) in shown {
        if Some(rows.first + i) == rows.selected {
            canvas.mark_current();
        }
        canvas.push(" ", None);
        push_tag(&mut canvas, row, tags, faces.kind);
        let label = label(row, &faces.kinds);
        let room = width.saturating_sub(2 + tags);
        // An invalid name range from the provider leaves no name to highlight.
        let name = label.text.get(label.name.clone()).unwrap_or_default();
        let main = label.text.get(..label.name.end).unwrap_or_default();
        let rest = room.saturating_sub(main.width());
        let aside = label.aside.map_or(0, |d| (2 + d.width()).min(rest / 2));
        let text = Shown::of(&label.text, room.saturating_sub(aside), false);
        let tail = label.name.end..label.text.len();
        let styled = faces
            .dim
            .and_then(|dim| Some((text.range(&tail)?, dim)))
            .into_iter()
            .chain(
                label
                    .runs
                    .iter()
                    .filter_map(|(r, face)| Some((text.range(r)?, *face))),
            );
        let start = canvas.text().len();
        canvas.push_styled(&text.text, styled.collect::<Vec<_>>());
        if let (Some(pattern), Some(face)) = (rows.pattern, faces.matched) {
            spans.clear();
            pattern.highlight(name, &mut spans);
            for h in &spans {
                let range = label.name.start + h.range.start..label.name.start + h.range.end;
                if let Some(r) = text.range(&range) {
                    canvas.overlay(start + r.start..start + r.end, face);
                }
            }
        }
        if let Some(note) = label.aside {
            push_aside(&mut canvas, note, width, faces.dim);
        }
        let pad = width.saturating_sub(canvas.line_width());
        canvas.push(&" ".repeat(pad), None);
        if i + 1 < count {
            canvas.newline();
        }
    }
    canvas
}

pub(super) fn install_faces(reg: &mut Registrar<'_>) {
    let parent = ned_core::face::ensure_face(reg.editor(), "syntax-function-name");
    let kind = FaceSpec {
        inherit: smallvec![parent],
        ..FaceSpec::default()
    };
    reg.face(KIND_FACE, kind);
    let matched = FaceSpec {
        weight: Some(Weight(700)),
        ..FaceSpec::default()
    };
    reg.face(MATCH_FACE, matched);
    let shadow = ned_core::face::ensure_face(reg.editor(), "shadow");
    let dim = FaceSpec {
        inherit: smallvec![shadow],
        ..FaceSpec::default()
    };
    reg.face(DIM_FACE, dim);
}
