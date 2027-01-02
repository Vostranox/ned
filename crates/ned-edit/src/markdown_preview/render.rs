// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Render a Markdown tree as text and decorations on the CPU pool. Prose wraps using
//! font advances. Inline code uses fixed advances. Blocks, tables and prefixes stay on the grid.

use std::borrow::Cow;
use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

use ned_base::{CancelToken, FaceId};
use ned_core::decor::CodeRow;
use ned_lang::Parsed;
use ned_layout::SizeTable;
use ned_text::{DecorKind, EolStyle, Placement, ProseStyle, StyledText, Text, VRow, cluster_cells};
use tree_sitter::Node;

use super::inline::{Drawer, Inline, Refs};
use super::map::{Block, BlockMap};
use super::table;

#[derive(Clone, Debug, Default)]
pub struct Look {
    /// Headings, level 1 first.
    pub headings: [Option<FaceId>; 6],
    pub heading_pct: [u16; 6],
    /// Heading advance as a percentage of a cell. Zero falls back to `heading_pct` before layout.
    pub heading_cells: [u16; 6],
    pub tab_width: u32,
    pub bold: Option<FaceId>,
    pub italic: Option<FaceId>,
    pub strike: Option<FaceId>,
    pub code: Option<FaceId>,
    /// The band under a code block.
    pub block: Option<FaceId>,
    /// A code block's language.
    pub label: Option<FaceId>,
    /// The transcript copy button and its height as a percentage of normal text.
    pub copy: Option<(FaceId, u16)>,
    pub link: Option<FaceId>,
    pub image: Option<FaceId>,
    pub quote: Option<FaceId>,
    pub bar: Option<FaceId>,
    pub bullet: Option<FaceId>,
    pub task: Option<FaceId>,
    pub done: Option<FaceId>,
    /// Rules and the hairline under headings.
    pub rule: Option<FaceId>,
    pub table: Option<FaceId>,
    pub header: Option<FaceId>,
    pub html: Option<FaceId>,
    pub text: Option<FaceId>,
    pub text_prose: Option<ProseStyle>,
    pub heading_prose: [Option<ProseStyle>; 6],
    /// With `None`, all text stays on the grid.
    pub prose: Option<Prose>,
}

#[derive(Clone, Debug)]
pub struct Prose {
    pub sizes: Arc<SizeTable>,
    /// A column's width in pixels.
    pub cell: f32,
}

impl Prose {
    /// Width of the first cluster in subcells.
    fn width(&self, text: &str, cells: usize, style: ProseStyle, pct: u16) -> usize {
        let Some((prose, c)) = self.sizes.prose.as_deref().zip(text.chars().next()) else {
            return cells * SUBCELLS;
        };
        let cells = u8::try_from(cells).unwrap_or(u8::MAX);
        let px = prose.advance(style, c, cells, self.sizes.prose_pct(pct));
        (f64::from(px) / f64::from(self.cell.max(1.0)) * SUBCELLS as f64).round() as usize
    }

    /// The body's average advance in pixels.
    pub fn average(&self) -> f32 {
        self.sizes
            .prose
            .as_deref()
            .map_or(self.cell, |prose| prose.average(self.sizes.prose_pct(100)))
    }

    /// `markdown.preview_width` counts average body characters.
    pub fn measure_cells(&self, measure: u32) -> u32 {
        (f64::from(measure) * f64::from(self.average()) / f64::from(self.cell.max(1.0))).ceil() as u32
    }
}

/// Limit accumulated rounding error to less than a pixel per line.
const SUBCELLS: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Mark {
    /// Line decorations use an empty byte range at the start of the line.
    pub range: Range<usize>,
    pub kind: DecorKind,
    pub priority: i32,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Anchor {
    pub slug: Box<str>,
    pub line: u32,
}

#[derive(Clone, Debug, Default)]
pub struct Rendered {
    pub text: String,
    pub marks: Vec<Mark>,
    pub map: BlockMap,
    pub anchors: Vec<Anchor>,
    /// Index of a transcript line face or its copy icon and the code it covers.
    pub(super) code_rows: Vec<(usize, CodeRow)>,
    /// Preview line and file name relative to the source directory.
    pub pictures: Vec<(u32, String)>,
}

impl Rendered {
    pub fn notice(message: &str) -> Rendered {
        Rendered {
            text: format!("{message}\n"),
            ..Rendered::default()
        }
    }
}

/// Both input and output ranges are source byte offsets.
pub type CodePainter<'a> = &'a dyn Fn(Range<usize>) -> Vec<(Range<usize>, FaceId)>;

pub struct Source<'a> {
    pub text: &'a str,
    pub parsed: &'a Parsed,
    pub code: CodePainter<'a>,
    pub cancel: &'a CancelToken,
}

const BULLETS: [&str; 3] = ["•", "◦", "▪"];

pub const MARGIN: usize = 2;

pub const LIST_INDENT: usize = 4;

const BAR: &str = "▎";

const RULE: &str = "─";

const CODE_INDENT: &str = "  ";

// The bundled Nerd Font's cod-copy glyph, with a clickable cell on either side.
const COPY_BUTTON: &str = " \u{ebcc} ";

/// Preferred breaks within long paths and names.
const CUTS: &[u8] = b"/.-_";

const MIN_FILL: usize = 20;

const BAND_PRIORITY: i32 = 0;

/// Keep prefix, quote and heading faces below inline emphasis and links.
const BASE_PRIORITY: i32 = 10;

/// Above the band and the quote's face.
const CODE_PRIORITY: i32 = 15;

/// Render deeper nesting verbatim to protect the stack. Each `>` can add a level.
pub const MAX_NESTING: usize = 32;

pub fn page_width(window: u32, measure: u32) -> u32 {
    let margins = u32::try_from(2 * MARGIN).unwrap_or(u32::MAX);
    window.min(measure.saturating_add(margins))
}

/// Both widths include margins. Tables and code can use the full window width.
pub fn render(source: &Source<'_>, look: &Look, width: u32, window: u32) -> Rendered {
    render_with_tail(source, look, width, window, false).0
}

