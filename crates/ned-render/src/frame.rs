// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Cache row slots per surface and share the atlas across windows. A row can be reused only
//! while its signature, frame-wide inputs and atlas pages are still valid.

use std::ops::Range;
use std::time::Instant;

use ned_base::budget::{self, SpanId};
use ned_display::{
    Advance, FloatSnap, FrameSnap, FringeBitmap, PaneSide, RectPx, Rgba, Style, StyleId, StyleTable,
    TermView, TextRendering, VcsKind, scaled_class,
};
use rustc_hash::FxHashMap;

use crate::atlas::{Atlas, AtlasFull, AtlasSides, PageMask};
use crate::font::shape::Shaper;
use crate::font::{CellMetrics, FontBook, class_px};
use crate::glyph::{GlyphCache, GlyphKey, RasterDone, RasterJob, subpixel_text};
use crate::gpu::{Gpu, TargetFormat};
use crate::image::ImageLayer;
use crate::paint::{FloatShape, Painter, RowBox, RowQuads, to_i32, width_between};
use crate::pipelines::{Globals, Pipelines};
use crate::place::{Content, DIVIDERS, Placed, Placement, dividers_hash, float_frame_hash, placements};
use crate::quad::Quad;
use crate::slots::{SlotShape, SlotTable};
use crate::stats::FrameStats;
use crate::term_paint::{TermCopies, TermRowPlace, TermScratch};

/// Existing styles never change within an epoch, even when new styles are appended.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Inputs {
    styles: u64,
    clear: Option<Rgba>,
    atlas: u64,
    fonts: u64,
    px: f32,
    lcd: bool,
    subpixel_positioning: bool,
    /// Draw box cursors with glyphs to keep them opaque.
    translucent: bool,
}

struct Surface {
    slots: SlotTable,
    shapes: Vec<SlotShape>,
    signatures: Vec<u64>,
    dirty: Vec<usize>,
    clear: Rgba,
    inputs: Inputs,
}

/// The surface a renderer draws before any is selected: the only one of an offscreen renderer.
const FIRST_SURFACE: u64 = u64::MAX;

pub struct Renderer {
    pipelines: Pipelines,
    globals: wgpu::Buffer,
    written: Globals,
    text: TextRendering,
    dual_source: bool,
    opaque: bool,
    drawn_lcd: bool,
    bind_group: wgpu::BindGroup,
    bound_views: u64,
    atlas: Atlas,
    glyphs: GlyphCache,
    fonts: FontBook,
    shaper: Shaper,
    terms: TermCopies,
    term_scratch: TermScratch,
    slots: SlotTable,
    pub(crate) images: ImageLayer,
    shapes: Vec<SlotShape>,
    signatures: Vec<u64>,
    dirty: Vec<usize>,
    scale: f32,
    /// The size the text is drawn at in points: a frame's own `font.size`; `None` the book's.
    font_size: Option<f32>,
    metrics: CellMetrics,
    clear: Rgba,
    inputs: Inputs,
    quads: RowQuads,
    scaled_styles: ScaledStyles,
    skip_full: bool,
    stats: FrameStats,
    surface: u64,
    others: FxHashMap<u64, Surface>,
}

impl Renderer {
    pub fn new(gpu: &Gpu, format: TargetFormat, fonts: FontBook, scale: f32) -> Renderer {
        Self::with_atlas(gpu, format, fonts, scale, AtlasSides::DEFAULT)
    }

    pub(crate) fn with_atlas(
        gpu: &Gpu,
        format: TargetFormat,
        mut fonts: FontBook,
        scale: f32,
        sides: AtlasSides,
    ) -> Renderer {
        let device = &gpu.device;
        let text = fonts.config().text;
        let dual_source = gpu.dual_source_blending();
        let pipelines = Pipelines::new(device, format.0, subpixel_text(&text, scale, true, dual_source));
        let atlas = Atlas::new(device, sides);
        let globals = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("ned.globals"),
            size: size_of::<Globals>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut glyphs = GlyphCache::new(text.hinting, fonts.config().portable_glyphs);
        // Upload on demand to avoid sending every ASCII face and subpixel variant
        // on the first frame.
        glyphs.sync(&atlas);
        glyphs.warm(fonts.take_prewarmed());
        let bind_group = bind_group(device, &pipelines, &globals, &atlas);
        let metrics = fonts.cell_metrics(fonts.px_size(scale));
        Renderer {
            pipelines,
            globals,
            written: Globals::default(),
            text,
            dual_source,
            opaque: true,
            drawn_lcd: false,
            bind_group,
            bound_views: atlas.views(),
            atlas,
            glyphs,
            fonts,
            shaper: Shaper::default(),
            terms: TermCopies::default(),
            term_scratch: TermScratch::default(),
            slots: SlotTable::new(device),
            images: ImageLayer::new(gpu, format),
            shapes: Vec::new(),
            signatures: Vec::new(),
            dirty: Vec::new(),
            scale,
            font_size: None,
            metrics,
            clear: Rgba::rgb(0, 0, 0),
            inputs: Inputs::default(),
            quads: RowQuads::default(),
            scaled_styles: ScaledStyles::default(),
            skip_full: false,
            stats: FrameStats::default(),
            surface: FIRST_SURFACE,
            others: FxHashMap::default(),
        }
    }

