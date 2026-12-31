// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Only a miss in the glyph or sprite cache can trigger a reset for lack of space.
//! Cache failed allocations as [`Cached::NoRoom`] until eviction or reset frees space.

use ned_display::{Antialiasing, Rgba, TextRendering};
use ned_platform::fonts::{
    self, FaceData, GlyphContent, GlyphImage, GlyphRasterizer, GlyphRequest, NativeRasterizer, RasterFont,
};
use rustc_hash::{FxHashMap, FxHashSet};
use swash::scale::image::Content as Pixels;
use swash::scale::outline::Outline;
use swash::scale::{Render, ScaleContext, Source, StrikeWith};
use swash::zeno::{Format, Mask, Origin, Scratch, Vector};
use swash::{CacheKey, FontRef, NormalizedCoord};

use crate::atlas::{Atlas, AtlasFull, PageMask, Plane};
use crate::font::book::{Face, FaceId, FontBook};
use crate::gpu::Gpu;
use crate::quad::{Quad, QuadKind};
use crate::sprite::{self, SpriteKey};

/// Rasterize each glyph at quarter-pixel horizontal offsets, as in Zed's GPUI.
pub(crate) const VARIANTS: u8 = 4;

/// Shifting the outline right samples left of centre, where an RGB panel has red.
/// Zeno's `Format::Subpixel` reverses these offsets. The shader swaps channels for BGR.
const LCD_OFFSETS: [f32; 3] = [0.3, 0.0, -0.3];

/// LCD needs dual-source blending and an opaque target because one alpha can't represent
/// three coverages. At 2× scale the subpixels are too small to matter.
pub(crate) fn subpixel_text(text: &TextRendering, scale: f32, opaque: bool, dual_source: bool) -> bool {
    text.antialiasing == Antialiasing::Subpixel && dual_source && opaque && scale < 2.0
}

const OUTLINES: usize = 512;

const FACES: usize = 256;

/// A glyph's outline by face id, glyph and size in 1/64 pixels.
type OutlineKey = (u64, u16, u32);

pub struct SwashRasterizer {
    context: ScaleContext,
    hinting: bool,
    /// File offset and swash cache key for each face.
    faces: FxHashMap<u64, (u32, CacheKey)>,
    /// Subpixel variants share one scaled, hinted outline when the variation coordinates match.
    outlines: FxHashMap<OutlineKey, (Vec<NormalizedCoord>, Outline)>,
    spare: Vec<(Vec<NormalizedCoord>, Outline)>,
    scratch: Scratch,
}

impl SwashRasterizer {
    pub fn new(hinting: bool) -> SwashRasterizer {
        SwashRasterizer {
            context: ScaleContext::new(),
            hinting,
            faces: FxHashMap::default(),
            outlines: FxHashMap::default(),
            spare: Vec::new(),
            scratch: Scratch::new(),
        }
    }

    fn forget_outlines(&mut self) {
        self.spare.extend(self.outlines.drain().map(|(_, kept)| kept));
    }

    fn font_ref<'a>(&mut self, font: &RasterFont<'a>) -> Option<FontRef<'a>> {
        let data = font.data.as_ref();
        let (offset, key) = match self.faces.get(&font.id) {
            Some(known) => *known,
            None => {
                let parsed = FontRef::from_index(data, usize::try_from(font.index).ok()?)?;
                if self.faces.len() >= FACES {
                    self.faces.clear();
                }
                self.faces.insert(font.id, (parsed.offset, parsed.key));
                (parsed.offset, parsed.key)
            }
        };
        Some(FontRef { data, offset, key })
    }
}

impl Default for SwashRasterizer {
    fn default() -> Self {
        Self::new(true)
    }
}

impl std::fmt::Debug for SwashRasterizer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SwashRasterizer")
            .field("hinting", &self.hinting)
            .finish_non_exhaustive()
    }
}