pub(super) fn render_with_tail(
    source: &Source<'_>,
    look: &Look,
    width: u32,
    window: u32,
    copy_code: bool,
) -> (Rendered, (u32, usize)) {
    let root = source.parsed.tree.root();
    let mut refs = Refs::default();
    definitions(source.text, root, &mut refs);
    let mut r = Renderer {
        source,
        look,
        refs,
        width: usize::try_from(width).unwrap_or(usize::MAX),
        window: usize::try_from(window).unwrap_or(usize::MAX),
        copy_code,
        out: Rendered::default(),
        lines: line_starts(source.text),
        blocks: Vec::new(),
        tail: (0, 0),
        slugs: HashMap::new(),
        line: 0,
        line_start: 0,
        stack: Vec::new(),
        need_gap: false,
        list_depth: 0,
    };
    // The blank row on top of the page.
    r.end_line();
    r.blocks(root);
    let blocks = std::mem::take(&mut r.blocks);
    r.out.map = BlockMap::new(blocks);
    (r.out, r.tail)
}

pub(super) fn line_starts(text: &str) -> Vec<usize> {
    std::iter::once(0)
        .chain(memchr::memchr_iter(b'\n', text.as_bytes()).map(|at| at + 1))
        .collect()
}

/// Use an explicit stack because this pass visits even blocks deeper than `MAX_NESTING`.
/// Visit in document order so the first definition of each label wins.
fn definitions(src: &str, root: Node<'_>, refs: &mut Refs) {
    let mut pending = vec![root];
    while let Some(node) = pending.pop() {
        match node.kind() {
            "link_reference_definition" => {
                if let (Some(label), Some(dest)) =
                    (first(node, "link_label"), first(node, "link_destination"))
                {
                    refs.define(&src[label.byte_range()], &src[dest.byte_range()]);
                }
            }
            "document" | "section" | "block_quote" | "list" | "list_item" => {
                let mut cursor = node.walk();
                let children: Vec<Node<'_>> = node.children(&mut cursor).collect();
                pending.extend(children.into_iter().rev());
            }
            _ => {}
        }
    }
}

pub(super) fn first<'t>(node: Node<'t>, kind: &str) -> Option<Node<'t>> {
    let mut cursor = node.walk();
    node.children(&mut cursor).find(|c| c.kind() == kind)
}

pub(super) struct Clusters<'a> {
    text: &'a str,
    rope: Option<Text>,
    at: usize,
}

impl Iterator for Clusters<'_> {
    type Item = (usize, usize);

    fn next(&mut self) -> Option<(usize, usize)> {
        if self.at >= self.text.len() {
            return None;
        }
        let end = self
            .rope
            .as_ref()
            .map_or(self.at + 1, |rope| rope.grapheme_next(self.at));
        let cluster = (self.at, usize::from(cluster_cells(&self.text[self.at..end])));
        self.at = end;
        Some(cluster)
    }
}

pub(super) fn clusters(text: &str) -> Clusters<'_> {
    Clusters {
        text,
        rope: (!text.is_ascii()).then(|| Text::from(text)),
        at: 0,
    }
}

/// Use the same widths as layout. A ZWJ emoji sequence takes two cells.
pub(super) fn text_cells(text: &str) -> usize {
    clusters(text).map(|(_, cells)| cells).sum()
}

fn push_bar(out: &mut Rendered, face: Option<FaceId>) {
    let start = out.text.len();
    out.text.push_str(BAR);
    if let Some(face) = face {
        out.marks.push(Mark {
            range: start..start + BAR.len(),
            kind: DecorKind::Highlight { face },
            priority: BASE_PRIORITY,
        });
    }
    out.text.push(' ');
}

enum Container {
    Quote,
    Item {
        marker: String,
        faces: Vec<(Range<usize>, FaceId)>,
        cells: usize,
        shown: bool,
        /// Its list is tight: no blank line between its blocks.
        tight: bool,
    },
}

struct Renderer<'s, 'a> {
    source: &'s Source<'a>,
    look: &'s Look,
    refs: Refs,
    width: usize,
    window: usize,
    copy_code: bool,
    out: Rendered,
    lines: Vec<usize>,
    blocks: Vec<Block>,
    tail: (u32, usize),
    slugs: HashMap<String, usize>,
    line: u32,
    line_start: usize,
    stack: Vec<Container>,
    need_gap: bool,
    list_depth: usize,
}

impl Renderer<'_, '_> {
    fn mark(&mut self, range: Range<usize>, kind: DecorKind, priority: i32) {
        self.out.marks.push(Mark {
            range,
            kind,
            priority,
        });
    }

    fn face(&mut self, range: Range<usize>, face: Option<FaceId>, priority: i32) {
        if let Some(face) = face.filter(|_| !range.is_empty()) {
            self.mark(range, DecorKind::Highlight { face }, priority);
        }
    }

    fn source_line(&self, at: usize) -> u32 {
        let line = self.lines.partition_point(|&start| start <= at).saturating_sub(1);
        u32::try_from(line).unwrap_or(u32::MAX)
    }

    /// A quoted paragraph's node can include the next line's `>`.
    fn source_lines(&self, node: Node<'_>) -> Range<u32> {
        let mut cursor = node.walk();
        let content_end = node
            .children(&mut cursor)
            .filter(|c| c.kind() != "block_continuation")
            .last()
            .map_or(node.end_byte(), |c| c.end_byte());
        let range = node.start_byte()..content_end.max(node.start_byte());
        let written = self.source.text[range.clone()].trim_end();
        let start = self.source_line(range.start);
        let end = if written.is_empty() {
            start + 1
        } else {
            self.source_line(range.start + written.len() - 1) + 1
        };
        start..end.max(start + 1)
    }

    fn prefix_cells(&self) -> usize {
        let containers: usize = self
            .stack
            .iter()
            .map(|c| match c {
                Container::Quote => 2,
                Container::Item { cells, .. } => *cells,
            })
            .sum();
        MARGIN + containers
    }