    pub fn select_surface(&mut self, gpu: &Gpu, id: u64) {
        if id == self.surface {
            return;
        }
        let next = self.others.remove(&id).unwrap_or_else(|| Surface {
            slots: SlotTable::new(&gpu.device),
            shapes: Vec::new(),
            signatures: Vec::new(),
            dirty: Vec::new(),
            clear: self.clear,
            inputs: Inputs::default(),
        });
        let previous = Surface {
            slots: std::mem::replace(&mut self.slots, next.slots),
            shapes: std::mem::replace(&mut self.shapes, next.shapes),
            signatures: std::mem::replace(&mut self.signatures, next.signatures),
            dirty: std::mem::replace(&mut self.dirty, next.dirty),
            clear: std::mem::replace(&mut self.clear, next.clear),
            inputs: std::mem::replace(&mut self.inputs, next.inputs),
        };
        if self.surface != FIRST_SURFACE {
            self.others.insert(self.surface, previous);
        }
        self.surface = id;
    }

    pub fn drop_surface(&mut self, id: u64) {
        self.others.remove(&id);
        if self.surface == id {
            self.surface = FIRST_SURFACE;
            self.slots.layout(&[]);
        }
    }

    fn invalidate_pages(&mut self, pages: PageMask) {
        self.slots.invalidate_pages(pages);
        for surface in self.others.values_mut() {
            surface.slots.invalidate_pages(pages);
        }
    }

    fn displayed(&self) -> PageMask {
        self.others
            .values()
            .fold(self.slots.displayed(), |pages, surface| {
                pages.with(surface.slots.displayed())
            })
    }

    /// Workers with a waker request their own pass when ready.
    pub fn images_pending(&self) -> bool {
        self.images.pending()
    }

    /// A worker finishing an upload for any window can unblock this frame.
    pub fn images_queued(&self) -> bool {
        self.images.queued
    }

    pub fn set_image_waker(&mut self, wake: std::sync::Arc<dyn Fn(ned_display::ImageId) + Send + Sync>) {
        self.images.wake = Some(wake);
    }

    pub fn fonts_mut(&mut self) -> &mut FontBook {
        &mut self.fonts
    }

    pub fn image_textures(&self) -> usize {
        self.images.ready()
    }

    pub fn image_textures_making(&self) -> usize {
        self.images.making()
    }

    pub fn fonts(&self) -> &FontBook {
        &self.fonts
    }

    pub fn atlas_bytes(&self) -> u64 {
        self.atlas.bytes()
    }

    pub fn metrics(&self) -> CellMetrics {
        self.metrics
    }

    pub fn scale(&self) -> f32 {
        self.scale
    }

    /// Glyphs are keyed by size, so the old scale can age out without an atlas reset.
    pub fn set_scale(&mut self, scale: f32) {
        self.scale = scale;
        self.metrics = self.cell_metrics();
    }

    pub fn font_size(&self) -> Option<f32> {
        self.font_size
    }

    /// Screenshots must copy whole terminals so windows still receive all incremental updates.
    pub fn read_terminals_beside_windows(&mut self) {
        self.terms = TermCopies::beside_windows();
    }

    pub fn set_font_size(&mut self, size_pt: Option<f32>) {
        self.font_size = size_pt;
        self.metrics = self.cell_metrics();
    }