/// Pinned test fonts use swash on every platform to keep PNG goldens portable.
#[derive(Debug)]
#[allow(
    clippy::large_enum_variant,
    reason = "the platform's variant has no values where it has no rasterizer; one per cache, made once"
)]
pub enum Rasterizer {
    Swash(SwashRasterizer),
    Native(NativeRasterizer),
}

impl Rasterizer {
    /// CoreText records the hinting setting without hinting outlines.
    pub fn new(hinting: bool, portable: bool) -> Rasterizer {
        match fonts::native_rasterizer(hinting).filter(|_| !portable) {
            Some(native) => Rasterizer::Native(native),
            None => Rasterizer::Swash(SwashRasterizer::new(hinting)),
        }
    }
}

impl GlyphRasterizer for Rasterizer {
    fn hinting(&self) -> bool {
        match self {
            Rasterizer::Swash(swash) => swash.hinting(),
            Rasterizer::Native(native) => native.hinting(),
        }
    }

    fn set_hinting(&mut self, hinting: bool) {
        match self {
            Rasterizer::Swash(swash) => swash.set_hinting(hinting),
            Rasterizer::Native(native) => native.set_hinting(hinting),
        }
    }

    fn tones(&self) -> bool {
        match self {
            Rasterizer::Swash(swash) => swash.tones(),
            Rasterizer::Native(native) => native.tones(),
        }
    }

    fn rasterize(&mut self, font: &RasterFont<'_>, glyph: &GlyphRequest) -> Option<GlyphImage> {
        match self {
            Rasterizer::Swash(swash) => swash.rasterize(font, glyph),
            Rasterizer::Native(native) => native.rasterize(font, glyph),
        }
    }
}

impl GlyphRasterizer for SwashRasterizer {
    fn hinting(&self) -> bool {
        self.hinting
    }

    fn set_hinting(&mut self, hinting: bool) {
        if self.hinting != hinting {
            self.forget_outlines();
        }
        self.hinting = hinting;
    }

    fn rasterize(&mut self, font: &RasterFont<'_>, glyph: &GlyphRequest) -> Option<GlyphImage> {
        let coords = font.coords;
        let id = (font.id, glyph.glyph, GlyphKey::size_of(glyph.px));
        if let Some((at, outline)) = self.outlines.get(&id)
            && at.as_slice() == coords
        {
            return outline_glyph(outline, glyph, &mut self.scratch);
        }
        let swash_font = self.font_ref(font)?;
        let mut scaler = self
            .context
            .builder(swash_font)
            .size(glyph.px)
            .hint(self.hinting)
            .normalized_coords(coords)
            .build();
        // With no colour sources, swash's Render would draw the same outline as a mask.
        if !scaler.has_color_outlines() && !scaler.has_color_bitmaps() {
            let (mut at, mut outline) = self.spare.pop().unwrap_or_else(|| (Vec::new(), Outline::new()));
            if !scaler.scale_outline_into(glyph.glyph, &mut outline) {
                self.spare.push((at, outline));
                return None;
            }
            let image = outline_glyph(&outline, glyph, &mut self.scratch);
            // Only a scaled outline is kept, so a glyph without one leaves a full cache as it is.
            if self.outlines.len() >= OUTLINES {
                self.forget_outlines();
            }
            at.clear();
            at.extend_from_slice(coords);
            self.outlines.insert(id, (at, outline));
            return image;
        }
        let image = Render::new(&[
            Source::ColorOutline(0),
            Source::ColorBitmap(StrikeWith::BestFit),
            Source::Outline,
        ])
        .format(mask_format(glyph))
        .offset(Vector::new(glyph.x_offset, 0.0))
        .render(&mut scaler, glyph.glyph)?;
        if image.placement.width == 0 || image.placement.height == 0 {
            return None;
        }
        let content = match image.content {
            Pixels::Mask => GlyphContent::Mask,
            Pixels::SubpixelMask => GlyphContent::Lcd,
            Pixels::Color => GlyphContent::Color,
        };
        let mut data = image.data;
        if content == GlyphContent::Color {
            premultiply(&mut data);
        }
        Some(GlyphImage {
            content,
            width: image.placement.width,
            height: image.placement.height,
            left: image.placement.left,
            top: image.placement.top,
            data,
        })
    }
}