    fn room(&self) -> usize {
        self.width
            .saturating_sub(self.prefix_cells() + MARGIN)
            .max(MIN_FILL)
    }

    /// Tables and code lose more to wrapping than prose, so they can exceed the page measure.
    fn window_room(&self) -> usize {
        self.window.saturating_sub(self.prefix_cells() + MARGIN)
    }

    fn quoted(&self) -> bool {
        self.stack.iter().any(|c| matches!(c, Container::Quote))
    }

    fn begin_line(&mut self) {
        self.line_start = self.out.text.len();
        self.out.text.extend(std::iter::repeat_n(' ', MARGIN));
        for container in &mut self.stack {
            match container {
                Container::Quote => push_bar(&mut self.out, self.look.bar),
                Container::Item {
                    marker,
                    faces,
                    cells,
                    shown,
                    ..
                } => {
                    if *shown {
                        self.out.text.extend(std::iter::repeat_n(' ', *cells));
                        continue;
                    }
                    *shown = true;
                    let start = self.out.text.len();
                    self.out.text.push_str(marker);
                    self.out.marks.extend(faces.iter().map(|(part, face)| Mark {
                        range: start + part.start..start + part.end,
                        kind: DecorKind::Highlight { face: *face },
                        priority: BASE_PRIORITY,
                    }));
                }
            }
        }
    }

    fn end_line(&mut self) {
        self.out.text.push('\n');
        self.line += 1;
        self.line_start = self.out.text.len();
    }

    fn blank_line(&mut self) {
        self.line_start = self.out.text.len();
        self.out.text.extend(std::iter::repeat_n(' ', MARGIN));
        for container in &self.stack {
            match container {
                Container::Quote => push_bar(&mut self.out, self.look.bar),
                Container::Item { cells, .. } => self.out.text.extend(std::iter::repeat_n(' ', *cells)),
            }
        }
        let kept = self.out.text[self.line_start..].trim_end().len();
        self.out.text.truncate(self.line_start + kept);
        self.end_line();
    }

    fn flush_gap(&mut self) -> bool {
        let tight = matches!(self.stack.last(), Some(Container::Item { tight: true, .. }));
        let gap = std::mem::take(&mut self.need_gap) && !tight;
        if gap {
            self.blank_line();
        }
        gap
    }

    fn open_block(&mut self) -> u32 {
        self.flush_gap();
        self.line
    }

    fn close_block(&mut self, node: Node<'_>, start: u32) {
        let source = self.source_lines(node);
        self.blocks.push(Block {
            source,
            preview: start..self.line,
        });
        self.need_gap = true;
    }

    fn blocks(&mut self, parent: Node<'_>) {
        let mut cursor = parent.walk();
        for child in parent.children(&mut cursor) {
            if self.source.cancel.is_cancelled() {
                return;
            }
            // A list or quote must keep its container, even when its last leaf starts later.
            // The gap before the block becomes the top margin of the next rendering.
            let start = self.out.text.len();
            self.block(child);
            if self.stack.is_empty() && child.kind() != "section" && self.out.text.len() > start && start > 1
            {
                self.tail = (self.source_line(child.start_byte()), start);
            }
        }
    }

    fn block(&mut self, node: Node<'_>) {
        match node.kind() {
            "section" => self.blocks(node),
            "atx_heading" => {
                let level = first_level(node);
                let content = first(node, "inline")
                    .map(|inline| (inline, atx_content_end(self.source.text, inline.byte_range())));
                self.heading(node, level, content);
            }
            "setext_heading" => {
                let level = if first(node, "setext_h2_underline").is_some() {
                    2
                } else {
                    1
                };
                let content = first(node, "paragraph")
                    .and_then(|p| first(p, "inline"))
                    .map(|inline| (inline, inline.end_byte()));
                self.heading(node, level, content);
            }
            "paragraph" => self.paragraph(node),
            "fenced_code_block" => self.fence(node),
            "indented_code_block" => self.code(node, Some(node), None, 4),
            "block_quote" => self.quote(node),
            "list" => self.list(node),
            "pipe_table" => self.table(node),
            "thematic_break" => self.rule(node),
            "html_block" => self.html(node),
            "link_reference_definition"
            | "minus_metadata"
            | "plus_metadata"
            | "block_continuation"
            | "block_quote_marker"
            | "list_marker_plus"
            | "list_marker_minus"
            | "list_marker_star"
            | "list_marker_dot"
            | "list_marker_parenthesis"
            | "task_list_marker_checked"
            | "task_list_marker_unchecked" => {}
            _ if !node.is_named() => {}
            _ => self.verbatim(node, None),
        }
    }

    fn inline(&self, node: Node<'_>) -> Inline {
        self.inline_until(node, node.end_byte())
    }

    fn inline_until(&self, node: Node<'_>, end: usize) -> Inline {
        Drawer {
            src: self.source.text,
            look: self.look,
            refs: &self.refs,
        }
        .draw(self.source.parsed, node, end)
        .trimmed()
    }

    fn put(&mut self, inline: &Inline, part: Range<usize>) -> Range<usize> {
        let base = self.out.text.len();
        self.out.text.push_str(&inline.text[part.clone()]);
        let line = self.line;
        self.out.pictures.extend(
            inline
                .pictures
                .iter()
                .filter(|(at, _)| part.contains(at))
                .map(|(_, url)| (line, url.clone())),
        );
        for mark in &inline.marks {
            let (start, end) = (mark.range.start.max(part.start), mark.range.end.min(part.end));
            if start < end {
                self.out.marks.push(Mark {
                    range: base + start - part.start..base + end - part.start,
                    kind: mark.kind.clone(),
                    priority: mark.priority,
                });
            }
        }
        base..self.out.text.len()
    }