    /// Queue printable ASCII for [`Self::take_raster_jobs`] before the first frame at this size.
    pub fn prewarm_size(&mut self, size_pt: f32, scale: f32, opaque: bool) {
        let px = self.fonts.px_size_at(size_pt, scale);
        let tones = self.glyphs.prewarm_tones(self.clear);
        self.warm_ascii(px, scale, opaque, tones);
    }

    /// CoreText smooths glyphs per tone. Font startup only warms the first tone, so queue the rest
    /// before the UI thread needs them. Swash glyphs have no tones.
    pub fn prewarm_tones(&mut self) {
        let tones = self.glyphs.prewarm_tones(self.clear);
        if let Some(others) = tones.get(1..).filter(|others| !others.is_empty()) {
            let px = self.fonts.px_size(self.scale);
            self.warm_ascii(px, self.scale, self.opaque, others);
        }
    }

    fn warm_ascii(&mut self, px: f32, scale: f32, opaque: bool, tones: &[u8]) {
        let lcd = subpixel_text(&self.text, scale, opaque, self.dual_source);
        let keys = self.fonts.ascii_keys(px, lcd, self.text.subpixel_positioning);
        let toned = tones
            .iter()
            .flat_map(|&tone| keys.iter().map(move |&key| GlyphKey { tone, ..key }))
            .collect();
        self.glyphs.warm_on_worker(&self.fonts, toned);
    }

    fn cell_metrics(&self) -> CellMetrics {
        let size_pt = self.font_size.unwrap_or(self.fonts.config().size_pt);
        self.fonts
            .cell_metrics(self.fonts.px_size_at(size_pt, self.scale))
    }

    /// Return the old book so the caller can drop it off the UI thread.
    pub fn set_fonts(&mut self, gpu: &Gpu, mut fonts: FontBook) -> FontBook {
        // A new generation rejects outstanding rasters for faces from the old book.
        self.atlas.renew(&gpu.device);
        self.glyphs.sync(&self.atlas);
        let prewarmed = fonts.take_prewarmed();
        self.glyphs.set_portable(fonts.config().portable_glyphs);
        // ASCII pre-warmed with the other hinting is rasterized again on first use instead.
        if fonts.config().text.hinting == self.text.hinting {
            self.glyphs.warm(prewarmed);
        } else {
            self.glyphs.warm(Vec::new());
        }
        self.shaper = Shaper::default();
        let old = std::mem::replace(&mut self.fonts, fonts);
        self.metrics = self.cell_metrics();
        self.invalidate();
        old
    }

    pub fn into_fonts(self) -> FontBook {
        self.fonts
    }

    pub fn text(&self) -> TextRendering {
        self.text
    }

    /// Hinting changes the bitmaps. Gamma, contrast and subpixel order only affect shader globals.
    pub fn set_text(&mut self, text: TextRendering) {
        if text.hinting != self.text.hinting {
            self.glyphs.set_hinting(text.hinting);
            self.atlas.reset();
            self.glyphs.sync(&self.atlas);
        }
        self.text = text;
    }

    /// LCD subpixel text requires an opaque target.
    pub fn set_opaque(&mut self, opaque: bool) {
        self.opaque = opaque;
    }

    fn lcd(&self) -> bool {
        subpixel_text(&self.text, self.scale, self.opaque, self.dual_source)
    }

    /// The colour cleared to when there is no frame to draw (the theme's background from `EarlyConfig`).
    pub fn set_background(&mut self, clear: Rgba) {
        self.clear = clear;
    }

    pub fn invalidate(&mut self) {
        self.slots.invalidate();
        for surface in self.others.values_mut() {
            surface.slots.invalidate();
        }
    }

    /// Leave cells blank until the worker returns their rasters. Offscreen rendering defaults to inline.
    pub fn defer_color_glyphs(&mut self, defer: bool) {
        self.glyphs.defer_color(defer);
    }

    pub fn take_raster_jobs(&mut self) -> Vec<RasterJob> {
        self.glyphs.take_jobs()
    }

    pub fn add_rasters(&mut self, gpu: &Gpu, done: Vec<RasterDone>) {
        let mut landed = false;
        for glyph in done {
            let displayed = self.displayed();
            landed |= self.glyphs.arrived((&mut self.atlas, gpu), glyph, displayed);
        }
        if landed {
            let pages = PageMask::WAITING.with(self.glyphs.take_evicted());
            self.invalidate_pages(pages);
        }
    }