fn outline_glyph(outline: &Outline, glyph: &GlyphRequest, scratch: &mut Scratch) -> Option<GlyphImage> {
    let offset = Vector::new(glyph.x_offset, 0.0);
    let mut data = Vec::new();
    // Sized first: zeno places a mask's top from its size.
    let placement = Mask::with_scratch(outline.path(), scratch)
        .format(mask_format(glyph))
        .origin(Origin::BottomLeft)
        .offset(offset)
        .render_offset(offset)
        .inspect(|format, w, h| data.resize(format.buffer_size(w, h), 0))
        .render_into(&mut data, None);
    if placement.width == 0 || placement.height == 0 {
        return None;
    }
    Some(GlyphImage {
        content: if glyph.lcd {
            GlyphContent::Lcd
        } else {
            GlyphContent::Mask
        },
        width: placement.width,
        height: placement.height,
        left: placement.left,
        top: placement.top,
        data,
    })
}

fn mask_format(glyph: &GlyphRequest) -> Format {
    if glyph.lcd {
        Format::CustomSubpixel(LCD_OFFSETS)
    } else {
        Format::Alpha
    }
}

/// swash returns colour glyphs with straight alpha; the shader blends premultiplied.
fn premultiply(rgba: &mut [u8]) {
    for px in rgba.as_chunks_mut::<4>().0 {
        let alpha = u32::from(px[3]);
        for channel in &mut px[..3] {
            *channel = ((u32::from(*channel) * alpha + 127) / 255) as u8;
        }
    }
}

pub(crate) fn prewarm_tone(tones: bool, background: Rgba) -> u8 {
    prewarm_tones(tones, background)[0]
}

/// Prewarm the main text tone first, then the tones used for comments, types and constants.
pub(crate) fn prewarm_tones(tones: bool, background: Rgba) -> &'static [u8] {
    if !tones {
        &[0]
    } else if fonts::tone_of([background.r, background.g, background.b]) < 2 {
        // Tone 2 matches the default theme's light grey text on a dark background.
        &[2, 1, 0]
    } else {
        &[0, 1]
    }
}

pub(crate) trait RasterizeKey {
    fn rasterize_key(&mut self, face: &Face, key: &GlyphKey) -> Option<GlyphImage>;
}

impl<R: GlyphRasterizer + ?Sized> RasterizeKey for R {
    fn rasterize_key(&mut self, face: &Face, key: &GlyphKey) -> Option<GlyphImage> {
        let data = face.data();
        let font = face.raster_font(data);
        self.rasterize(&font, &key.request())
    }
}

/// Everything that changes a glyph's bitmap but hinting, which changes all of them at once.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct GlyphKey {
    pub face: FaceId,
    pub glyph: u16,
    /// The size in 1/64 pixels.
    pub size: u32,
    /// How far right of its whole pixel the pen is, in [`VARIANTS`]ths of a pixel.
    pub variant: u8,
    pub lcd: bool,
    /// Zero for rasterizers without tone-dependent smoothing.
    pub tone: u8,
}

impl GlyphKey {
    pub fn new(face: FaceId, glyph: u16, size: u32) -> GlyphKey {
        GlyphKey {
            face,
            glyph,
            size,
            variant: 0,
            lcd: false,
            tone: 0,
        }
    }

    pub fn size_of(px: f32) -> u32 {
        (px * 64.0).round().clamp(0.0, u32::MAX as f32) as u32
    }

    pub fn px(&self) -> f32 {
        self.size as f32 / 64.0
    }