    fn fill(&mut self, mut inline: Inline) {
        let segments = self
            .look
            .text_prose
            .map(|style| self.prose_segments(&inline, style))
            .unwrap_or_default();
        let parts = match &self.look.prose {
            Some(prose) if !segments.is_empty() => {
                // An explicit fixed-width span continues the prose at its exact advance.
                for mark in &mut inline.marks {
                    if let DecorKind::Highlight { face } = mark.kind
                        && Some(face) == self.look.code
                    {
                        mark.kind = DecorKind::Sized {
                            face,
                            height_pct: 100,
                            prose: None,
                        };
                    }
                }
                breaks_by(&inline.text, self.room() * SUBCELLS, |at, cells| {
                    segment_at(&segments, at).map_or(cells * SUBCELLS, |style| {
                        prose.width(&inline.text[at..], cells, style, 100)
                    })
                })
            }
            _ => breaks(&inline.text, self.room()),
        };
        for part in parts {
            self.begin_line();
            let written = self.put(&inline, part.clone());
            self.prose_marks(&segments, (part, written.start), self.look.text, 100);
            if self.quoted() {
                self.face(written, self.look.quote, BASE_PRIORITY - 1);
            }
            self.end_line();
        }
    }

    fn prose_segments(&self, inline: &Inline, style: ProseStyle) -> Vec<(Range<usize>, ProseStyle)> {
        if self.look.prose.is_none() {
            return Vec::new();
        }
        const BOLD: u8 = 1;
        const ITALIC: u8 = 2;
        const CODE: u8 = 4;
        let look = self.look;
        let mut kinds = vec![0u8; inline.text.len()];
        for mark in &inline.marks {
            let DecorKind::Highlight { face } = mark.kind else {
                continue;
            };
            let kind = match Some(face) {
                f if f == look.code => CODE,
                f if f == look.bold || f == look.header => BOLD,
                f if f == look.italic => ITALIC,
                _ => continue,
            };
            for k in kinds.get_mut(mark.range.clone()).unwrap_or_default() {
                *k |= kind;
            }
        }
        let base = (
            matches!(style, ProseStyle::Bold | ProseStyle::BoldItalic),
            matches!(style, ProseStyle::Italic | ProseStyle::BoldItalic),
        );
        let mut segments: Vec<(Range<usize>, ProseStyle)> = Vec::new();
        let mut at = 0;
        while at < kinds.len() {
            let kind = kinds[at];
            let end = kinds[at..]
                .iter()
                .position(|&k| k != kind)
                .map_or(kinds.len(), |n| at + n);
            if kind & CODE == 0 {
                let bold = base.0 || kind & BOLD != 0;
                let italic = base.1 || kind & ITALIC != 0;
                segments.push((at..end, ProseStyle::of(if bold { 700 } else { 400 }, italic)));
            }
            at = end;
        }
        segments
    }

    fn prose_marks(
        &mut self,
        segments: &[(Range<usize>, ProseStyle)],
        (part, base): (Range<usize>, usize),
        face: Option<FaceId>,
        pct: u16,
    ) {
        let Some(face) = face.filter(|_| self.look.prose.is_some()) else {
            return;
        };
        for (range, style) in segments {
            let (start, end) = (range.start.max(part.start), range.end.min(part.end));
            if start < end {
                let kind = DecorKind::Sized {
                    face,
                    height_pct: pct,
                    prose: Some(*style),
                };
                self.mark(
                    base + start - part.start..base + end - part.start,
                    kind,
                    BASE_PRIORITY,
                );
            }
        }
    }

    fn paragraph(&mut self, node: Node<'_>) {
        let start = self.open_block();
        let inline = first(node, "inline").map(|i| self.inline(i)).unwrap_or_default();
        self.fill(inline);
        self.close_block(node, start);
    }

