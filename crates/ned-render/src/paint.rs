// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Painting one row into quads.
//! Record each glyph's atlas page. Pending glyphs leave a blank cell and mark the row as waiting.

use ned_display::row::Guide;
use ned_display::{
    Advance, CursorDraw, CursorShape, DisplayRow, FringeBitmap, FringeMark, Gutter, IconShape, PaneSide,
    RectPx, Rgba, RowKind, Run, RunFlags, Style, StyleFlags, StyleId, StyleTable, UnderlineKind,
    cluster_cells, small_radius,
};
use smallvec::SmallVec;
use unicode_segmentation::UnicodeSegmentation;

use crate::atlas::{Atlas, AtlasFull, PageMask};
use crate::font::book::Resolved;
use crate::font::pitch::{pen_offsets, prose_style};
use crate::font::shape::Shaper;
use crate::font::{CellMetrics, FaceId, FontBook, FontStyle, Primary, class_px};
use crate::glyph::{AtlasGlyph, Cached, GlyphCache, GlyphKey, VARIANTS};
use crate::gpu::Gpu;
use crate::quad::Quad;
use crate::sprite::{self, IconSprite, Pattern, Sprite, SpriteKey};
use crate::stats::FrameStats;

fn block_edge(width: u32, i: u32, parts: u32) -> u32 {
    u32::try_from(u64::from(width) * u64::from(i) / u64::from(parts)).unwrap_or(width)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Colors {
    pub fg: Rgba,
    pub bg: Option<Rgba>,
}

impl Colors {
    pub fn of(style: &Style, run: &Run, default_bg: Rgba) -> Colors {
        let fg = run.fg.unwrap_or(style.fg);
        let bg = run.bg.or(style.bg);
        if style.flags.contains(StyleFlags::INVERSE) {
            Colors {
                fg: bg.unwrap_or(default_bg),
                bg: Some(fg),
            }
        } else {
            Colors { fg, bg }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Pill {
    color: Rgba,
    block: bool,
}

impl Pill {
    fn of(style: &Style) -> Option<Pill> {
        style.pill.map(|color| Pill {
            color,
            block: style.flags.contains(StyleFlags::BLOCK),
        })
    }
}

/// Boxes on the default background and fake bar cursors get square outlines in `decorations`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Chip {
    fill: Rgba,
    border: Rgba,
    line: u8,
}

impl Chip {
    fn of(style: &Style, run: &Run, default_bg: Rgba) -> Option<Chip> {
        let (border, line) = style.boxed?;
        if run.flags.contains(RunFlags::FAKE_BAR) {
            return None;
        }
        let fill = Colors::of(style, run, default_bg)
            .bg
            .filter(|bg| *bg != default_bg)?;
        Some(Chip { fill, border, line })
    }
}

#[derive(Clone, Copy, Debug)]
struct BoxCursor {
    left: i32,
    right: i32,
    text: Rgba,
}

#[derive(Default)]
pub(crate) struct RowQuads {
    pub bg: Vec<Quad>,
    pub fg: Vec<Quad>,
    pub pages: PageMask,
    boxes: SmallVec<[BoxCursor; 1]>,
}

impl RowQuads {
    pub fn clear(&mut self) {
        self.bg.clear();
        self.fg.clear();
        self.boxes.clear();
        self.pages = PageMask::NONE;
    }

    pub fn clip(&mut self, (top, bottom): (i32, i32)) {
        let (top, bottom) = (top as f32, bottom as f32);
        self.bg.retain_mut(|q| q.clip_rows(top, bottom));
        self.fg.retain_mut(|q| q.clip_rows(top, bottom));
    }

    /// Test the cell's middle. Rounding can put the next glyph's pen inside the box,
    /// and RTL or sized runs can shift either edge by a pixel.
    fn glyph_color(&self, x: i32, color: Rgba) -> Rgba {
        if self.boxes.is_empty() {
            return color;
        }
        self.boxes
            .iter()
            .find(|b| x >= b.left && x < b.right)
            .map_or(color, |b| b.text)
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Pen {
    pub style: Primary,
    pub px: f32,
    pub size: u32,
    pub baseline: i32,
    pub color: Rgba,
    pub top: i32,
    pub height: u32,
    pub graph: bool,
    pub icon: Option<IconShape>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct RowBox {
    pub x: i32,
    pub y: i32,
    /// The right edge of the row's area, where `extend` fills end.
    pub right: i32,
}

pub(crate) struct Painter<'a> {
    pub gpu: &'a Gpu,
    pub atlas: &'a mut Atlas,
    pub glyphs: &'a mut GlyphCache,
    pub fonts: &'a mut FontBook,
    pub shaper: &'a mut Shaper,
    pub metrics: CellMetrics,
    /// The frame's font size. Scaled rows already encode their scale in the style classes.
    pub size_px: f32,
    pub grid: Advance,
    pub quads: &'a mut RowQuads,
    /// The atlas pages the slots read: no glyph this row needs may evict them.
    pub displayed: PageMask,
    pub stats: &'a mut FrameStats,
    /// After an atlas reset in this frame, glyphs that still do not fit are skipped.
    pub skip_full: bool,
    pub lcd: bool,
    pub subpixel_positioning: bool,
    pub translucent: bool,
}

/// Round halves up without a `roundf` call per glyph on baseline x86-64.
pub(crate) fn nearest(x: f32) -> i32 {
    let up = x + 0.5;
    let cut = up as i32;
    cut - i32::from(cut as f32 > up)
}

/// Split the nearest quarter pixel into a whole pixel and a subpixel variant as in Zed's GPUI.
pub(crate) fn pen_position(x: f32) -> (i32, u8) {
    let steps = nearest(x * f32::from(VARIANTS));
    let variants = i32::from(VARIANTS);
    (steps.div_euclid(variants), steps.rem_euclid(variants) as u8)
}

impl Painter<'_> {
    /// Layout already shifts RTL runs and cursors together to leave a cell at the right when possible.
    pub fn row(
        &mut self,
        row: &DisplayRow,
        place: RowBox,
        styles: &StyleTable,
        default_bg: Rgba,
        cursors: &[CursorDraw],
    ) -> Result<(), AtlasFull> {
        let height = u32::from(row.height);
        let baseline = place.y + i32::from(row.baseline);
        let x = place.x;
        self.place_cursors(x, cursors, styles, default_bg);
        let end = self.runs(row, &row.runs, (x, place.y, height, baseline), styles, default_bg)?;
        if let Some(id) = row.extend
            && place.right > end
        {
            let style = styles.get(id);
            if let Some(bg) = style.bg.filter(|bg| *bg != default_bg) {
                self.quads.bg.push(Quad::rect(
                    end,
                    place.y,
                    width_between(end, place.right),
                    height,
                    bg,
                ));
            }
            if style.flags.contains(StyleFlags::HATCH) {
                self.hatch((end, place.right), place.y, height, style.fg)?;
            }
        }
        if let Some((id, radius)) = row.shape
            && let Some(bg) = styles.get(id).bg
        {
            let w = width_between(x, place.right);
            let line = u16::from(sprite::thickness(self.metrics.cell_w));
            let border = styles
                .get(id)
                .boxed
                .map(|(color, width)| (color, u16::from(width.max(1)) * line));
            self.quads
                .bg
                .push(Quad::round_rect((x, place.y, w, height), radius, bg, border));
        }
        // On blank lines the `extend` fill would cover the guides.
        if let Some(guides) = row.guides.as_deref() {
            self.guides(guides, (x, place.y, height), styles);
        }
        // Fade the whole foreground against the actual background, including bands and rounded rows.
        if row.faded {
            for quad in &mut self.quads.fg {
                let [r, g, b, a] = quad.color.to_le_bytes();
                quad.color = u32::from_le_bytes([r, g, b, a.div_ceil(2)]);
            }
        }
        self.cursors(x, place.y, height, cursors, styles);
        Ok(())
    }

    fn guides(&mut self, guides: &[Guide], (x, top, height): (i32, i32, u32), styles: &StyleTable) {
        let width = u32::from(sprite::thickness(self.metrics.cell_w));
        let grid = self.grid;
        for guide in guides {
            let left = x.saturating_add(to_i32(grid.col_x(u32::from(guide.col))));
            let color = styles.get(guide.style).fg;
            self.quads.bg.push(Quad::rect(left, top, width, height, color));
        }
    }

    /// Returns the rightmost edge, or `x` for no runs.
    pub fn runs(
        &mut self,
        row: &DisplayRow,
        runs: &[Run],
        (x, top, height, baseline): (i32, i32, u32, i32),
        styles: &StyleTable,
        default_bg: Rgba,
    ) -> Result<i32, AtlasFull> {
        let mut end = x;
        // A graph cell can have several zero-cell runs of differently styled marks.
        let mut after_graph = false;
        for run in runs {
            let left = x.saturating_add(to_i32(run.x));
            self.run(
                row,
                run,
                (left, top, height, baseline),
                (styles, default_bg),
                after_graph,
            )?;
            end = end.max(left.saturating_add(to_i32(run.w)));
            if run.cells > 0 {
                after_graph = styles.get(run.style).flags.contains(StyleFlags::GRAPH);
            }
        }
        self.pills(runs, x, (top, height), styles);
        self.chips(runs, x, (top, height), styles, default_bg);
        Ok(end)
    }

    fn run(
        &mut self,
        row: &DisplayRow,
        run: &Run,
        (left, top, height, baseline): (i32, i32, u32, i32),
        (styles, default_bg): (&StyleTable, Rgba),
        after_graph: bool,
    ) -> Result<(), AtlasFull> {
        let style = styles.get(run.style);
        let fake_bar = run.flags.contains(RunFlags::FAKE_BAR);
        let colors = if fake_bar {
            // A fake bar cursor before ordinary text: the text keeps the default face, the bar takes the
            // cursor face's colour.
            Colors::of(styles.default_style(), run, default_bg)
        } else {
            Colors::of(style, run, default_bg)
        };
        // `chips` draws the fill and border together. A rectangular fill would square off the corners.
        let chip = Chip::of(style, run, default_bg).is_some();
        // Painting the clear colour again would hide the backdrop of a translucent frame.
        if let Some(bg) = colors.bg.filter(|bg| *bg != default_bg && !chip) {
            self.quads.bg.push(Quad::rect(left, top, run.w, height, bg));
        }
        if style.flags.contains(StyleFlags::HATCH) {
            self.hatch((left, left.saturating_add(to_i32(run.w))), top, height, style.fg)?;
        }
        let pen = self.pen(style, (top, height, baseline), colors.fg);
        if run.flags.contains(RunFlags::PROSE) && pen.icon.is_none() {
            let pen = Pen {
                style: Primary::prose(pen.style.style),
                ..pen
            };
            self.prose_text(row.run_text(run), left, pen, style.size_pct)?;
        } else {
            self.text(row, run, left, pen, after_graph)?;
        }
        if run.marks != StyleId::DEFAULT {
            self.space_marks(
                row.run_text(run),
                run,
                (left, top, height, baseline),
                (styles, default_bg),
            )?;
        }
        let unboxed;
        let decorated = if chip {
            unboxed = Style {
                boxed: None,
                ..*style
            };
            &unboxed
        } else {
            style
        };
        self.decorations(decorated, (left, top, run.w, height), baseline, run.cells)?;
        if fake_bar {
            let bar = u32::from(sprite::thickness(self.metrics.cell_w));
            let color = style.bg.unwrap_or(style.fg);
            self.quads.fg.push(Quad::rect(left, top, bar, height, color));
        }
        Ok(())
    }

    /// Merge touching runs of the same colour so a pill survives a run split.
    fn pills(&mut self, runs: &[Run], x: i32, row: (i32, u32), styles: &StyleTable) {
        let spans = runs.iter().flat_map(|run| {
            let left = x.saturating_add(to_i32(run.x));
            let pill = Pill::of(styles.get(run.style));
            let parts = if pill.is_some_and(|pill| pill.block) {
                u32::from(run.cells.max(1))
            } else {
                1
            };
            let edge = move |i: u32| left.saturating_add(to_i32(block_edge(run.w, i, parts)));
            (0..parts).map(move |i| (edge(i), edge(i + 1), pill))
        });
        self.pill_stretches(spans, row, (styles.pill_gap, 0));
    }

    fn chips(
        &mut self,
        runs: &[Run],
        x: i32,
        (top, height): (i32, u32),
        styles: &StyleTable,
        default_bg: Rgba,
    ) {
        let mut stretches: SmallVec<[(i32, i32, Chip); 4]> = SmallVec::new();
        for run in runs {
            let Some(chip) = Chip::of(styles.get(run.style), run, default_bg) else {
                continue;
            };
            let left = x.saturating_add(to_i32(run.x));
            let right = left.saturating_add(to_i32(run.w));
            match stretches.last_mut() {
                Some((_, last, last_chip)) if *last == left && *last_chip == chip => *last = right,
                _ => stretches.push((left, right, chip)),
            }
        }
        if stretches.is_empty() {
            return;
        }
        let corner = u32::from(small_radius(height));
        for (left, right, chip) in stretches {
            let w = width_between(left, right);
            self.quads.bg.push(Quad::round_rect(
                (left, top, w, height),
                to_u16(corner.min(height / 2).min(w / 2)),
                chip.fill,
                Some((chip.border, u16::from(chip.line.max(1)))),
            ));
        }
    }

    /// `gap` is a percentage of row height, split evenly above and below.
    /// Blocks stay separate so adjacent keys remain distinct.
    fn pill_stretches(
        &mut self,
        spans: impl IntoIterator<Item = (i32, i32, Option<Pill>)>,
        (top, height): (i32, u32),
        (gap, pad): (u8, i32),
    ) {
        let mut stretches: SmallVec<[(i32, i32, Pill); 4]> = SmallVec::new();
        for (left, right, pill) in spans {
            let Some(pill) = pill else {
                continue;
            };
            match stretches.last_mut() {
                Some((_, last, last_pill)) if !pill.block && *last == left && *last_pill == pill => {
                    *last = right
                }
                _ => stretches.push((left, right, pill)),
            }
        }
        let corner = u32::from(small_radius(height));
        for (left, right, pill) in stretches {
            let (inset, pad) = if pill.block {
                (((height + 10) / 20).max(1).min(height / 2), 0)
            } else {
                ((height * u32::from(gap.min(100)) + 100) / 200, pad)
            };
            let (left, right) = (left.saturating_sub(pad), right.saturating_add(pad));
            let (y, w, h) = (
                top.saturating_add(to_i32(inset)),
                width_between(left, right),
                height.saturating_sub(2 * inset),
            );
            self.quads.bg.push(Quad::round_rect(
                (left, y, w, h),
                to_u16(corner.min(h / 2).min(w / 2)),
                pill.color,
                None,
            ));
        }
    }

    fn space_marks(
        &mut self,
        text: &str,
        run: &Run,
        (left, top, height, baseline): (i32, i32, u32, i32),
        (styles, default_bg): (&StyleTable, Rgba),
    ) -> Result<(), AtlasFull> {
        if run.cells == 0 || !text.is_ascii() || text.len() != usize::from(run.cells) {
            return Ok(());
        }
        let style = styles.get(run.marks);
        let colors = Colors::of(style, run, default_bg);
        let under = Colors::of(styles.get(run.style), run, default_bg).bg;
        let pen = self.pen(style, (top, height, baseline), colors.fg);
        let pens = RunPens::of(run, left, usize::from(run.cells), self.grid);
        let x_of = |cells: usize| pens.edge(cells);
        for (i, _) in text.bytes().enumerate().filter(|(_, b)| *b == b' ') {
            let (x, next) = (x_of(i), x_of(i + 1));
            if let Some(bg) = colors.bg.filter(|bg| Some(*bg) != under) {
                self.quads
                    .bg
                    .push(Quad::rect(x, top, width_between(x, next), height, bg));
            }
            self.cluster("·", x as f32, next - x, pen)?;
        }
        Ok(())
    }

    pub fn pen(&self, style: &Style, (top, height, baseline): (i32, u32, i32), color: Rgba) -> Pen {
        let px = class_px(self.size_px, style.size_pct.max(1));
        Pen {
            style: FontStyle::of(style.weight, style.italic).into(),
            px,
            size: GlyphKey::size_of(px),
            baseline,
            color,
            top,
            height,
            graph: style.flags.contains(StyleFlags::GRAPH),
            icon: style.icon,
        }
    }

    fn place_cursors(&mut self, x: i32, cursors: &[CursorDraw], styles: &StyleTable, default_bg: Rgba) {
        for cursor in cursors.iter().filter(|c| c.shape == CursorShape::Box) {
            let style = styles.get(cursor.style);
            let left = x.saturating_add(to_i32(cursor.x));
            let text = if style.bg.is_some() { style.fg } else { default_bg };
            self.box_cursor((left, left.saturating_add(to_i32(cursor.w))), text);
        }
    }

    pub fn box_cursor(&mut self, (left, right): (i32, i32), text: Rgba) {
        self.quads.boxes.push(BoxCursor { left, right, text });
    }

    fn cursors(&mut self, x: i32, y: i32, height: u32, cursors: &[CursorDraw], styles: &StyleTable) {
        for cursor in cursors {
            let style = styles.get(cursor.style);
            let color = style.bg.unwrap_or(style.fg);
            let left = x.saturating_add(to_i32(cursor.x));
            self.cursor(cursor.shape, (left, y, cursor.w, height), color);
        }
    }

    /// On translucent frames the box goes first in the glyph pass to stay opaque.
    pub fn box_fill(&mut self, fill: Quad) {
        if self.translucent {
            self.quads.fg.insert(0, fill);
        } else {
            self.quads.bg.push(fill);
        }
    }

    pub fn cursor(&mut self, shape: CursorShape, (left, top, w, h): (i32, i32, u32, u32), color: Rgba) {
        match shape {
            CursorShape::Box => self.box_fill(Quad::rect(left, top, w, h, color)),
            CursorShape::Bar(px) => {
                self.quads
                    .fg
                    .push(Quad::rect(left, top, u32::from(px.max(1)), h, color));
            }
            CursorShape::Underline(px) => {
                let px = u32::from(px.max(1)).min(h);
                let y = top.saturating_add(to_i32(h - px));
                self.quads.fg.push(Quad::rect(left, y, w, px, color));
            }
            CursorShape::Hollow => outline(&mut self.quads.fg, (left, top, w, h), 1, color),
            CursorShape::Hidden => {}
        }
    }

    /// Right-aligned numbers leave one blank cell before the text.
    pub fn gutter(
        &mut self,
        (left, right): (i32, i32),
        gutter: &Gutter,
        styles: &StyleTable,
        (top, height, baseline): (i32, u32, i32),
    ) -> Result<(), AtlasFull> {
        let grid = self.grid;
        let count = if gutter.text.is_ascii() {
            u32::try_from(gutter.text.len()).unwrap_or(0)
        } else {
            gutter
                .text
                .graphemes(true)
                .map(|g| u32::from(cluster_cells(g).max(1)))
                .sum()
        };
        let style_at = |i: usize| {
            let i = u32::try_from(i).unwrap_or(u32::MAX);
            let span = gutter.faces.iter().find(|(range, _)| range.contains(&i));
            styles.get(span.map_or(gutter.style, |(_, style)| *style))
        };
        let first = if gutter.left {
            grid.cols_in(u32::try_from(right - left).unwrap_or(0))
        } else {
            count + 1
        };
        let back = |i: usize| first.saturating_sub(u32::try_from(i).unwrap_or(u32::MAX));
        let x_of = |i: usize| right - to_i32(grid.col_x(back(i)));
        let pen_x = |i: usize| RunPens::at(f64::from(right) - grid.pen(back(i)));
        let quarter = i32::from(self.metrics.cell_w) / 4;
        if !gutter.text.is_ascii() {
            let mut col = 0;
            let cells = gutter
                .text
                .grapheme_indices(true)
                .map(|(at, g)| {
                    let start = col;
                    col += usize::from(cluster_cells(g).max(1));
                    (at, g, start, col)
                })
                .collect::<SmallVec<[_; 8]>>();
            let spans = cells
                .iter()
                .map(|&(at, _, a, b)| (x_of(a), x_of(b), Pill::of(style_at(at))));
            self.pill_stretches(spans, (top, height), (styles.pill_gap, quarter));
            for (at, g, a, b) in cells {
                let style = style_at(at);
                let pen = self.pen(style, (top, height, baseline), style.fg);
                self.cluster(
                    g,
                    (f64::from(right) - grid.pen(back(a))) as f32,
                    x_of(b) - x_of(a),
                    pen,
                )?;
            }
            return Ok(());
        }
        let spans = (0..gutter.text.len()).map(|i| (x_of(i), x_of(i + 1), Pill::of(style_at(i))));
        self.pill_stretches(spans, (top, height), (styles.pill_gap, quarter));
        for (i, byte) in gutter.text.bytes().enumerate() {
            let style = style_at(i);
            let pen = self.pen(style, (top, height, baseline), style.fg);
            self.ascii_run_at(&[byte], pen_x(i), 0, pen)?;
        }
        Ok(())
    }

    pub fn fringe(
        &mut self,
        mark: &FringeMark,
        (left, right): (i32, i32),
        (top, height, bar): (i32, u32, u8),
        styles: &StyleTable,
    ) -> Result<(), AtlasFull> {
        let width = width_between(left, right);
        if width == 0 {
            return Ok(());
        }
        let key = SpriteKey {
            sprite: Sprite::Fringe(mark.bitmap),
            w: to_u16(width),
            h: to_u16(height),
            thickness: if matches!(mark.bitmap, FringeBitmap::Vcs(_)) {
                bar
            } else {
                1
            },
        };
        self.sprite(key, (left, top), styles.get(mark.style).fg)
    }

    fn text(
        &mut self,
        row: &DisplayRow,
        run: &Run,
        left: i32,
        pen: Pen,
        after_graph: bool,
    ) -> Result<(), AtlasFull> {
        let text = row.run_text(run);
        let blank_tab = run.flags.contains(RunFlags::TAB) && !run.flags.contains(RunFlags::WS_MARK);
        // Graph marks can have their own style and a zero-cell run. After ordinary text they are accents.
        if run.cells == 0 && (pen.graph || (after_graph && only_graph_marks(text))) {
            let w = width_before(run.x, self.grid, self.metrics.cell_w);
            return self.graph_marks(text, (left.saturating_sub(w), w), pen);
        }
        if run.cells == 0 || text.is_empty() || blank_tab {
            return Ok(());
        }
        let glyphs = glyph_cells(text);
        let (all, pens) = run_pens(run, left, glyphs, (self.grid, pen.px < self.metrics.px));
        let x_of = |cells: usize| pens.edge(cells);
        if let Some(shape) = pen.icon {
            // Trailing blanks give side panel icons enough width to match the text height.
            let mut cells = 0;
            let mut clusters = text.graphemes(true).peekable();
            let blank = |cluster: &&str| cluster.chars().all(char::is_whitespace);
            while let Some(cluster) = clusters.next() {
                let mut next = cells + usize::from(cluster_cells(cluster).max(1));
                if blank(&cluster) {
                    cells = next;
                    continue;
                }
                while let Some(after) = clusters.next_if(blank) {
                    next += usize::from(cluster_cells(after).max(1));
                }
                self.icon(shape, (x_of(cells), x_of(next)), pen)?;
                cells = next;
            }
            return Ok(());
        }
        let whole = pens.whole() || !self.subpixel_positioning;
        let pen_x = |cells: usize| {
            if whole {
                x_of(cells) as f32
            } else {
                pens.pen(cells)
            }
        };
        let ascii = |painter: &mut Self, bytes: &[u8], start: usize| {
            if whole {
                painter.ascii_run(bytes, |i| x_of(start + i), pen)
            } else {
                painter.ascii_run_at(bytes, pens, start, pen)
            }
        };
        if text.len() == all && text.is_ascii() {
            return ascii(self, text.as_bytes(), 0);
        }
        let (mut rest, mut cells) = (text, 0usize);
        while cells < all && !rest.is_empty() {
            let plain = plain_ascii(rest.as_bytes()).min(all - cells);
            if plain > 0 {
                ascii(self, &rest.as_bytes()[..plain], cells)?;
                (rest, cells) = (&rest[plain..], cells + plain);
                continue;
            }
            let Some(cluster) = rest.graphemes(true).next() else {
                break;
            };
            let width = usize::from(cluster_cells(cluster).max(1));
            let edges = (x_of(cells), x_of(cells + width));
            // Even in one font, hinting can move the filled and hollow glyphs differently.
            // The bar's tab and attention dots share the file mark's x-height box.
            match (row.kind, cluster) {
                (RowKind::ModeLine, "●" | "•") => self.icon(IconShape::Dot, edges, pen)?,
                (RowKind::ModeLine, "○") => self.icon(IconShape::Ring, edges, pen)?,
                _ => self.cluster(cluster, pen_x(cells), edges.1 - edges.0, pen)?,
            }
            (rest, cells) = (&rest[cluster.len()..], cells + width);
        }
        Ok(())
    }

    /// Use the same pen offsets the layout measured the run with.
    fn prose_text(&mut self, text: &str, left: i32, pen: Pen, pct: u16) -> Result<(), AtlasFull> {
        let prose = self.fonts.prose_at(self.size_px);
        let style = prose_style(pen.style.style);
        let subpixel_positioning = self.subpixel_positioning;
        let place = move |x: f32| {
            let x = left as f32 + x;
            if subpixel_positioning {
                pen_position(x)
            } else {
                (nearest(x), 0)
            }
        };
        if text.bytes().all(|b| (b' '..=b'~').contains(&b)) {
            let pens: SmallVec<[f32; 64]> =
                pen_offsets(&prose, text, style, pct).map(|(_, _, x)| x).collect();
            let end = pens
                .last()
                .map_or(0.0, |&x| x + prose.cluster(style, &text[text.len() - 1..], pct));
            let middle = |i: usize| {
                let right = pens.get(i + 1).copied().unwrap_or(end);
                nearest(left as f32 + (pens[i] + right) / 2.0)
            };
            return self.ascii_placed(text.as_bytes(), |i| place(pens[i]), middle, pen);
        }
        for (_, cluster, x) in pen_offsets(&prose, text, style, pct) {
            let (whole, variant) = place(x);
            let pen_x = whole as f32 + f32::from(variant) / f32::from(VARIANTS);
            let w = nearest(prose.cluster(style, cluster, pct)).max(1);
            self.cluster(cluster, pen_x, w, pen)?;
        }
        Ok(())
    }

    fn icon(&mut self, shape: IconShape, (x, next): (i32, i32), pen: Pen) -> Result<(), AtlasFull> {
        let ratio = pen.px / self.metrics.px.max(1.0);
        let heights = (self.metrics.x_height * ratio, self.metrics.cap_height * ratio);
        let color = self.quads.glyph_color(midway(x, next), pen.color);
        let sprite = IconSprite::new(shape, 0, pen.baseline - pen.top, heights);
        let key = SpriteKey {
            sprite: Sprite::Icon(sprite),
            w: to_u16(width_between(x, next)),
            h: to_u16(pen.height),
            thickness: 1,
        };
        if shape != IconShape::Spinner {
            return self.sprite(key, (x, pen.top), color);
        }
        if let Some(entry) = self.sprite_entry(key)? {
            let uv = [entry.uv[0], entry.uv[1], key.w, key.h];
            self.quads
                .fg
                .push(Quad::spinner(x, pen.top, uv, entry.page, color));
        }
        Ok(())
    }

    pub fn ascii_run(
        &mut self,
        bytes: &[u8],
        x_of: impl Fn(usize) -> i32,
        pen: Pen,
    ) -> Result<(), AtlasFull> {
        self.ascii_placed(bytes, |i| (x_of(i), 0), |i| midway(x_of(i), x_of(i + 1)), pen)
    }

    pub fn ascii_run_at(
        &mut self,
        bytes: &[u8],
        pens: RunPens,
        start: usize,
        pen: Pen,
    ) -> Result<(), AtlasFull> {
        let colored = self.fonts.face(self.fonts.primary(pen.style)).color;
        let middle = |i| pens.middle(start + i);
        if colored || !self.subpixel_positioning {
            return self.ascii_placed(bytes, |i| (pens.edge(start + i), 0), middle, pen);
        }
        self.ascii_placed(bytes, |i| pens.position(start + i), middle, pen)
    }

    fn ascii_placed(
        &mut self,
        bytes: &[u8],
        at: impl Fn(usize) -> (i32, u8),
        middle: impl Fn(usize) -> i32,
        pen: Pen,
    ) -> Result<(), AtlasFull> {
        let tone = self.glyphs.tone(pen.color);
        let table = self
            .glyphs
            .ascii_table(self.fonts.primary(pen.style), pen.size, self.lcd, tone);
        // The table's pages cover every glyph the loop takes from it; misses add their own.
        self.quads.pages = self.quads.pages.with(self.glyphs.ascii_pages(table));
        let mut i = 0;
        while i < bytes.len() {
            {
                let Some(entries) = self.glyphs.ascii_entries(table) else {
                    return Ok(());
                };
                let quads = &mut *self.quads;
                let plain = quads.boxes.is_empty();
                while let Some(&byte) = bytes.get(i) {
                    if byte > b' ' {
                        let (x, variant) = at(i);
                        match entries[usize::from(variant)][usize::from(byte & 0x7f)] {
                            Some(Cached::Placed(entry)) => {
                                let color = if plain {
                                    pen.color
                                } else {
                                    quads.glyph_color(middle(i), pen.color)
                                };
                                quads.fg.push(entry.quad(x, pen.baseline, color));
                            }
                            Some(Cached::Blank) => {}
                            _ => break,
                        }
                    }
                    i += 1;
                }
            }
            let Some(&byte) = bytes.get(i) else {
                break;
            };
            let (x, variant) = at(i);
            match self.glyphs.ascii_cached(table, variant, byte) {
                Some(Cached::NoRoom | Cached::TooLarge) => self.stats.dropped += 1,
                _ => self.ascii_glyph_in(table, byte, (x, variant, middle(i)), pen)?,
            }
            i += 1;
        }
        Ok(())
    }

    fn ascii_glyph_in(
        &mut self,
        table: usize,
        byte: u8,
        (x, variant, middle): (i32, u8, i32),
        pen: Pen,
    ) -> Result<(), AtlasFull> {
        let glyph = self.fonts.ascii_glyph(pen.style, byte);
        if glyph == 0 {
            let cell = i32::from(self.metrics.cell_w);
            let pen_x = x as f32 + f32::from(variant) / f32::from(VARIANTS);
            return self.cluster(char::from(byte).encode_utf8(&mut [0; 4]), pen_x, cell, pen);
        }
        let face = self.fonts.primary(pen.style);
        let key = GlyphKey {
            lcd: self.lcd,
            variant,
            tone: self.glyphs.tone(pen.color),
            ..GlyphKey::new(face, glyph, pen.size)
        };
        let in_use = self.in_use();
        let found = match self.glyphs.ascii_cached(table, variant, byte) {
            Some(entry) => Ok(entry),
            None => self.glyphs.ascii_fill(
                (&mut *self.atlas, self.gpu),
                self.fonts,
                (table, byte),
                key,
                in_use,
            ),
        };
        if let Some(entry) = self.fit(found)? {
            let color = self.quads.glyph_color(middle, pen.color);
            self.push_glyph(entry, x, pen.baseline, color);
        }
        Ok(())
    }

    pub fn cluster(&mut self, cluster: &str, x: f32, w: i32, pen: Pen) -> Result<(), AtlasFull> {
        let cluster = if pen.graph {
            match self.graph_piece(cluster, x, w, pen)? {
                Some(rest) => rest,
                None => return Ok(()),
            }
        } else {
            cluster
        };
        let mut chars = cluster.chars();
        let Some(base) = chars.next() else {
            return Ok(());
        };
        if base.is_whitespace() && cluster.len() == base.len_utf8() {
            return Ok(());
        }
        let cell = x.round() as i32;
        let color = self.quads.glyph_color(midway(cell, cell + w), pen.color);
        if chars.next().is_none() {
            if let Some(shape) = sprite::of_char(base) {
                return self.cell_sprite(shape, (cell, w), pen, color);
            }
            return self.char(base, x, w, pen, color);
        }
        self.shaped(cluster, base, (x, w), pen, color)
    }

    /// Draw trailing marks first so a stem stays under its node. Return any base still to draw as text.
    fn graph_piece<'c>(
        &mut self,
        cluster: &'c str,
        x: f32,
        w: i32,
        pen: Pen,
    ) -> Result<Option<&'c str>, AtlasFull> {
        let cell = x.round() as i32;
        let color = self.quads.glyph_color(midway(cell, cell + w), pen.color);
        let base = cluster.trim_end_matches(|c| sprite::Piece::of_mark(c).is_some());
        for piece in cluster[base.len()..].chars().filter_map(sprite::Piece::of_mark) {
            self.cell_sprite(Sprite::Graph(piece), (cell, w), pen, color)?;
        }
        let mut chars = base.chars();
        match (chars.next().and_then(sprite::Piece::of), chars.next()) {
            (Some(piece), None) => {
                self.cell_sprite(Sprite::Graph(piece), (cell, w), pen, color)?;
                Ok(None)
            }
            _ => Ok(Some(base)),
        }
    }

    fn graph_marks(&mut self, marks: &str, (cell, w): (i32, i32), pen: Pen) -> Result<(), AtlasFull> {
        let color = self.quads.glyph_color(midway(cell, cell + w), pen.color);
        for piece in marks.chars().filter_map(sprite::Piece::of_mark) {
            self.cell_sprite(Sprite::Graph(piece), (cell, w), pen, color)?;
        }
        Ok(())
    }

    /// Use the rounded advance for stroke thickness. Actual cell widths can alternate by a pixel.
    fn cell_sprite(
        &mut self,
        shape: Sprite,
        (x, w): (i32, i32),
        pen: Pen,
        color: Rgba,
    ) -> Result<(), AtlasFull> {
        let w = u32::try_from(w).unwrap_or(0);
        let cell_w = nearest(self.metrics.advance * pen.px / self.metrics.px.max(1.0));
        let key = SpriteKey {
            sprite: shape,
            w: to_u16(w),
            h: to_u16(pen.height),
            thickness: sprite::thickness(to_u16(u32::try_from(cell_w).unwrap_or(0))),
        };
        self.sprite(key, (x, pen.top), color)
    }

    pub fn sprite(&mut self, key: SpriteKey, (x, y): (i32, i32), color: Rgba) -> Result<(), AtlasFull> {
        if let Some(entry) = self.sprite_entry(key)? {
            self.quads
                .fg
                .push(Quad::glyph(x, y, entry.uv, entry.kind, entry.page, color));
        }
        Ok(())
    }

    fn sprite_entry(&mut self, key: SpriteKey) -> Result<Option<AtlasGlyph>, AtlasFull> {
        let in_use = self.in_use();
        let found = self.glyphs.sprite((&mut *self.atlas, self.gpu), key, in_use);
        let entry = self.fit(found)?;
        if let Some(entry) = entry {
            self.quads.pages = self.quads.pages.with(entry.pages);
        }
        Ok(entry)
    }

    fn char(&mut self, c: char, x: f32, w: i32, pen: Pen, color: Rgba) -> Result<(), AtlasFull> {
        let primary = self.fonts.primary(pen.style);
        let (face, glyph) = match self.fonts.resolve(c, pen.style) {
            Resolved::Glyph(face, glyph) => (face, glyph),
            Resolved::Missing => (primary, 0),
            Resolved::Pending => return Ok(()),
        };
        let (px, offset) = if face == primary {
            (pen.px, 0.0)
        } else {
            let advance = self.fonts.face(face).advance(glyph, pen.px);
            self.fit_in_cells(face, (advance, pen.px), w)
        };
        self.glyph(face, glyph, px, (x + offset, pen.baseline), color)
    }

    fn shaped(
        &mut self,
        cluster: &str,
        base: char,
        (x, w): (f32, i32),
        pen: Pen,
        color: Rgba,
    ) -> Result<(), AtlasFull> {
        let primary = self.fonts.primary(pen.style);
        let face = match self.fonts.resolve_cluster(cluster, pen.style) {
            Resolved::Glyph(face, _) => face,
            Resolved::Missing => return self.char(base, x, w, pen, color),
            Resolved::Pending => return Ok(()),
        };
        let Some(shaped) = self.shaper.shape(self.fonts, face, cluster).cloned() else {
            return self.char(base, x, w, pen, color);
        };
        let upem = f32::from(shaped.upem.max(1));
        let (px, offset) = if face == primary {
            (pen.px, 0.0)
        } else {
            let advance = shaped.advance as f32 * pen.px / upem;
            self.fit_in_cells(face, (advance, pen.px), w)
        };
        let scale = px / upem;
        for glyph in &shaped.glyphs {
            let gx = x + offset + glyph.x as f32 * scale;
            let gy = pen.baseline - (glyph.y as f32 * scale).round() as i32;
            self.glyph(face, glyph.glyph, px, (gx, gy), color)?;
        }
        Ok(())
    }

    fn glyph(
        &mut self,
        face: FaceId,
        glyph: u16,
        px: f32,
        (x, baseline): (f32, i32),
        color: Rgba,
    ) -> Result<(), AtlasFull> {
        let colored = self.fonts.face(face).color;
        let (x, variant) = if colored || !self.subpixel_positioning {
            (x.round() as i32, 0)
        } else {
            pen_position(x)
        };
        let key = GlyphKey {
            variant,
            lcd: self.lcd && !colored,
            tone: if colored { 0 } else { self.glyphs.tone(color) },
            ..GlyphKey::new(face, glyph, GlyphKey::size_of(px))
        };
        let in_use = self.in_use();
        let found = self
            .glyphs
            .get((&mut *self.atlas, self.gpu), self.fonts, key, in_use);
        if let Some(entry) = self.fit(found)? {
            self.push_glyph(entry, x, baseline, color);
        }
        Ok(())
    }

    fn fit_in_cells(&self, face: FaceId, (advance, px): (f32, f32), w: i32) -> (f32, f32) {
        if w <= 0 {
            return (px, 0.0);
        }
        let room = w as f32;
        let (px, advance) = if self.fonts.face(face).color && advance > room {
            let shrunk = (px * room / advance).floor().max(1.0);
            (shrunk, advance * shrunk / px)
        } else {
            (px, advance)
        };
        let offset = ((room - advance) / 2.0).max(0.0);
        if self.subpixel_positioning {
            (px, offset)
        } else {
            (px, offset.round())
        }
    }

    /// Protect both the displayed slots and the unfinished row from atlas eviction.
    fn in_use(&self) -> PageMask {
        self.quads.pages.with(self.displayed)
    }

    /// Propagate `AtlasFull` to restart the frame with a fresh atlas, but only once.
    fn fit(&mut self, found: Result<Cached, AtlasFull>) -> Result<Option<AtlasGlyph>, AtlasFull> {
        match found {
            Ok(Cached::Placed(glyph)) => Ok(Some(glyph)),
            Ok(Cached::Blank) => Ok(None),
            Ok(Cached::Pending) => {
                self.quads.pages = self.quads.pages.with(PageMask::WAITING);
                Ok(None)
            }
            Ok(Cached::NoRoom | Cached::TooLarge) => {
                self.stats.dropped += 1;
                Ok(None)
            }
            Err(AtlasFull) if self.skip_full => {
                self.stats.dropped += 1;
                Ok(None)
            }
            Err(full) => Err(full),
        }
    }

    fn push_glyph(&mut self, glyph: AtlasGlyph, x: i32, baseline: i32, color: Rgba) {
        self.quads.pages = self.quads.pages.with(glyph.pages);
        self.quads.fg.push(glyph.quad(x, baseline, color));
    }

    pub fn decorations(
        &mut self,
        style: &Style,
        (left, top, w, h): (i32, i32, u32, u32),
        baseline: i32,
        cells: u16,
    ) -> Result<(), AtlasFull> {
        let m = self.metrics;
        let stroke = u32::from(m.stroke);
        if let Some((kind, color)) = style.underline {
            let y = baseline.saturating_add(i32::from(m.underline));
            match kind {
                UnderlineKind::Line => self.quads.fg.push(Quad::rect(left, y, w, stroke, color)),
                UnderlineKind::Double => {
                    self.quads.fg.push(Quad::rect(left, y, w, stroke, color));
                    let second = y.saturating_add(to_i32(2 * stroke));
                    self.quads.fg.push(Quad::rect(left, second, w, stroke, color));
                }
                UnderlineKind::Wave => self.pattern(Pattern::Wave, (left, w, cells), (y, top, h), color)?,
                UnderlineKind::Dotted => self.pattern(Pattern::Dots, (left, w, cells), (y, top, h), color)?,
                UnderlineKind::Dashed => {
                    self.pattern(Pattern::Dashes, (left, w, cells), (y, top, h), color)?
                }
            }
        }
        if let Some(color) = style.strike {
            let y = baseline.saturating_sub(i32::from(m.strike));
            self.quads.fg.push(Quad::rect(left, y, w, stroke, color));
        }
        if let Some(color) = style.overline {
            self.quads.fg.push(Quad::rect(left, top, w, stroke, color));
        }
        if let Some((color, line)) = style.boxed {
            outline(
                &mut self.quads.fg,
                (left, top, w, h),
                u32::from(line.max(1)),
                color,
            );
        }
        Ok(())
    }

    fn pattern(
        &mut self,
        pattern: Pattern,
        (left, w, cells): (i32, u32, u16),
        (y, top, height): (i32, i32, u32),
        color: Rgba,
    ) -> Result<(), AtlasFull> {
        let cell_w = w.checked_div(u32::from(cells)).unwrap_or(w).max(1);
        let thickness = self.metrics.stroke.clamp(1, 255) as u8;
        let tile_h = sprite::underline_height(pattern, thickness);
        let bottom = top.saturating_add(to_i32(height));
        let y = y.min(bottom - i32::from(tile_h)).max(top);
        let key = |tile_w: u32| SpriteKey {
            sprite: Sprite::Underline(pattern),
            w: to_u16(tile_w),
            h: tile_h,
            thickness,
        };
        let whole = w / cell_w;
        if whole > 0
            && let Some(tile) = self.sprite_entry(key(cell_w))?
        {
            for i in 0..whole {
                let x = left.saturating_add(to_i32(i * cell_w));
                self.quads
                    .fg
                    .push(Quad::glyph(x, y, tile.uv, tile.kind, tile.page, color));
            }
        }
        let last = w - whole * cell_w;
        if last > 0 {
            let x = left.saturating_add(to_i32(whole * cell_w));
            self.sprite(key(last), (x, y), color)?;
        }
        Ok(())
    }

    /// Use the default grid so stripes line up across rows.
    fn hatch(
        &mut self,
        (left, right): (i32, i32),
        top: i32,
        height: u32,
        color: Rgba,
    ) -> Result<(), AtlasFull> {
        let cell = i32::from(self.metrics.cell_w.max(1));
        let thickness = sprite::thickness(self.metrics.cell_w);
        let period = i64::from(sprite::hatch_period(thickness));
        let mut tiles: SmallVec<[(u16, i32, Option<AtlasGlyph>); 4]> = SmallVec::new();
        let mut x = left;
        while x < right {
            let w = cell.min(right - x);
            let phase = u16::try_from((i64::from(x) + i64::from(top)).rem_euclid(period)).unwrap_or(0);
            let tile = match tiles.iter().find(|(p, tw, _)| *p == phase && *tw == w) {
                Some(&(_, _, tile)) => tile,
                None => {
                    let key = SpriteKey {
                        sprite: Sprite::Hatch(phase),
                        w: to_u16(u32::try_from(w).unwrap_or(0)),
                        h: to_u16(height),
                        thickness,
                    };
                    let tile = self.sprite_entry(key)?;
                    tiles.push((phase, w, tile));
                    tile
                }
            };
            if let Some(entry) = tile {
                self.quads
                    .bg
                    .push(Quad::glyph(x, top, entry.uv, entry.kind, entry.page, color));
            }
            x += w;
        }
        Ok(())
    }
}

const NOTHING: Rgba = Rgba {
    r: 0,
    g: 0,
    b: 0,
    a: 0,
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct FloatShape {
    /// Its rectangle in frame pixels, border and padding included.
    pub rect: RectPx,
    pub radius: u16,
    pub fill: Rgba,
    pub border: Option<(Rgba, u32)>,
    /// The shadow's colour, blur radius and offset (right, down), in pixels.
    pub shadow: Option<(Rgba, u16, (i16, i16))>,
    /// The pane starts at the divider's x or y coordinate, depending on its side.
    pub pane: Option<(PaneSide, i32, Rgba)>,
}

impl Painter<'_> {
    /// A pane goes over the fill and under the border.
    pub fn float_shape(&mut self, shape: &FloatShape) {
        shape_quads(shape, &mut self.quads.bg);
    }
}

fn shape_quads(shape: &FloatShape, out: &mut Vec<Quad>) {
    let RectPx { x, y, w, h } = shape.rect;
    if shape.radius == 0 && shape.shadow.is_none() {
        out.push(Quad::rect(x, y, w, h, shape.fill));
        if let Some((side, divider, color)) = shape.pane {
            let from = divider.saturating_add(1);
            let (px, py, pw, ph) = strip(shape.rect, side, from, far_edge(shape.rect, side));
            out.push(Quad::rect(px, py, pw, ph, color));
            pane_divider(shape, side, divider, out);
        }
        if let Some((color, width)) = shape.border {
            outline(out, (x, y, w, h), width, color);
        }
        return;
    }
    if let Some((color, blur, (dx, dy))) = shape.shadow {
        let at = (
            x.saturating_add(i32::from(dx)),
            y.saturating_add(i32::from(dy)),
            w,
            h,
        );
        out.push(Quad::shadow(at, shape.radius, blur, color));
    }
    let border = shape.border.map(|(color, width)| (color, to_u16(width)));
    let Some((side, divider, color)) = shape.pane else {
        out.push(Quad::round_rect((x, y, w, h), shape.radius, shape.fill, border));
        return;
    };
    out.push(Quad::round_rect((x, y, w, h), shape.radius, shape.fill, None));
    // Only the far corners of the pane follow the card's radius.
    let from = divider.saturating_add(1);
    let far = far_edge(shape.rect, side);
    let corners = far.saturating_sub(2 * i32::from(shape.radius)).max(from);
    let straight_end = far.saturating_sub(i32::from(shape.radius)).max(from);
    let (px, py, pw, ph) = strip(shape.rect, side, from, straight_end);
    out.push(Quad::rect(px, py, pw, ph, color));
    out.push(Quad::round_rect(
        strip(shape.rect, side, corners, far),
        shape.radius,
        color,
        None,
    ));
    pane_divider(shape, side, divider, out);
    if let Some(border) = border {
        out.push(Quad::round_rect(
            (x, y, w, h),
            shape.radius,
            NOTHING,
            Some(border),
        ));
    }
}

fn pane_divider(shape: &FloatShape, side: PaneSide, at: i32, out: &mut Vec<Quad>) {
    let Some((color, width)) = shape.border else {
        return;
    };
    let RectPx { x, y, w, h } = shape.rect;
    match side {
        PaneSide::Right => out.push(Quad::rect(
            at,
            y.saturating_add(to_i32(width)),
            width,
            h.saturating_sub(2 * width),
            color,
        )),
        PaneSide::Below => out.push(Quad::rect(
            x.saturating_add(to_i32(width)),
            at,
            w.saturating_sub(2 * width),
            width,
            color,
        )),
    }
}

fn far_edge(rect: RectPx, side: PaneSide) -> i32 {
    match side {
        PaneSide::Right => rect.right(),
        PaneSide::Below => rect.bottom(),
    }
}

fn strip(rect: RectPx, side: PaneSide, from: i32, to: i32) -> (i32, i32, u32, u32) {
    match side {
        PaneSide::Right => (from, rect.y, width_between(from, to), rect.h),
        PaneSide::Below => (rect.x, from, rect.w, width_between(from, to)),
    }
}

pub(crate) fn outline(out: &mut Vec<Quad>, (x, y, w, h): (i32, i32, u32, u32), line: u32, color: Rgba) {
    let line = line.min(w).min(h);
    let right = x.saturating_add(to_i32(w - line));
    let bottom = y.saturating_add(to_i32(h - line));
    out.push(Quad::rect(x, y, w, line, color));
    out.push(Quad::rect(x, bottom, w, line, color));
    out.push(Quad::rect(x, y, line, h, color));
    out.push(Quad::rect(right, y, line, h, color));
}

/// Leave the last ASCII byte with any following non-ASCII text. It may start a cluster.
fn plain_ascii(bytes: &[u8]) -> usize {
    if bytes.is_ascii() {
        return bytes.len();
    }
    bytes
        .iter()
        .position(|b| !b.is_ascii())
        .map_or(bytes.len(), |other| other.saturating_sub(1))
}

/// Fixed-point pens avoid per-glyph float conversions and rounding on the ASCII path.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RunPens {
    first: i64,
    step: i64,
}

/// The fraction bits of a [`RunPens`] pen: a frame of a million pixels and a run of 65 535 cells fit in
/// `i64`, and a step is off by less than 2⁻³² px.
const PEN_BITS: u32 = 32;

const VARIANT_BITS: u32 = VARIANTS.trailing_zeros();

const _: () = assert!(VARIANTS.is_power_of_two());

impl RunPens {
    fn of(run: &Run, left: i32, glyphs: usize, grid: Advance) -> RunPens {
        let col = grid.col_at(run.x);
        // Text of another size has glyphs on fewer or more cells than its run's: they keep their own
        // spacing even when the run happens to lie on the columns.
        if glyphs == usize::from(run.cells) && grid.span(col, u32::from(run.cells)) == (run.x, run.w) {
            // Restore the fraction lost when the layout snapped the run's left edge.
            let first = f64::from(left) + (grid.pen(col) - f64::from(run.x));
            return RunPens {
                first: fixed(first),
                step: fixed(f64::from(grid.px())),
            };
        }
        Self::spread(left, run.w, drawn_cells(glyphs, run.cells))
    }

    fn spread(left: i32, w: u32, cells: usize) -> RunPens {
        RunPens {
            first: i64::from(left) << PEN_BITS,
            step: fixed(f64::from(w) / cells.max(1) as f64),
        }
    }

    pub fn columns(x: i32, grid: Advance) -> RunPens {
        RunPens {
            first: i64::from(x) << PEN_BITS,
            step: fixed(f64::from(grid.px())),
        }
    }

    fn at(x: f64) -> RunPens {
        RunPens {
            first: fixed(x),
            step: 0,
        }
    }

    fn fixed_pen(self, cells: usize) -> i64 {
        self.first + cells as i64 * self.step
    }

    fn pen(self, cells: usize) -> f32 {
        (self.fixed_pen(cells) as f64 / (1u64 << PEN_BITS) as f64) as f32
    }

    fn edge(self, cells: usize) -> i32 {
        ((self.fixed_pen(cells) + (1 << (PEN_BITS - 1))) >> PEN_BITS) as i32
    }

    fn middle(self, cells: usize) -> i32 {
        ((self.fixed_pen(cells) + self.step / 2) >> PEN_BITS) as i32
    }

    fn position(self, cells: usize) -> (i32, u8) {
        let shift = PEN_BITS - VARIANT_BITS;
        let steps = (self.fixed_pen(cells) + (1 << (shift - 1))) >> shift;
        (
            (steps >> VARIANT_BITS) as i32,
            (steps & i64::from(VARIANTS - 1)) as u8,
        )
    }

    fn whole(self) -> bool {
        (self.first | self.step) & ((1 << PEN_BITS) - 1) == 0
    }
}

fn fixed(x: f64) -> i64 {
    (x * (1u64 << PEN_BITS) as f64) as i64
}

fn glyph_cells(text: &str) -> usize {
    if text.is_ascii() {
        text.len()
    } else {
        text.graphemes(true)
            .map(|c| usize::from(cluster_cells(c).max(1)))
            .sum()
    }
}

/// Smaller text can fit more glyphs than the run has columns. Draw them all.
fn run_pens(run: &Run, left: i32, glyphs: usize, (grid, smaller): (Advance, bool)) -> (usize, RunPens) {
    if smaller && glyphs > usize::from(run.cells) {
        (glyphs, RunPens::spread(left, run.w, glyphs))
    } else {
        (
            drawn_cells(glyphs, run.cells),
            RunPens::of(run, left, glyphs, grid),
        )
    }
}

fn drawn_cells(glyphs: usize, run_cells: u16) -> usize {
    let cells = usize::from(run_cells);
    if glyphs > 0 && glyphs < cells {
        glyphs
    } else {
        cells
    }
}

pub(crate) fn to_i32(v: impl TryInto<i32>) -> i32 {
    v.try_into().unwrap_or(i32::MAX)
}

pub(crate) fn to_u16(v: u32) -> u16 {
    u16::try_from(v).unwrap_or(u16::MAX)
}

fn midway(left: i32, right: i32) -> i32 {
    left + (right - left) / 2
}

/// A zero-cell graph mark needs the preceding column's actual width, which can vary by a pixel.
fn width_before(x: u32, grid: Advance, cell_w: u16) -> i32 {
    let col = grid.col_at(x);
    match col.checked_sub(1) {
        Some(before) => to_i32(grid.col_x(col)) - to_i32(grid.col_x(before)),
        None => i32::from(cell_w),
    }
}

pub(crate) fn width_between(left: i32, right: i32) -> u32 {
    u32::try_from(right.saturating_sub(left)).unwrap_or(0)
}

fn only_graph_marks(text: &str) -> bool {
    !text.is_empty() && text.chars().all(|c| sprite::Piece::of_mark(c).is_some())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ned_display::StyleId;

    fn run() -> Run {
        Run {
            x: 0,
            w: 8,
            cells: 1,
            text: (0, 1),
            style: StyleId::DEFAULT,
            fg: None,
            bg: None,
            flags: RunFlags::ASCII,
            marks: StyleId::DEFAULT,
        }
    }

    #[test]
    fn fixed_point_pens_round_as_float_pens_do() {
        for x in [
            8.0, 8.1, 8.3, 8.5, 8.9, 16.8, 25.2, 0.0, -0.25, -0.4, -0.6, -2.5, 1999.4,
        ] {
            let pens = RunPens::at(x);
            assert_eq!(pens.position(0), pen_position(x as f32), "{x}");
            assert_eq!(pens.edge(0), nearest(x as f32), "{x}");
        }
        let pens = RunPens::of(
            &Run {
                x: 0,
                w: 84,
                cells: 10,
                ..run()
            },
            0,
            10,
            Advance::of(8.4, 8),
        );
        assert_eq!(
            (pens.position(1), pens.position(2), pens.position(5)),
            ((8, 2), (16, 3), (42, 0))
        );
        assert!(!pens.whole());
    }

    #[test]
    fn a_glyphs_cell_middle_lies_in_its_own_box_alone() {
        let (text, cursor) = (Rgba::rgb(0x18, 0x18, 0x18), Rgba::rgb(0xc8, 0xc8, 0xd5));
        let origin = 37;
        // How often the left edge or the floored pen would pick a neighbour's box.
        let (mut by_edge, mut by_pen) = (0, 0);
        let mut check = |what: &str, run: &Run, glyphs: usize, boxes: &[(i32, i32)], grid: Advance| {
            let pens = RunPens::of(run, origin + to_i32(run.x), glyphs, grid);
            for (j, &(left, right)) in boxes.iter().enumerate() {
                let mut quads = RowQuads::default();
                quads.boxes.push(BoxCursor { left, right, text });
                for i in 0..glyphs {
                    let under = quads.glyph_color(pens.middle(i), cursor) == text;
                    assert_eq!(under, i == j, "{what}: box on glyph {j}, glyph {i}, {pens:?}");
                    by_edge += usize::from((quads.glyph_color(pens.edge(i), cursor) == text) != (i == j));
                    by_pen +=
                        usize::from((quads.glyph_color(pens.position(i).0, cursor) == text) != (i == j));
                }
            }
        };
        for pct in [90, 100, 110, 125, 150, 175, 200] {
            let grid = Advance::of(8.4 * pct as f32 / 100.0, 8);
            let col_box = |col: u32, shift: u32| {
                let (x, w) = grid.span(col, 1);
                (origin + to_i32(x + shift), origin + to_i32(x + shift + w))
            };
            for c0 in 0..12 {
                for cells in [1u16, 2, 5, 6, 13, 44] {
                    let (x, w) = grid.span(c0, u32::from(cells));
                    for shift in [0, 1, 3, 7, 580] {
                        let run = Run {
                            x: x + shift,
                            w,
                            cells,
                            ..run()
                        };
                        let boxes: Vec<_> = (0..u32::from(cells)).map(|i| col_box(c0 + i, shift)).collect();
                        let what = format!("{pct} %: {cells} cells from column {c0} moved {shift} px");
                        check(&what, &run, usize::from(cells), &boxes, grid);
                    }
                }
                // Scaled text uses its own advance for boxes while pens spread over the run.
                for ratio in [1.1, 1.2, 1.5, 2.0] {
                    let advance = f64::from(grid.px()) * ratio;
                    let start = grid.pen(c0);
                    // The layout's whole pixel of a unit's position (`Measure::px`).
                    let snap = |x: f64| (x + 0.5) as i32;
                    for glyphs in [1usize, 3, 6, 7, 10, 20] {
                        let edge = |j: usize| snap(start + j as f64 * advance);
                        let run = Run {
                            x: grid.col_x(c0),
                            w: u32::try_from(edge(glyphs) - edge(0)).unwrap_or(0),
                            cells: (glyphs as f64 * ratio).ceil() as u16,
                            ..run()
                        };
                        let boxes: Vec<_> = (0..glyphs)
                            .map(|j| (origin + edge(j), origin + edge(j + 1)))
                            .collect();
                        let what = format!("{pct} %: {glyphs} glyphs of {ratio} from column {c0}");
                        check(&what, &run, glyphs, &boxes, grid);
                    }
                }
            }
        }
        assert!(
            by_edge > 0,
            "left edges fall into a neighbour's box off the columns"
        );
        assert!(by_pen > by_edge, "floored pens fall into one on the columns too");
    }

    #[test]
    fn block_edges_and_hatch_phases_fit_wide_cells() {
        assert_eq!(block_edge(200_000, 24_999, 25_000), 199_992);
        assert_eq!(sprite::hatch_period(sprite::thickness(204)), 260);
        assert_eq!(sprite::hatch_period(sprite::thickness(1024)), 1280);
        assert_eq!(sprite::thickness(u16::MAX), u8::MAX);
    }

    #[test]
    fn ascii_stretches_stop_before_a_byte_that_may_begin_a_cluster() {
        assert_eq!(plain_ascii(b"plain"), 5);
        assert_eq!(plain_ascii("it\u{2019}s".as_bytes()), 1, "t may take a mark");
        assert_eq!(plain_ascii("e\u{301}".as_bytes()), 0);
        assert_eq!(plain_ascii("\u{2019}s".as_bytes()), 0);
        assert_eq!(plain_ascii(b""), 0);
    }
}