    pub fn request(&self) -> GlyphRequest {
        GlyphRequest {
            glyph: self.glyph,
            px: self.px(),
            x_offset: f32::from(self.variant) / f32::from(VARIANTS),
            lcd: self.lcd,
            tone: self.tone,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Cached {
    Placed(AtlasGlyph),
    Blank,
    NoRoom,
    TooLarge,
    Pending,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AtlasGlyph {
    pub kind: QuadKind,
    pub page: u8,
    /// The same page as a set, for the row that draws it.
    pub pages: PageMask,
    pub uv: [u16; 4],
    /// The bitmap's left edge right of the pen position.
    pub left: i16,
    /// The bitmap's top edge above the baseline.
    pub top: i16,
}

impl AtlasGlyph {
    pub fn quad(&self, x: i32, baseline: i32, color: Rgba) -> Quad {
        let color = if self.kind == QuadKind::Color {
            Rgba::rgb(0xff, 0xff, 0xff)
        } else {
            color
        };
        let left = x.saturating_add(i32::from(self.left));
        let top = baseline.saturating_sub(i32::from(self.top));
        Quad::glyph(left, top, self.uv, self.kind, self.page, color)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct RasterFace {
    pub data: FaceData,
    pub index: u32,
    pub id: u64,
    pub coords: Box<[NormalizedCoord]>,
}

#[derive(Debug)]
pub struct RasterJob {
    key: GlyphKey,
    face: RasterFace,
    hinting: bool,
    /// Reject older generations because a new font book can reuse the same keys for different faces.
    generation: u64,
    /// Rasterized ahead ([`GlyphCache::warm_on_worker`]): no row waits for it.
    ahead: bool,
    portable: bool,
}

impl RasterJob {
    /// Pass this to `Rasterizer::new` so the worker uses the same rasterizer as the cache.
    pub fn portable(&self) -> bool {
        self.portable
    }

    pub fn rasterize(self, with: &mut (impl GlyphRasterizer + ?Sized)) -> RasterDone {
        let font = RasterFont {
            data: &self.face.data,
            index: self.face.index,
            id: self.face.id,
            coords: &self.face.coords,
        };
        with.set_hinting(self.hinting);
        let raster = with.rasterize(&font, &self.key.request());
        RasterDone {
            key: self.key,
            raster,
            generation: self.generation,
            ahead: self.ahead,
        }
    }
}

#[derive(Debug)]
pub struct RasterDone {
    key: GlyphKey,
    raster: Option<GlyphImage>,
    generation: u64,
    ahead: bool,
}

/// Record pages once per ASCII run to avoid per-glyph bookkeeping.
struct AsciiTable {
    face: FaceId,
    size: u32,
    lcd: bool,
    tone: u8,
    glyphs: AsciiEntries,
    pages: PageMask,
}

/// The entries of an ASCII table: by subpixel variant, then by byte.
pub(crate) type AsciiEntries = [[Option<Cached>; 128]; VARIANTS as usize];

pub(crate) struct GlyphCache {
    entries: FxHashMap<GlyphKey, Cached>,
    sprites: FxHashMap<SpriteKey, Cached>,
    ascii: Vec<AsciiTable>,
    rasterizer: Rasterizer,
    portable: bool,
    generation: u64,
    rasterized: u32,
    defer_color: bool,
    jobs: Vec<RasterJob>,
    warming: FxHashSet<GlyphKey>,
    warm: FxHashMap<GlyphKey, Option<GlyphImage>>,
    evicted: PageMask,
}

impl GlyphCache {
    pub fn new(hinting: bool, portable: bool) -> GlyphCache {
        GlyphCache {
            entries: FxHashMap::default(),
            sprites: FxHashMap::default(),
            ascii: Vec::new(),
            rasterizer: Rasterizer::new(hinting, portable),
            portable,
            generation: 0,
            rasterized: 0,
            defer_color: false,
            jobs: Vec::new(),
            warming: FxHashSet::default(),
            warm: FxHashMap::default(),
            evicted: PageMask::NONE,
        }
    }

    pub fn defer_color(&mut self, defer: bool) {
        self.defer_color = defer;
    }

    /// The renderer must also reset the atlas and sync the cache.
    pub fn set_hinting(&mut self, hinting: bool) {
        self.rasterizer.set_hinting(hinting);
        self.warm.clear();
    }

    pub fn set_portable(&mut self, portable: bool) {
        if portable != self.portable {
            self.rasterizer = Rasterizer::new(self.rasterizer.hinting(), portable);
            self.portable = portable;
            self.warm.clear();
        }
    }

    pub fn tones(&self) -> bool {
        self.rasterizer.tones()
    }

    pub fn tone(&self, color: Rgba) -> u8 {
        if self.tones() {
            fonts::tone_of([color.r, color.g, color.b])
        } else {
            0
        }
    }

    pub fn prewarm_tones(&self, background: Rgba) -> &'static [u8] {
        prewarm_tones(self.tones(), background)
    }

    pub fn warm(&mut self, rasters: Vec<(GlyphKey, Option<GlyphImage>)>) {
        self.warm = rasters.into_iter().collect();
    }

    /// A glyph drawn before its worker result arrives is rasterized inline.
    pub fn warm_on_worker(&mut self, book: &FontBook, keys: Vec<GlyphKey>) {
        for key in keys {
            if self.entries.contains_key(&key) || self.warm.contains_key(&key) || !self.warming.insert(key) {
                continue;
            }
            self.jobs.push(RasterJob {
                key,
                face: book.face(key.face).raster_face(),
                hinting: self.rasterizer.hinting(),
                generation: self.generation,
                ahead: true,
                portable: self.portable,
            });
        }
    }

    /// Prewarmed rasters survive a reset because they have no atlas coordinates.
    pub fn sync(&mut self, atlas: &Atlas) {
        if self.generation != atlas.generation() {
            self.jobs.clear();
            self.warming.clear();
            self.entries.clear();
            self.sprites.clear();
            self.ascii.clear();
            self.evicted = PageMask::NONE;
            self.generation = atlas.generation();
        }
    }

    pub fn take_evicted(&mut self) -> PageMask {
        std::mem::take(&mut self.evicted)
    }

    pub fn take_rasterized(&mut self) -> u32 {
        std::mem::take(&mut self.rasterized)
    }

    pub fn take_jobs(&mut self) -> Vec<RasterJob> {
        std::mem::take(&mut self.jobs)
    }

    /// The table index stays valid until the atlas resets.
    pub fn ascii_table(&mut self, face: FaceId, size: u32, lcd: bool, tone: u8) -> usize {
        let found = self
            .ascii
            .iter()
            .position(|t| t.face == face && t.size == size && t.lcd == lcd && t.tone == tone);
        match found {
            Some(table) => table,
            None => {
                self.ascii.push(AsciiTable {
                    face,
                    size,
                    lcd,
                    tone,
                    glyphs: [[None; 128]; VARIANTS as usize],
                    pages: PageMask::NONE,
                });
                self.ascii.len() - 1
            }
        }
    }

    pub fn ascii_cached(&self, table: usize, variant: u8, byte: u8) -> Option<Cached> {
        self.ascii
            .get(table)
            .and_then(|t| t.glyphs[usize::from(variant)][usize::from(byte & 0x7f)])
    }

    pub fn ascii_entries(&self, table: usize) -> Option<&AsciiEntries> {
        self.ascii.get(table).map(|t| &t.glyphs)
    }

    /// Every page the glyphs of table `table` were placed on (a superset after an eviction).
    pub fn ascii_pages(&self, table: usize) -> PageMask {
        self.ascii.get(table).map_or(PageMask::NONE, |t| t.pages)
    }

    pub fn ascii_fill(
        &mut self,
        target: (&mut Atlas, &Gpu),
        book: &FontBook,
        (table, byte): (usize, u8),
        key: GlyphKey,
        in_use: PageMask,
    ) -> Result<Cached, AtlasFull> {
        let found = self.get(target, book, key, in_use);
        if !matches!(found, Ok(Cached::Pending))
            && let Some(t) = self.ascii.get_mut(table)
        {
            if let Ok(Cached::Placed(glyph)) = found {
                t.pages = t.pages.with(glyph.pages);
            }
            t.glyphs[usize::from(key.variant)][usize::from(byte & 0x7f)] =
                Some(found.unwrap_or(Cached::NoRoom));
        }
        found
    }

    pub fn get(
        &mut self,
        (atlas, gpu): (&mut Atlas, &Gpu),
        book: &FontBook,
        key: GlyphKey,
        in_use: PageMask,
    ) -> Result<Cached, AtlasFull> {
        if let Some(cached) = self.entries.get(&key) {
            return Ok(*cached);
        }
        let face = book.face(key.face);
        if self.defer_color && face.color {
            self.jobs.push(RasterJob {
                key,
                face: face.raster_face(),
                hinting: self.rasterizer.hinting(),
                generation: self.generation,
                ahead: false,
                portable: self.portable,
            });
            self.entries.insert(key, Cached::Pending);
            return Ok(Cached::Pending);
        }
        let raster = match self.warm.remove(&key) {
            Some(raster) => raster,
            None => {
                self.rasterized += 1;
                self.rasterizer.rasterize_key(face, &key)
            }
        };
        let placed = self.upload((atlas, gpu), key, raster.as_ref(), in_use);
        if placed.is_err() {
            self.entries.insert(key, Cached::NoRoom);
        }
        placed
    }

    pub fn sprite(
        &mut self,
        (atlas, gpu): (&mut Atlas, &Gpu),
        key: SpriteKey,
        in_use: PageMask,
    ) -> Result<Cached, AtlasFull> {
        if let Some(cached) = self.sprites.get(&key) {
            return Ok(*cached);
        }
        let raster = sprite::rasterize(key);
        self.rasterized += 1;
        let cached = match raster {
            Some(glyph) => self.place((atlas, gpu), &glyph, QuadKind::Mask, in_use),
            None => Ok(Cached::Blank),
        };
        self.sprites.insert(key, cached.unwrap_or(Cached::NoRoom));
        cached
    }

    /// The caller must record [`Cached::NoRoom`] on [`AtlasFull`].
    pub fn upload(
        &mut self,
        target: (&mut Atlas, &Gpu),
        key: GlyphKey,
        raster: Option<&GlyphImage>,
        in_use: PageMask,
    ) -> Result<Cached, AtlasFull> {
        let cached = match raster {
            Some(glyph) => self.place(target, glyph, QuadKind::Text, in_use)?,
            None => Cached::Blank,
        };
        self.entries.insert(key, cached);
        Ok(cached)
    }

    /// Returns true when a wait ends, even if the atlas had no room.
    pub fn arrived(&mut self, target: (&mut Atlas, &Gpu), done: RasterDone, in_use: PageMask) -> bool {
        if done.generation != self.generation {
            return false;
        }
        if done.ahead {
            self.warming.remove(&done.key);
            if !self.entries.contains_key(&done.key) {
                self.warm.insert(done.key, done.raster);
            }
            return false;
        }
        if self.entries.get(&done.key) != Some(&Cached::Pending) {
            return false;
        }
        if self
            .upload(target, done.key, done.raster.as_ref(), in_use)
            .is_err()
        {
            self.entries.insert(done.key, Cached::NoRoom);
        }
        true
    }

    /// `gray` selects coverage correction for text only. Sprites use uncorrected masks.
    fn place(
        &mut self,
        (atlas, gpu): (&mut Atlas, &Gpu),
        glyph: &GlyphImage,
        gray: QuadKind,
        in_use: PageMask,
    ) -> Result<Cached, AtlasFull> {
        let (plane, kind) = match glyph.content {
            GlyphContent::Mask => (Plane::Mask, gray),
            GlyphContent::Lcd => (Plane::Rgba, QuadKind::Lcd),
            GlyphContent::Color => (Plane::Rgba, QuadKind::Color),
        };
        let size = (glyph.width, glyph.height);
        if !atlas.fits(plane, size) {
            return Ok(Cached::TooLarge);
        }
        let placed = atlas.insert(gpu, plane, size, &glyph.data, in_use);
        // Even a failed insertion can evict a page. Invalidate its entries before returning the error.
        let evicted = atlas.take_evicted();
        if evicted != PageMask::NONE {
            self.forget_pages(evicted);
        }
        let placed = placed?;
        Ok(Cached::Placed(AtlasGlyph {
            kind,
            page: placed.page,
            pages: PageMask::of(plane, placed.page),
            uv: placed.uv,
            left: clamp_i16(glyph.left),
            top: clamp_i16(glyph.top),
        }))
    }

    fn forget_pages(&mut self, pages: PageMask) {
        self.evicted = self.evicted.with(pages);
        let stale = |cached: &Cached| match cached {
            Cached::Placed(glyph) => glyph.pages.meets(pages),
            Cached::NoRoom => true,
            Cached::Blank | Cached::TooLarge | Cached::Pending => false,
        };
        self.entries.retain(|_, cached| !stale(cached));
        self.sprites.retain(|_, cached| !stale(cached));
        for entry in self.ascii.iter_mut().flat_map(|t| t.glyphs.as_flattened_mut()) {
            if entry.as_ref().is_some_and(stale) {
                *entry = None;
            }
        }
    }
}

fn clamp_i16(v: i32) -> i16 {
    i16::try_from(v).unwrap_or(if v < 0 { i16::MIN } else { i16::MAX })
}

const _: () = {
    const fn send<T: Send>() {}
    send::<RasterJob>();
    send::<RasterDone>();
    send::<SwashRasterizer>();
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::font::FontStyle;
    use crate::testing;

    fn key_of(book: &FontBook, c: char) -> GlyphKey {
        let face = book.primary(FontStyle::Regular);
        GlyphKey::new(face, book.face(face).glyph(c), GlyphKey::size_of(14.0))
    }

    #[test]
    fn a_glyphs_variants_drawn_from_its_kept_outline_are_swashs_own() {
        let book = testing::fonts();
        let face = book.face(book.primary(FontStyle::Regular));
        let mut rasterizer = SwashRasterizer::new(true);
        for lcd in [false, true] {
            for variant in 0..VARIANTS {
                let key = GlyphKey {
                    variant,
                    lcd,
                    ..key_of(&book, 'g')
                };
                let ours = rasterizer
                    .rasterize_key(face, &key)
                    .expect("the glyph has pixels");
                let mut context = ScaleContext::new();
                let mut scaler = context
                    .builder(face.font())
                    .size(key.px())
                    .hint(true)
                    .normalized_coords(face.coords())
                    .build();
                let swash = Render::new(&[Source::Outline])
                    .format(mask_format(&key.request()))
                    .offset(Vector::new(key.request().x_offset, 0.0))
                    .render(&mut scaler, key.glyph)
                    .expect("the glyph has pixels");
                let placement = swash.placement;
                assert_eq!(
                    (ours.left, ours.top, ours.width, ours.height),
                    (placement.left, placement.top, placement.width, placement.height),
                    "{key:?}"
                );
                assert!(ours.data == swash.data, "{key:?}");
            }
        }
        assert_eq!(
            rasterizer.outlines.len(),
            1,
            "one outline scaled for the eight masks"
        );
    }

    #[test]
    fn outlines_scaled_into_forgotten_buffers_are_drawn_as_fresh_ones() {
        let book = testing::fonts();
        let face = book.face(book.primary(FontStyle::Regular));
        let mut rasterizer = SwashRasterizer::new(true);
        let fresh = |key: &GlyphKey, hinting| {
            SwashRasterizer::new(hinting)
                .rasterize_key(face, key)
                .expect("the glyph has pixels")
        };
        // One extra size forces the cache to release its buffers for reuse.
        let keys: Vec<GlyphKey> = (0..=OUTLINES as u32)
            .map(|n| GlyphKey {
                size: GlyphKey::size_of(8.0) + n,
                ..key_of(&book, if n % 2 == 0 { 'g' } else { 'W' })
            })
            .collect();
        for key in &keys {
            rasterizer.rasterize_key(face, key);
        }
        assert_eq!(rasterizer.outlines.len(), 1, "the full cache was forgotten");
        assert_eq!(
            rasterizer.spare.len(),
            OUTLINES,
            "its buffers are kept for the next misses"
        );
        for key in keys.iter().rev().take(40) {
            let ours = rasterizer.rasterize_key(face, key).expect("the glyph has pixels");
            assert_eq!(ours, fresh(key, true), "{key:?} drawn from a reused buffer");
        }
        assert_eq!(
            rasterizer.spare.len(),
            OUTLINES - 39,
            "each miss took a spare buffer (the last key's outline is still kept)"
        );
        let held = rasterizer.outlines.len();
        rasterizer.set_hinting(false);
        assert!(
            rasterizer.outlines.is_empty(),
            "hinting forgets the hinted outlines"
        );
        assert!(rasterizer.spare.len() >= held);
        let key = keys[3];
        assert_eq!(
            rasterizer.rasterize_key(face, &key).expect("pixels"),
            fresh(&key, false),
            "scaled again unhinted"
        );
    }

    #[test]
    fn subpixel_text_falls_back_to_grayscale_where_it_would_be_wrong() {
        let text = TextRendering {
            antialiasing: Antialiasing::Subpixel,
            ..TextRendering::DEFAULT
        };
        assert!(subpixel_text(&text, 1.0, true, true));
        assert!(subpixel_text(&text, 1.5, true, true));
        assert!(!subpixel_text(&text, 2.0, true, true), "a scale of 2");
        assert!(!subpixel_text(&text, 1.0, false, true), "a translucent target");
        assert!(!subpixel_text(&text, 1.0, true, false), "no dual-source blending");
        assert!(
            !subpixel_text(&TextRendering::DEFAULT, 1.0, true, true),
            "grayscale by default"
        );
    }

    #[test]
    fn the_pinned_fonts_are_swashs_and_tones_key_the_platforms_glyphs() {
        let book = testing::fonts();
        let portable = Rasterizer::new(true, true);
        assert!(
            matches!(portable, Rasterizer::Swash(_)),
            "swash on every platform"
        );
        assert!(!portable.tones(), "swash draws no tones");
        let mut cache = GlyphCache::new(true, true);
        let light = Rgba::rgb(0xc8, 0xc8, 0xd5);
        assert_eq!(cache.tone(light), 0, "no tone for a rasterizer without them");
        let mut native = Rasterizer::new(false, false);
        if native.tones() {
            // CoreText with font smoothing: lighter text, wider stems.
            let key = key_of(&book, 'm');
            let ink = |r: &mut Rasterizer, tone| -> u64 {
                let image = r.rasterize_key(book.face(key.face), &GlyphKey { tone, ..key });
                image.map_or(0, |i| i.data.iter().map(|&b| u64::from(b)).sum())
            };
            assert!(ink(&mut native, 4) > ink(&mut native, 0));
            cache.set_portable(false);
            assert_eq!(cache.tone(light), 2);
        }
        let dark = Rgba::rgb(0x18, 0x18, 0x18);
        assert_eq!(
            prewarm_tone(true, dark),
            2,
            "light grey text on a dark background"
        );
        assert_eq!(
            prewarm_tone(true, Rgba::rgb(0xfb, 0xf1, 0xc7)),
            0,
            "black on a light one"
        );
        assert_eq!(prewarm_tone(false, dark), 0);
        assert_eq!(prewarm_tones(true, dark), [2, 1, 0]);
        assert_eq!(prewarm_tones(true, Rgba::rgb(0xfb, 0xf1, 0xc7)), [0, 1]);
        assert_eq!(prewarm_tones(false, dark), [0], "swash's glyphs have no tones");
    }
}