    fn heading(&mut self, node: Node<'_>, level: usize, content: Option<(Node<'_>, usize)>) {
        let start = self.open_block();
        let mut inline = content
            .map(|(c, end)| self.inline_until(c, end))
            .unwrap_or_default();
        // Replacing newlines with spaces preserves mark offsets.
        inline.text = inline.text.replace('\n', " ");
        let index = level.clamp(1, self.look.headings.len()) - 1;
        let pct = match self.look.heading_pct[index] {
            0 => 100,
            pct => pct,
        };
        let face = self.look.headings[index];
        let segments = self.look.heading_prose[index]
            .filter(|_| face.is_some())
            .map(|style| self.prose_segments(&inline, style))
            .unwrap_or_default();
        // Code spans in prose headings keep the heading's face and size at fixed advances.
        let kind = face.map(|face| match pct {
            100 if segments.is_empty() => DecorKind::Highlight { face },
            height_pct => DecorKind::Sized {
                face,
                height_pct,
                prose: None,
            },
        });
        let cells = match self.look.heading_cells[index] {
            0 => pct,
            cells => cells,
        };
        let slug = self.slug(&inline.text);
        self.out.anchors.push(Anchor {
            slug: slug.into_boxed_str(),
            line: self.line,
        });
        let grid = usize::from(cells);
        let parts = match &self.look.prose {
            Some(prose) if !segments.is_empty() => {
                breaks_by(&inline.text, self.room() * SUBCELLS, |at, n| {
                    segment_at(&segments, at).map_or(n * SUBCELLS * grid / 100, |style| {
                        prose.width(&inline.text[at..], n, style, pct)
                    })
                })
            }
            _ => breaks(&inline.text, (self.room() * 100 / grid).max(1)),
        };
        for (i, part) in parts.into_iter().enumerate() {
            if i > 0 {
                self.end_line();
            }
            self.begin_line();
            let written = self.put(&inline, part.clone());
            if let Some(kind) = kind.clone().filter(|_| !written.is_empty()) {
                for gap in grid_gaps(&segments, part.clone()) {
                    let at = written.start + gap.start - part.start..written.start + gap.end - part.start;
                    self.mark(at, kind.clone(), BASE_PRIORITY);
                }
            }
            self.prose_marks(&segments, (part, written.start), face, pct);
        }
        if index < 2 {
            self.rule_below(self.line_start);
        }
        self.end_line();
        self.close_block(node, start);
    }

    /// Follow GitHub's numbering for duplicate heading anchors.
    fn slug(&mut self, text: &str) -> String {
        let base: String = text
            .trim()
            .chars()
            .filter_map(|c| match c {
                ' ' => Some('-'),
                '-' | '_' => Some(c),
                c if c.is_alphanumeric() => Some(c),
                _ => None,
            })
            .flat_map(char::to_lowercase)
            .collect();
        let mut n = self.slugs.get(&base).copied().unwrap_or(0);
        loop {
            let slug = if n == 0 {
                base.clone()
            } else {
                format!("{base}-{n}")
            };
            n += 1;
            if !self.slugs.contains_key(&slug) {
                self.slugs.insert(base, n);
                self.slugs.entry(slug.clone()).or_insert(1);
                return slug;
            }
        }
    }

    fn rule_below(&mut self, at: usize) {
        let indent = self.prefix_cells();
        let cells = self.width.saturating_sub(indent + MARGIN).max(1);
        let row = VRow {
            indent: u16::try_from(indent).unwrap_or(u16::MAX),
            text: StyledText::plain(&RULE.repeat(cells), self.look.rule),
            face: None,
            extend: false,
        };
        self.mark(
            at..at,
            DecorKind::VirtualLines {
                placement: Placement::Below,
                rows: Arc::from([row]),
                wrap: false,
                embed: None,
            },
            BASE_PRIORITY,
        );
    }

    fn rule(&mut self, node: Node<'_>) {
        let start = self.line;
        if !self.flush_gap() {
            self.blank_line();
        }
        self.rule_below(self.last_line_start());
        self.close_block(node, start);
    }

    fn quote(&mut self, node: Node<'_>) {
        if self.stack.len() >= MAX_NESTING {
            self.verbatim(node, None);
            return;
        }
        self.flush_gap();
        self.stack.push(Container::Quote);
        self.blocks(node);
        self.stack.pop();
        self.need_gap = true;
    }

    fn list(&mut self, node: Node<'_>) {
        if self.stack.len() >= MAX_NESTING {
            self.verbatim(node, None);
            return;
        }
        self.flush_gap();
        let mut cursor = node.walk();
        let items: Vec<Node<'_>> = node
            .children(&mut cursor)
            .filter(|c| c.kind() == "list_item")
            .collect();
        let src = self.source.text;
        let loose = items
            .iter()
            .take(items.len().saturating_sub(1))
            .any(|item| ends_blank(&src[item.byte_range()]))
            || items.iter().any(|item| self.spaced(*item));
        let start_number = items
            .first()
            .and_then(|item| ordered_marker(src, *item))
            .map(|(n, _)| n);
        // Size the indent for the last number so items 9 and 10 line up.
        let lead_cells = start_number.map_or(1, |n| {
            (n + items.len().saturating_sub(1) as u64).to_string().len() + 1
        });
        let indent = LIST_INDENT.max(lead_cells + 1);
        let depth = self.list_depth;
        self.list_depth += 1;
        for (i, item) in items.iter().enumerate() {
            // A loose list's items are a blank line apart, whether or not the list it is in is tight.
            if i > 0 && loose {
                self.blank_line();
            }
            let number = start_number.map(|n| n + i as u64);
            let (marker, faces) = self.marker(*item, depth, number, indent);
            let cells = text_cells(&marker);
            self.stack.push(Container::Item {
                marker,
                faces,
                cells,
                shown: false,
                tight: !loose,
            });
            self.need_gap = false;
            let blocks_before = self.blocks.len();
            self.blocks(*item);
            if self.blocks.len() == blocks_before {
                // An empty item still shows its marker.
                let start = self.line;
                self.begin_line();
                self.end_line();
                self.close_block(*item, start);
            }
            self.stack.pop();
        }
        self.list_depth = depth;
        self.need_gap = true;
    }

    fn spaced(&self, item: Node<'_>) -> bool {
        let mut cursor = item.walk();
        let mut last_end: Option<u32> = None;
        for block in item.children(&mut cursor).filter(|c| is_block(c.kind())) {
            if last_end.is_some_and(|end| self.source_line(block.start_byte()) > end) {
                return true;
            }
            last_end = Some(self.source_lines(block).end);
        }
        false
    }

    fn marker(
        &self,
        item: Node<'_>,
        depth: usize,
        number: Option<u64>,
        indent: usize,
    ) -> (String, Vec<(Range<usize>, FaceId)>) {
        let task = if first(item, "task_list_marker_checked").is_some() {
            Some(("☑", self.look.done))
        } else if first(item, "task_list_marker_unchecked").is_some() {
            Some(("☐", self.look.task))
        } else {
            None
        };
        let lead = match (number, ordered_marker(self.source.text, item)) {
            (Some(number), Some((_, delimiter))) => Some(format!("{number}{delimiter}")),
            _ if task.is_some() => None,
            _ => Some(BULLETS[depth.min(BULLETS.len() - 1)].to_owned()),
        };
        let lead = lead.as_deref().map(|lead| (lead, self.look.bullet));
        let first_cells = lead.or(task).map_or(0, |(part, _)| text_cells(part));
        let mut marker = " ".repeat(indent.saturating_sub(first_cells + 1));
        let mut faces = Vec::new();
        for (part, face) in lead.into_iter().chain(task) {
            let start = marker.len();
            marker.push_str(part);
            if let Some(face) = face {
                faces.push((start..marker.len(), face));
            }
            marker.push(' ');
        }
        (marker, faces)
    }

    fn fence(&mut self, node: Node<'_>) {
        let language = first(node, "info_string")
            .map(|info| first(info, "language").unwrap_or(info))
            .map(|l| self.source.text[l.byte_range()].trim().to_owned());
        let content = first(node, "code_fence_content");
        // CommonMark §4.5 strips up to the opening fence's indent. The container's
        // indent is a separate block continuation.
        let indent = first(node, "fenced_code_block_delimiter").map_or(0, |delimiter| {
            let written = &self.source.text[delimiter.byte_range()];
            written.len() - written.trim_start_matches(' ').len()
        });
        self.code(node, content, language.as_deref(), indent);
    }

    fn code(&mut self, node: Node<'_>, content: Option<Node<'_>>, language: Option<&str>, strip: usize) {
        let start = self.open_block();
        let language = language.filter(|l| !l.is_empty());
        let lines = content.map_or_else(Vec::new, |content| {
            code_lines(self.source.text, content, strip, self.copy_code)
        });
        let block = (self.copy_code && !lines.is_empty()).then(|| {
            let parts: Vec<_> = lines.iter().map(|r| &self.source.text[r.clone()]).collect();
            Arc::<str>::from(parts.join("\n"))
        });
        self.code_header(language, block.as_ref());
        let mut placed: Vec<(Range<usize>, usize)> = Vec::new();
        if let Some(content) = content {
            let mut base = 0;
            for line in lines {
                let mark = self.out.marks.len();
                let first = placed.len();
                self.code_line(line.clone(), &mut placed);
                if let Some(block) = &block {
                    self.code_rows(mark, &placed[first..], block, base, line.clone());
                }
                base += line.len() + 1;
            }
            if language.is_some() {
                self.paint_code(content.byte_range(), &placed);
            }
        }
        self.band_line();
        self.close_block(node, start);
    }

    fn code_header(&mut self, language: Option<&str>, block: Option<&Arc<str>>) {
        if let Some(block) = block
            && let Some((face, height_pct)) = self.look.copy
        {
            // Unlike a decorative end-of-line label, a button needs its own hit range.
            self.begin_band();
            let cells = (text_cells(COPY_BUTTON) * usize::from(height_pct)).div_ceil(100);
            let room = self.window_room().saturating_sub(cells);
            let mut gap = room;
            if let Some(language) = language
                && text_cells(language) + CODE_INDENT.len() < room
            {
                self.out.text.push_str(CODE_INDENT);
                let at = self.out.text.len();
                self.out.text.push_str(language);
                self.face(at..self.out.text.len(), self.look.label, BASE_PRIORITY);
                gap -= CODE_INDENT.len() + text_cells(language);
            }
            self.out.text.extend(std::iter::repeat_n(' ', gap));
            let at = self.out.text.len();
            self.out.text.push_str(COPY_BUTTON);
            // The header maps to byte zero so a selection crossing it omits the controls.
            let index = self.out.marks.len();
            self.mark(
                at..self.out.text.len(),
                DecorKind::Sized {
                    face,
                    height_pct,
                    prose: None,
                },
                BAND_PRIORITY,
            );
            self.out.code_rows.push((
                index,
                CodeRow {
                    block: Arc::clone(block),
                    parts: vec![(0..0, 0)],
                },
            ));
            self.end_line();
        } else {
            self.band_line();
            if let Some(language) = language {
                let at = self.last_line_start();
                let text = StyledText::plain(language, self.look.label);
                let style = EolStyle::RightAligned {
                    reserved: 1,
                    min_room: u16::try_from(text_cells(language) + 2).unwrap_or(u16::MAX),
                };
                self.mark(at..at, DecorKind::Eol { text, style }, BASE_PRIORITY);
            }
        }
    }

    /// Use the same runs as syntax highlighting. A tab expanded into spaces and a break
    /// inserted for wrapping have no run of their own. Keep the original line ends too.
    fn code_rows(
        &mut self,
        mark: usize,
        mut placed: &[(Range<usize>, usize)],
        block: &Arc<str>,
        base: usize,
        line: Range<usize>,
    ) {
        let mut rows = self
            .out
            .marks
            .iter()
            .enumerate()
            .skip(mark)
            .filter(|(_, m)| matches!(m.kind, DecorKind::LineFace { .. }))
            .peekable();
        let mut first = true;
        while let Some((index, row)) = rows.next() {
            let start = row.range.start;
            let next = rows.peek().map_or(self.out.text.len(), |(_, m)| m.range.start);
            let count = placed.partition_point(|(_, pos)| *pos < next);
            let mut parts = Vec::with_capacity(count + 2);
            if first {
                parts.push((base..base, 0));
                first = false;
            }
            for (run, pos) in &placed[..count] {
                let at = base + (run.start - line.start);
                parts.push((at..at + run.len(), pos - start));
            }
            placed = &placed[count..];
            if rows.peek().is_none() {
                let end = base + line.len();
                parts.push((end..end, next - start - 1));
            }
            self.out.code_rows.push((
                index,
                CodeRow {
                    block: Arc::clone(block),
                    parts,
                },
            ));
        }
    }

    /// `placed` maps source byte ranges to preview offsets for syntax colours.
    /// Only wrapped lines expand tabs into uncoloured spaces.
    fn code_line(&mut self, line: Range<usize>, placed: &mut Vec<(Range<usize>, usize)>) {
        let room = self.window_room().saturating_sub(CODE_INDENT.len()).max(MIN_FILL);
        let tab = usize::try_from(self.look.tab_width).unwrap_or(1).max(1);
        let written = self.source.text[line.clone()].trim_end_matches([' ', '\t']);
        let (drawn, runs) = untabified(written, self.prefix_cells() + CODE_INDENT.len(), tab);
        if text_cells(&drawn) <= room {
            self.begin_band();
            self.out.text.push_str(CODE_INDENT);
            placed.push((line.start..line.start + written.len(), self.out.text.len()));
            self.out.text.push_str(written);
            self.end_line();
            return;
        }
        let code = drawn.trim_start_matches(' ');
        let lead = drawn.len() - code.len();
        let hang = lead.min(room / 2);
        // Use the hanging indent if the original would leave no room for code.
        let first = if lead < room { lead } else { hang };
        let parts = hanging(code, room - first, room - hang);
        // Both lists are in display order. Only a run crossing a wrap can
        // contribute to more than one row.
        let mut runs = runs.as_slice();
        for (k, part) in parts.into_iter().enumerate() {
            self.begin_band();
            self.out.text.push_str(CODE_INDENT);
            let (indent, start) = match k {
                0 if first == lead => (0, 0),
                0 => (first, lead),
                _ => (hang, lead + part.start),
            };
            self.out.text.extend(std::iter::repeat_n(' ', indent));
            let at = self.out.text.len();
            let part = start..lead + part.end;
            self.out.text.push_str(&drawn[part.clone()]);
            while let Some((run, from)) = runs.first()
                && *from < part.end
            {
                let end = from + run.len();
                let shared = part.start.max(*from)..part.end.min(end);
                if !shared.is_empty() {
                    let base = line.start + run.start;
                    placed.push((
                        base + shared.start - from..base + shared.end - from,
                        at + shared.start - part.start,
                    ));
                }
                if end > part.end {
                    break;
                }
                runs = &runs[1..];
            }
            self.end_line();
        }
    }

    fn last_line_start(&self) -> usize {
        let end = self.out.text.len().saturating_sub(1);
        self.out.text[..end].rfind('\n').map_or(0, |at| at + 1)
    }

    fn begin_band(&mut self) {
        self.begin_line();
        if let Some(face) = self.look.block {
            let at = self.line_start;
            self.mark(at..at, DecorKind::LineFace { face }, BAND_PRIORITY);
        }
    }

    fn band_line(&mut self) {
        self.begin_band();
        let kept = self.out.text[self.line_start..].trim_end().len();
        self.out.text.truncate(self.line_start + kept);
        self.end_line();
    }

    fn paint_code(&mut self, range: Range<usize>, placed: &[(Range<usize>, usize)]) {
        let spans = (self.source.code)(range);
        let mut lines = placed.iter().peekable();
        for (span, face) in spans {
            while lines.next_if(|(line, _)| line.end <= span.start).is_some() {}
            for (line, at) in lines.clone() {
                if line.start >= span.end {
                    break;
                }
                let (start, end) = (span.start.max(line.start), span.end.min(line.end));
                if start < end {
                    let range = at + start - line.start..at + end - line.start;
                    self.mark(range, DecorKind::Highlight { face }, CODE_PRIORITY);
                }
            }
        }
    }

    fn table(&mut self, node: Node<'_>) {
        let start = self.open_block();
        let mut cursor = node.walk();
        let mut rows: Vec<Vec<Inline>> = Vec::new();
        let mut aligns = Vec::new();
        for row in node.children(&mut cursor) {
            match row.kind() {
                "pipe_table_header" | "pipe_table_row" => {
                    let mut cells_cursor = row.walk();
                    let cells = row
                        .children(&mut cells_cursor)
                        .filter(|c| c.kind() == "pipe_table_cell")
                        .map(|cell| self.inline(cell))
                        .collect();
                    rows.push(cells);
                }
                "pipe_table_delimiter_row" => aligns = table::aligns(row),
                _ => {}
            }
        }
        for line in table::draw(&rows, &aligns, self.window_room()) {
            self.begin_line();
            for (part, style) in line {
                match style {
                    table::Style::Border => {
                        let start = self.out.text.len();
                        self.out.text.push_str(&part.text);
                        self.face(start..self.out.text.len(), self.look.table, BASE_PRIORITY);
                    }
                    table::Style::Header => {
                        let written = self.put(&part, 0..part.text.len());
                        self.face(written, self.look.header, BASE_PRIORITY);
                    }
                    table::Style::Cell => {
                        self.put(&part, 0..part.text.len());
                    }
                }
            }
            self.end_line();
        }
        self.close_block(node, start);
    }

    fn html(&mut self, node: Node<'_>) {
        let written = self.source.text[node.byte_range()].trim();
        if written.starts_with("<!--") && written.ends_with("-->") {
            return;
        }
        self.verbatim(node, self.look.html);
    }

    fn verbatim(&mut self, node: Node<'_>, face: Option<FaceId>) {
        let start = self.open_block();
        for line in code_lines(self.source.text, node, 0, false) {
            self.begin_line();
            let at = self.out.text.len();
            self.out.text.push_str(&self.source.text[line]);
            self.face(at..self.out.text.len(), face, BASE_PRIORITY);
            self.end_line();
        }
        self.close_block(node, start);
    }
}