    /// Terminal extraction consumes changes. For multiple windows, refresh one [`TermCopies`] per
    /// frame and share it through [`Self::prepare_with`]. `None` draws only the background.
    pub fn prepare(
        &mut self,
        gpu: &Gpu,
        target: (u32, u32),
        frame: Option<&FrameSnap>,
        styles: &StyleTable,
    ) -> FrameStats {
        let mut terms = std::mem::take(&mut self.terms);
        terms.refresh(frame, Instant::now());
        let stats = self.prepare_with(gpu, target, frame, styles, &terms);
        self.terms = terms;
        stats
    }

    pub fn prepare_with(
        &mut self,
        gpu: &Gpu,
        target: (u32, u32),
        frame: Option<&FrameSnap>,
        styles: &StyleTable,
        terms: &TermCopies,
    ) -> FrameStats {
        let _span = budget::span(SpanId::UiApply);
        let started = Instant::now();
        self.stats = FrameStats::default();
        // The frame's cells start inside the window. Its padding has negative frame coordinates.
        let origin = frame.map_or((0, 0), |f| f.origin(f64::from(self.scale())));
        let spinner = frame.and_then(|f| f.spinner).unwrap_or_default();
        self.write_globals(gpu, target, origin, spinner);
        let window = RectPx {
            x: -to_i32(origin.0),
            y: -to_i32(origin.1),
            w: target.0,
            h: target.1,
        };
        if let Some(frame) = frame {
            self.clear = frame.clear;
        }
        let Placed {
            slots: placements,
            images,
            own_floats,
        } = frame.map_or_else(
            || Placed {
                slots: Vec::new(),
                images: Vec::new(),
                own_floats: Vec::new(),
            },
            |f| placements(f, window, self.shapes.len()),
        );
        self.slots.set_own_floats(&own_floats);
        self.images.prepare(gpu, &images);
        let mut shapes = std::mem::take(&mut self.shapes);
        shapes.clear();
        shapes.extend(placements.iter().map(|p| self.shape_of(p)));
        self.stats.rows = u32::try_from(placements.len()).unwrap_or(u32::MAX);
        self.stats.relaid = self.slots.layout(&shapes);
        self.shapes = shapes;
        self.glyphs.sync(&self.atlas);
        self.skip_full = false;
        self.drawn_lcd = self.lcd();
        if self.drawn_lcd {
            self.pipelines.build_lcd(&gpu.device);
        }
        if !self.opaque {
            self.pipelines.build_backdrop(&gpu.device);
        }
        self.check_inputs(styles, frame.map(|f| f.clear));
        self.atlas.begin_frame();
        let mut signatures = std::mem::take(&mut self.signatures);
        let mut dirty = std::mem::take(&mut self.dirty);
        signatures.clear();
        dirty.clear();
        for (slot, placed) in placements.iter().enumerate() {
            let sig = self.signature(placed, terms);
            if !self.slots.is_current(slot, sig) {
                // Its old quads are never drawn again: their pages may give way to the new ones.
                self.slots.release(slot);
                dirty.push(slot);
            }
            signatures.push(sig);
        }
        if self
            .build_frame(gpu, (&placements, &signatures), styles, terms, Some(&dirty))
            .is_err()
        {
            // Discard the first attempt's quads and count only the retry in the row and upload statistics.
            self.atlas.reset();
            self.glyphs.sync(&self.atlas);
            self.slots.discard_staged();
            self.check_inputs(styles, frame.map(|f| f.clear));
            self.skip_full = true;
            self.stats.rebuilt = 0;
            self.stats.upload_bytes = 0;
            self.stats.dropped = 0;
            self.stats.atlas_resets += 1;
            // With `skip_full` set, glyphs that still do not fit are skipped instead of failing.
            let _ = self.build_frame(gpu, (&placements, &signatures), styles, terms, None);
        }
        (self.signatures, self.dirty) = (signatures, dirty);
        self.stats.upload_bytes = self.slots.upload(&gpu.device);
        if self.bound_views != self.atlas.views() {
            self.bind_group = bind_group(&gpu.device, &self.pipelines, &self.globals, &self.atlas);
            self.bound_views = self.atlas.views();
        }
        self.stats.rasterized = self.glyphs.take_rasterized();
        self.stats.prepare = started.elapsed();
        self.stats
    }

    /// Submit the row uploads from [`Self::prepare`] before the encoded render pass.
    pub fn encode(&self, encoder: &mut wgpu::CommandEncoder, view: &wgpu::TextureView, opacity: f32) {
        self.encode_timed(encoder, view, opacity, None);
    }