/// Closing hashes need a preceding blank. Keep the final `#` in `# C#` and `# a \#`.
fn atx_content_end(src: &str, content: Range<usize>) -> usize {
    let written = src[content.clone()].trim_end_matches([' ', '\t', '\r']);
    let text = written.trim_end_matches('#');
    if text.len() == written.len() || !(text.is_empty() || text.ends_with([' ', '\t'])) {
        return content.end;
    }
    content.start + text.len()
}

fn is_block(kind: &str) -> bool {
    !(kind == "block_continuation" || kind.starts_with("list_marker") || kind.starts_with("task_list_marker"))
}

fn first_level(node: Node<'_>) -> usize {
    let mut cursor = node.walk();
    node.children(&mut cursor)
        .find_map(|c| {
            c.kind()
                .strip_prefix("atx_h")
                .and_then(|rest| rest.strip_suffix("_marker"))
                .and_then(|n| n.parse().ok())
        })
        .unwrap_or(1)
}

fn ordered_marker(src: &str, item: Node<'_>) -> Option<(u64, char)> {
    let marker = first(item, "list_marker_dot").or_else(|| first(item, "list_marker_parenthesis"))?;
    let written = src[marker.byte_range()].trim();
    let delimiter = written.chars().last()?;
    let number = written[..written.len() - delimiter.len_utf8()].parse().ok()?;
    Some((number, delimiter))
}