    pub(crate) fn encode_timed(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        view: &wgpu::TextureView,
        opacity: f32,
        timestamps: Option<&wgpu::QuerySet>,
    ) {
        let clear = premultiplied(self.clear, opacity);
        // Overlapping window backgrounds and echo-area floats must retain the clear alpha.
        // Cards, glyphs and cursors stay opaque.
        let backdrop = self.pipelines.backdrop().filter(|_| clear.a < 1.0);
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("ned.frame"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(clear),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: timestamps.map(|query_set| wgpu::RenderPassTimestampWrites {
                query_set,
                beginning_of_pass_write_index: Some(0),
                end_of_pass_write_index: Some(1),
            }),
            occlusion_query_set: None,
            multiview_mask: None,
        });
        let bind_quads = |pass: &mut wgpu::RenderPass<'_>| {
            pass.set_pipeline(&self.pipelines.quad);
            pass.set_bind_group(0, &self.bind_group, &[]);
        };
        bind_quads(&mut pass);
        if backdrop.is_some() {
            let alpha = clear.a;
            pass.set_blend_constant(wgpu::Color {
                r: alpha,
                g: alpha,
                b: alpha,
                a: alpha,
            });
        }
        let backgrounds = |pass: &mut wgpu::RenderPass<'_>, layer: u16, instances: Range<u32>| match backdrop
            .filter(|_| layer <= DIVIDERS || self.slots.is_own_float(layer))
        {
            Some(backdrop) => {
                pass.set_pipeline(backdrop);
                pass.draw(0..4, instances);
                pass.set_pipeline(&self.pipelines.quad);
            }
            None => pass.draw(0..4, instances),
        };
        let lcd = self.pipelines.lcd().filter(|_| self.drawn_lcd);
        let glyphs = |pass: &mut wgpu::RenderPass<'_>, instances: Range<u32>| {
            if let Some(lcd) = lcd {
                // Both pipelines read the same instances and skip each other's quads. Draw LCD text first
                // so decorations and cursors land on top.
                pass.set_pipeline(lcd);
                pass.draw(0..4, instances.clone());
                pass.set_pipeline(&self.pipelines.quad);
            }
            pass.draw(0..4, instances);
        };
        self.slots.draw(&mut pass, backgrounds, glyphs, |pass, layer| {
            if self.images.draw(pass, layer) {
                bind_quads(pass);
            }
        });
    }

    #[cfg(test)]
    pub(crate) fn atlas_pages(&self) -> (usize, usize) {
        self.atlas.pages()
    }

    #[cfg(test)]
    pub(crate) fn built_lcd_pipeline(&self) -> bool {
        self.pipelines.lcd().is_some()
    }

    pub(crate) fn submit(&mut self, gpu: &Gpu, encoder: wgpu::CommandEncoder) {
        let uploads = self.slots.take_uploads();
        gpu.queue.submit(uploads.into_iter().chain([encoder.finish()]));
    }

    fn write_globals(&mut self, gpu: &Gpu, target: (u32, u32), origin: (u32, u32), spinner: u8) {
        let mut globals = Globals::new(target, origin, &self.text);
        globals.spinner = u32::from(spinner);
        if globals != self.written {
            self.written = globals;
            gpu.queue
                .write_buffer(&self.globals, 0, bytemuck::bytes_of(&globals));
        }
    }

    fn check_inputs(&mut self, styles: &StyleTable, clear: Option<Rgba>) {
        let inputs = Inputs {
            styles: styles.epoch,
            clear,
            atlas: self.atlas.generation(),
            fonts: self.fonts.generation(),
            px: self.metrics.px,
            lcd: self.lcd(),
            subpixel_positioning: self.text.subpixel_positioning,
            translucent: !self.opaque,
        };
        if inputs != self.inputs {
            self.inputs = inputs;
            self.slots.invalidate();
        }
    }

    /// Allow one background per four cells and two glyphs per cell for marks or underlines,
    /// plus room for gutters and cursors. Rows that overflow get a larger slot.
    fn shape_of(&self, p: &Placement<'_>) -> SlotShape {
        let layer = p.layer;
        match p.content {
            // Card fill and four edges, plus the pane fill and divider.
            Content::FloatFrame(_) => SlotShape { bg: 7, fg: 1, layer },
            Content::Dividers(rects, _) => {
                let count = u32::try_from(rects.len()).unwrap_or(u32::MAX);
                SlotShape {
                    bg: count,
                    fg: 0,
                    layer,
                }
            }
            Content::Row(_) | Content::Term { .. } => {
                let (left, right) = p.body.map_or((p.x, p.right), |b| b.view);
                let width = u32::try_from(right - left).unwrap_or(0);
                let cell_w = metrics_of(&self.fonts, &self.metrics, p).cell_w;
                let cols = width.div_ceil(u32::from(cell_w.max(1)));
                SlotShape {
                    bg: cols / 4 + 8,
                    fg: 2 * cols + 24,
                    layer,
                }
            }
        }
    }

    fn signature(&self, p: &Placement<'_>, terms: &TermCopies) -> u64 {
        let content = match p.content {
            Content::Row(row) => row.hash,
            Content::Term {
                term,
                y,
                cell,
                selected,
            } => terms.grid(&term.term).map_or(0, |grid| {
                let drawn = metrics_of(&self.fonts, &self.metrics, p);
                let y = grid.row_index(term, y);
                grid.signature(&term_place(p, term, y, cell, selected, &drawn, self.clear))
            }),
            Content::FloatFrame(float) => float_frame_hash(float),
            Content::Dividers(rects, style) => dividers_hash(rects, style),
        };
        p.signature(content)
    }

    fn build_frame(
        &mut self,
        gpu: &Gpu,
        frame: (&[Placement<'_>], &[u64]),
        styles: &StyleTable,
        terms: &TermCopies,
        dirty: Option<&[usize]>,
    ) -> Result<(), AtlasFull> {
        match dirty {
            Some(dirty) => self.build_rows(gpu, frame, styles, terms, dirty.iter().copied())?,
            None => self.build_rows(gpu, frame, styles, terms, 0..frame.0.len())?,
        }
        // Replanning a layer invalidates rows already written in that layer.
        while self.slots.take_replanned() {
            self.stats.relaid = true;
            self.build_rows(gpu, frame, styles, terms, 0..frame.0.len())?;
        }
        Ok(())
    }

    fn build_rows(
        &mut self,
        gpu: &Gpu,
        (placements, signatures): (&[Placement<'_>], &[u64]),
        styles: &StyleTable,
        terms: &TermCopies,
        which: impl Iterator<Item = usize>,
    ) -> Result<(), AtlasFull> {
        let default_bg = styles.default_style().bg.unwrap_or(self.clear);
        let lcd = self.lcd();
        let translucent = !self.opaque;
        // Other windows still need these pages when they reuse their cached rows.
        let others_displayed = self.others.values().fold(PageMask::NONE, |pages, surface| {
            pages.with(surface.slots.displayed())
        });
        for slot in which {
            let (placed, sig) = (&placements[slot], signatures[slot]);
            if self.slots.is_current(slot, sig) {
                continue;
            }
            self.quads.clear();
            let Renderer {
                atlas,
                glyphs,
                fonts,
                shaper,
                term_scratch,
                quads,
                stats,
                metrics,
                clear,
                skip_full,
                slots,
                scaled_styles,
                text,
                ..
            } = self;
            let drawn = metrics_of(fonts, metrics, placed);
            let styles = match placed.body.and_then(|b| b.text_scale) {
                Some(scale) => scaled_styles.of(styles, scale),
                None => styles,
            };
            let mut painter = Painter {
                gpu,
                atlas,
                glyphs,
                fonts,
                shaper,
                metrics: drawn,
                size_px: metrics.px,
                grid: grid_of(placed, &drawn),
                quads,
                displayed: slots.displayed().with(others_displayed),
                stats,
                skip_full: *skip_full,
                lcd,
                subpixel_positioning: text.subpixel_positioning,
                translucent,
            };
            match placed.content {
                Content::Term {
                    term,
                    y,
                    cell,
                    selected,
                } => {
                    if let Some(grid) = terms.grid(&term.term) {
                        let y = grid.row_index(term, y);
                        let place = term_place(placed, term, y, cell, selected, &drawn, *clear);
                        let edges = placed.body_rect().filter(|_| !term.preview);
                        grid.paint(&mut painter, &place, styles, term_scratch, edges)?;
                    }
                }
                content => paint(&mut painter, placed, content, styles, default_bg)?,
            }
            self.quads.clip(placed.clip);
            self.atlas.touch(self.quads.pages);
            // Retire readers of the old page before registering its new contents.
            let evicted = self.glyphs.take_evicted();
            if evicted != PageMask::NONE {
                self.invalidate_pages(evicted);
            }
            let quads = (self.quads.bg.as_slice(), self.quads.fg.as_slice());
            self.slots.write(slot, sig, quads, self.quads.pages);
            self.stats.rebuilt += 1;
        }
        Ok(())
    }
}

/// Scaled cells must match the core's layout in `MetricsTable::scaled`.
fn metrics_of(fonts: &FontBook, metrics: &CellMetrics, p: &Placement<'_>) -> CellMetrics {
    match p.body.and_then(|b| b.text_scale) {
        Some(pct) => fonts.cell_metrics(class_px(metrics.px, pct)),
        None => *metrics,
    }
}

fn grid_of(p: &Placement<'_>, metrics: &CellMetrics) -> Advance {
    p.body
        .map_or_else(|| Advance::of(metrics.advance, metrics.cell_w), |body| body.grid)
}

/// Use the same size classes as the core, expressed as percentages of the frame's font size.
#[derive(Default)]
struct ScaledStyles {
    key: Option<(u64, usize, u16)>,
    table: StyleTable,
}

impl ScaledStyles {
    fn of(&mut self, styles: &StyleTable, scale: u16) -> &StyleTable {
        let key = (styles.epoch, styles.styles.len(), scale);
        if self.key != Some(key) {
            let scaled = |style: &Style| Style {
                size_pct: scaled_class(scale, style.size_pct.max(1)),
                ..*style
            };
            self.table = StyleTable {
                epoch: styles.epoch,
                styles: styles.styles.iter().map(scaled).collect(),
                pill_gap: styles.pill_gap,
            };
            self.key = Some(key);
        }
        &self.table
    }
}

fn term_place<'f>(
    p: &Placement<'f>,
    term: &'f TermView,
    y: u16,
    cell: (u16, u16),
    selected: bool,
    metrics: &CellMetrics,
    clear: Rgba,
) -> TermRowPlace<'f> {
    TermRowPlace {
        y,
        cols: term.cols,
        rows: term.rows,
        origin: (p.x, p.y),
        cell,
        grid: grid_of(p, metrics),
        baseline: metrics.baseline,
        state: term.state,
        selected,
        overlay: &term.overlay,
        clear,
    }
}

fn paint(
    painter: &mut Painter<'_>,
    p: &Placement<'_>,
    content: Content<'_>,
    styles: &StyleTable,
    default_bg: Rgba,
) -> Result<(), AtlasFull> {
    match content {
        Content::Row(row) => {
            let height = u32::from(row.height);
            let baseline = p.y + i32::from(row.baseline);
            if let Some(body) = p.body {
                if let Some(bg) = row.band.and_then(|id| styles.get(id).bg) {
                    // Extend the line background under the gutter, fringes and margins.
                    for (left, right) in [(body.view.0, p.x), (p.right, body.view.1)] {
                        if left < right {
                            let width = width_between(left, right);
                            painter.quads.bg.push(Quad::rect(left, p.y, width, height, bg));
                        }
                    }
                }
                if let (Some(gutter), Some(number)) = (body.gutter, &row.gutter) {
                    let style = styles.get(number.style);
                    if let Some(bg) = style.bg {
                        painter.quads.bg.push(Quad::rect(
                            gutter.0,
                            p.y,
                            width_between(gutter.0, gutter.1),
                            height,
                            bg,
                        ));
                    }
                    painter.gutter(gutter, number, styles, (p.y, height, baseline))?;
                }
                // The deletion wedge needs the full VCS column width even in the right fringe.
                for (side, (mark, fringe)) in row.fringe.iter().zip(body.fringes).enumerate() {
                    if let Some(mark) = mark {
                        let at = match (side, mark.bitmap) {
                            (0, FringeBitmap::Vcs(_)) => body.vcs,
                            (_, FringeBitmap::Vcs(VcsKind::Deleted)) => {
                                centred(fringe, body.vcs.1 - body.vcs.0)
                            }
                            (_, FringeBitmap::Vcs(_)) => centred(fringe, i32::from(body.bar)),
                            _ => fringe,
                        };
                        painter.fringe(mark, at, (p.y, height, body.bar), styles)?;
                    }
                }
                if let Some(margin) = &row.margin {
                    let at = (body.view.0, p.y, height, baseline);
                    painter.runs(row, margin, at, styles, default_bg)?;
                }
            }
            let place = RowBox {
                x: p.x,
                y: p.y,
                right: p.right,
            };
            painter.row(row, place, styles, default_bg, &p.cursors)
        }
        Content::FloatFrame(float) => {
            float_frame(painter, float, styles, default_bg);
            Ok(())
        }
        Content::Dividers(rects, style) => {
            let color = divider_color(styles, style, default_bg);
            for rect in rects {
                painter
                    .quads
                    .bg
                    .push(Quad::rect(rect.x, rect.y, rect.w, rect.h, color));
            }
            Ok(())
        }
        Content::Term { .. } => Ok(()),
    }
}

/// Draw the scrollbar thumb in the glyph pass so extended row backgrounds can't cover it.
fn float_frame(painter: &mut Painter<'_>, float: &FloatSnap, styles: &StyleTable, default_bg: Rgba) {
    let border = float.border.map(|(id, width)| (styles.get(id), u32::from(width)));
    let color = |style: &ned_display::Style| style.bg.unwrap_or(style.fg);
    painter.float_shape(&FloatShape {
        rect: float.rect,
        radius: float.radius,
        fill: if float.fill == StyleId::DEFAULT {
            default_bg
        } else {
            styles.get(float.fill).bg.unwrap_or(default_bg)
        },
        border: border.map(|(style, width)| (color(style), width)),
        shadow: float
            .shadow
            .map(|s| (color(styles.get(s.style)), s.blur_px, s.offset_px)),
        pane: float.pane.map(|(side, at)| {
            let content = float.content_box();
            let start = match side {
                PaneSide::Right => content.x,
                PaneSide::Below => content.y,
            };
            (side, start.saturating_add(to_i32(at)), default_bg)
        }),
    });
    if let Some((first, rows)) = float.scrollbar {
        let RectPx { x, w, .. } = float.rect;
        let width = border.map_or(0, |(_, width)| width);
        let content = float.content_box();
        let cell_h = u32::from(painter.metrics.cell_h);
        let bar = u32::from(painter.metrics.cell_w).div_ceil(4).max(1);
        let thumb_color = if float.bar == StyleId::DEFAULT {
            border.map_or(styles.default_style().fg, |(style, _)| style.fg)
        } else {
            color(styles.get(float.bar))
        };
        let left = x.saturating_add(to_i32(w.saturating_sub(width + bar)));
        let top = content.y.saturating_add(to_i32(u32::from(first) * cell_h));
        let height = (u32::from(rows) * cell_h).min(width_between(top, content.bottom()));
        painter
            .quads
            .fg
            .push(Quad::rect(left, top, bar, height, thumb_color));
    }
}

fn centred((left, right): (i32, i32), width: i32) -> (i32, i32) {
    let start = left + (right - left - width).max(0) / 2;
    (start, (start + width).min(right))
}

fn divider_color(styles: &StyleTable, style: StyleId, default_bg: Rgba) -> Rgba {
    if style != StyleId::DEFAULT {
        let style = styles.get(style);
        return style.bg.unwrap_or(style.fg);
    }
    let fg = styles.default_style().fg;
    let mix = |b: u8, f: u8| ((u16::from(b) * 4 + u16::from(f)) / 5) as u8;
    Rgba::rgb(
        mix(default_bg.r, fg.r),
        mix(default_bg.g, fg.g),
        mix(default_bg.b, fg.b),
    )
}

fn bind_group(
    device: &wgpu::Device,
    pipelines: &Pipelines,
    globals: &wgpu::Buffer,
    atlas: &Atlas,
) -> wgpu::BindGroup {
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("ned.quad.bind"),
        layout: &pipelines.layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: globals.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::TextureView(atlas.mask_view()),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: wgpu::BindingResource::TextureView(atlas.rgba_view()),
            },
        ],
    })
}

fn premultiplied(c: Rgba, opacity: f32) -> wgpu::Color {
    let alpha = f64::from(opacity.clamp(0.0, 1.0)) * f64::from(c.a) / 255.0;
    let channel = |v: u8| f64::from(v) / 255.0 * alpha;
    wgpu::Color {
        r: channel(c.r),
        g: channel(c.g),
        b: channel(c.b),
        a: alpha,
    }
}