/// An item can include the indent before the next marker. That indent isn't a blank line.
fn ends_blank(item: &str) -> bool {
    let blank = |line: &str| line.trim_matches([' ', '\t', '\r', '>']).is_empty();
    let text = match item.rsplit_once('\n') {
        Some((lines, next)) if blank(next) => lines,
        _ => item,
    };
    text.rsplit_once('\n').is_some_and(|(_, last)| blank(last))
}

fn code_lines(src: &str, node: Node<'_>, strip: usize, preserve_blank_lines: bool) -> Vec<Range<usize>> {
    let indented = node.kind() == "indented_code_block";
    let mut cursor = node.walk();
    let mut continuations = node
        .children(&mut cursor)
        .filter(|c| c.kind() == "block_continuation")
        .map(|c| c.byte_range())
        .peekable();
    let range = node.byte_range();
    let mut lines = Vec::new();
    let mut at = range.start;
    let mut after_blank = false;
    while at < range.end {
        let next = memchr::memchr(b'\n', &src.as_bytes()[at..range.end]).map_or(range.end, |n| at + n);
        let continuation = continuations.next_if(|c| c.start == at);
        let mut start = continuation.as_ref().map_or(at, |c| c.end.min(next));
        // The quote or list prefix before a closing fence belongs to the content
        // node. It has no line break of its own and adds no blank line to the code.
        if start == range.end {
            break;
        }
        let end = if next > start && src.as_bytes()[next - 1] == b'\r' {
            next - 1
        } else {
            next
        };
        // Within an indented chunk the grammar already consumed its four
        // columns. At a new chunk a continuation covers only a list or quote.
        if !indented || continuation.is_none() || after_blank {
            for byte in src[start..end].bytes().take(strip) {
                match byte {
                    b' ' => start += 1,
                    b'\t' if indented => {
                        start += 1;
                        break;
                    }
                    _ => break,
                }
            }
        }
        after_blank = start == end;
        lines.push(start..end);
        at = next + 1;
    }
    let kept = lines
        .iter()
        .rposition(|line| !src[line.clone()].trim().is_empty())
        .map_or(0, |last| last + 1);
    if indented || !preserve_blank_lines || kept == 0 {
        lines.truncate(kept);
    }
    lines
}

fn breaks(text: &str, room: usize) -> Vec<Range<usize>> {
    breaks_by(text, room, |_, cells| cells)
}

/// With prose, `room` and cluster widths are in subcells.
fn breaks_by(text: &str, room: usize, mut width: impl FnMut(usize, usize) -> usize) -> Vec<Range<usize>> {
    let mut lines = Vec::new();
    let mut base = 0;
    for segment in text.split('\n') {
        let mut start = 0;
        let mut used = 0;
        // The last blank since the line's start, and the width of the line through it.
        let mut blank: Option<(usize, usize)> = None;
        for (i, cells) in clusters(segment) {
            let w = width(base + i, cells);
            if segment.as_bytes()[i] == b' ' {
                blank = Some((i, used + w));
            } else if used + w > room
                && let Some((at, through)) = blank.filter(|&(at, _)| at > start)
            {
                lines.push(base + start..base + at);
                start = at + 1;
                used -= through;
                blank = None;
            }
            used += w;
        }
        lines.push(base + start..base + segment.len());
        base += segment.len() + 1;
    }
    lines
}

/// Prose segments must be sorted and disjoint.
fn grid_gaps(segments: &[(Range<usize>, ProseStyle)], part: Range<usize>) -> Vec<Range<usize>> {
    let mut gaps = Vec::new();
    let mut at = part.start;
    for (range, _) in segments {
        let (start, end) = (range.start.max(part.start), range.end.min(part.end));
        if start >= end {
            continue;
        }
        if at < start {
            gaps.push(at..start);
        }
        at = end;
    }
    if at < part.end {
        gaps.push(at..part.end);
    }
    gaps
}

fn segment_at(segments: &[(Range<usize>, ProseStyle)], at: usize) -> Option<ProseStyle> {
    let i = segments.partition_point(|(range, _)| range.end <= at);
    segments
        .get(i)
        .filter(|(range, _)| range.start <= at)
        .map(|&(_, style)| style)
}

pub(super) fn fitted(text: &str, width: usize) -> Vec<Range<usize>> {
    let mut lines = Vec::new();
    for line in breaks(text, width) {
        let written = &text[line.clone()];
        let start = line.start + (written.len() - written.trim_start_matches(' ').len());
        let end = line.start + written.trim_end_matches(' ').len();
        let mut at = start;
        let mut used = 0;
        // Where the line could break after a cut, and the cells of the line through it.
        let mut cut: Option<(usize, usize)> = None;
        let mut graphemes = clusters(&text[start..end.max(start)]);
        while let Some((i, cells)) = graphemes.next() {
            let here = start + i;
            while used + cells > width && used > 0 {
                let (after, through) = cut.filter(|&(after, _)| after > at).unwrap_or((here, used));
                lines.push(at..after);
                at = after;
                used -= through;
                cut = None;
            }
            used += cells;
            if CUTS.contains(&text.as_bytes()[here]) {
                cut = Some((start + graphemes.at, used));
            }
        }
        lines.push(at..end.max(at));
    }
    lines
}

fn hanging(text: &str, first: usize, rest: usize) -> Vec<Range<usize>> {
    let mut lines = fitted(text, first);
    if first != rest && lines.len() > 1 {
        let next = &text[lines[0].end..];
        let from = lines[0].end + next.len() - next.trim_start_matches(' ').len();
        lines.truncate(1);
        lines.extend(
            fitted(&text[from..], rest)
                .into_iter()
                .map(|l| from + l.start..from + l.end),
        );
    }
    lines
}

/// Each run maps a byte range in the original line to its start after tab expansion.
fn untabified(line: &str, column: usize, tab: usize) -> (Cow<'_, str>, Vec<(Range<usize>, usize)>) {
    if !line.contains('\t') {
        return (Cow::Borrowed(line), vec![(0..line.len(), 0)]);
    }
    let mut drawn = String::with_capacity(line.len() + tab);
    let mut runs = Vec::new();
    let mut cells = column;
    let mut start = 0;
    for end in line.match_indices('\t').map(|(at, _)| at).chain([line.len()]) {
        if start < end {
            runs.push((start..end, drawn.len()));
            drawn.push_str(&line[start..end]);
            cells += text_cells(&line[start..end]);
        }
        if end < line.len() {
            let blanks = tab - cells % tab;
            drawn.extend(std::iter::repeat_n(' ', blanks));
            cells += blanks;
        }
        start = end + 1;
    }
    (Cow::Owned(drawn), runs)
}

#[test]
fn a_preferred_wrap_after_punctuation_keeps_its_combining_marks() {
    let text = "a_\u{301}bc";
    let lines: Vec<_> = fitted(text, 3).into_iter().map(|line| &text[line]).collect();
    assert_eq!(lines, ["a_\u{301}", "bc"]);
}
