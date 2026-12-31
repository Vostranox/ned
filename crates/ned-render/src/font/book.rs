// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Resolve glyphs against the primary faces, platform fallbacks and bundled symbols.
//! Emoji presentation tries colour faces first. Defer fallback file access on the UI thread.

use std::fmt;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use ned_display::metrics::ProseMetrics;
use ned_display::{MetricsTable, Rgba, TextRendering};
use ned_platform::fonts::{
    self, FaceData, FaceRef, FontError, FontSource, FontSpec, GlyphImage, GlyphRasterizer, RasterFont,
    WEIGHT_BOLD, WEIGHT_REGULAR,
};
use rustc_hash::{FxHashMap, FxHashSet};
use swash::proxy::{CharmapProxy, MetricsProxy};
use swash::{CacheKey, FontRef, NormalizedCoord};

use super::fallback::{FallbackLists, is_emoji_presentation, shows, wants_color};
use super::metrics::{CellMetrics, FaceMetrics};
use super::pitch::prose_metrics;

use crate::glyph::{GlyphKey, RasterFace, RasterizeKey, Rasterizer, VARIANTS, prewarm_tone, subpixel_text};

/// Symbols Nerd Font Mono 3.5.1 (MIT), the last face of every fallback chain.
const BUNDLED_SYMBOLS: &[u8] = include_bytes!("../../fonts/SymbolsNerdFontMono-Regular.ttf");

const BUNDLED_NAME: &str = "Symbols Nerd Font Mono (bundled)";

/// Bound memory per style even when terminal output contains arbitrary combining sequences.
pub(crate) const CLUSTER_CACHE: usize = 4096;

/// A face's index in its book.
pub type FaceId = u16;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FontStyle {
    Regular,
    Bold,
    Italic,
    BoldItalic,
}

impl FontStyle {
    /// Every style, in index order.
    pub const ALL: [FontStyle; 4] = [
        FontStyle::Regular,
        FontStyle::Bold,
        FontStyle::Italic,
        FontStyle::BoldItalic,
    ];

    pub fn of(weight: u16, italic: bool) -> FontStyle {
        match (weight >= 600, italic) {
            (false, false) => FontStyle::Regular,
            (true, false) => FontStyle::Bold,
            (false, true) => FontStyle::Italic,
            (true, true) => FontStyle::BoldItalic,
        }
    }

    pub(crate) fn index(self) -> usize {
        self as usize
    }

    pub(crate) fn spec(self, family: &str) -> FontSpec {
        let bold = matches!(self, FontStyle::Bold | FontStyle::BoldItalic);
        FontSpec {
            family: family.to_owned(),
            weight: if bold { WEIGHT_BOLD } else { WEIGHT_REGULAR },
            italic: matches!(self, FontStyle::Italic | FontStyle::BoldItalic),
            proportional: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Primary {
    pub style: FontStyle,
    pub prose: bool,
}

impl Primary {
    pub fn prose(style: FontStyle) -> Primary {
        Primary { style, prose: true }
    }

    fn index(self) -> usize {
        self.style.index() + if self.prose { 4 } else { 0 }
    }
}

impl From<FontStyle> for Primary {
    fn from(style: FontStyle) -> Primary {
        Primary { style, prose: false }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct FontConfig {
    pub family: String,
    pub prose_family: String,
    pub size_pt: f32,
    /// Pixels per point at scale 1. PNG goldens use Linux's ratio on every platform.
    pub px_per_pt: f32,
    /// The language fallback faces are chosen for (`font.fallback_lang`, Han unification).
    pub fallback_lang: Option<String>,
    /// Prewarmed ASCII must match the renderer's initial text settings.
    pub text: TextRendering,
    /// Use swash on all platforms for the pinned PNG fonts.
    pub portable_glyphs: bool,
}

impl Default for FontConfig {
    fn default() -> Self {
        Self {
            family: "JetBrainsMono Nerd Font Mono".to_owned(),
            prose_family: ned_display::metrics::DEFAULT_PROSE_FAMILY.to_owned(),
            size_pt: 10.5,
            px_per_pt: fonts::dpi_rule(),
            fallback_lang: None,
            text: default_text(),
            portable_glyphs: false,
        }
    }
}

/// On macOS, CoreText's smoothed coverage needs no further gamma or contrast correction.
pub fn default_text() -> TextRendering {
    TextRendering {
        gamma: ned_platform::text::GAMMA as f32,
        contrast: ned_platform::text::CONTRAST as f32,
        ..TextRendering::DEFAULT
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FaceLoading {
    Inline,
    /// Pending faces are queued for a worker via [`FontBook::take_pending_loads`].
    Deferred,
}

pub(crate) struct Face {
    /// The face on disk, or the bundled face's name in place of a path.
    pub source: FaceRef,
    data: FaceData,
    offset: u32,
    key: CacheKey,
    /// The design coordinates of the named instance; empty for the default instance.
    coords: Box<[NormalizedCoord]>,
    charmap: CharmapProxy,
    metrics: MetricsProxy,
    pub color: bool,
    /// The font's index in its file, for the shaper.
    pub index: u32,
}

impl Face {
    fn load(source: &FaceRef, data: FaceData) -> Result<Face, FontError> {
        let not_a_font = || FontError::Load {
            path: source.path.clone(),
            error: io::Error::new(io::ErrorKind::InvalidData, "not a font"),
        };
        let index = usize::try_from(source.index).map_err(|_| not_a_font())?;
        let font = FontRef::from_index(data.as_ref(), index).ok_or_else(not_a_font)?;
        let has = |tag: &[u8; 4]| font.table(swash::tag_from_bytes(tag)).is_some();
        let color = has(b"CBDT") || has(b"sbix") || has(b"COLR");
        let (offset, key) = (font.offset, font.key);
        let coords = instance_coords(&font, source.instance);
        let charmap = CharmapProxy::from_font(&font);
        let metrics = MetricsProxy::from_font(&font);
        Ok(Face {
            source: source.clone(),
            data,
            offset,
            key,
            coords,
            charmap,
            metrics,
            color,
            index: source.index,
        })
    }

    pub fn data(&self) -> &FaceData {
        &self.data
    }

    pub fn font(&self) -> FontRef<'_> {
        FontRef {
            data: self.data.as_ref(),
            offset: self.offset,
            key: self.key,
        }
    }

    #[cfg(test)]
    pub fn coords(&self) -> &[NormalizedCoord] {
        &self.coords
    }

    /// The glyph of `c`, 0 when the face lacks it.
    pub fn glyph(&self, c: char) -> u16 {
        self.charmap.materialize(&self.font()).map(c)
    }

    pub fn covers(&self, cluster: &str) -> bool {
        let charmap = self.charmap.materialize(&self.font());
        cluster.chars().filter(|&c| shows(c)).all(|c| charmap.map(c) != 0)
    }

    pub fn raster_face(&self) -> RasterFace {
        RasterFace {
            data: self.data.clone(),
            index: self.index,
            id: self.key.value(),
            coords: self.coords.clone(),
        }
    }

    /// The swash cache key identifies this face for the lifetime of the process.
    pub fn raster_font<'a>(&'a self, data: &'a FaceData) -> RasterFont<'a> {
        RasterFont {
            data,
            index: self.index,
            id: self.key.value(),
            coords: &self.coords,
        }
    }

    /// Looks up character advances at one size without reopening the glyph tables for every character.
    pub(super) fn character_advances(&self, px: f32) -> impl Fn(char) -> Option<f32> + '_ {
        let font = self.font();
        let chars = self.charmap.materialize(&font);
        let metrics = self
            .metrics
            .materialize_glyph_metrics(&font, &self.coords)
            .scale(px);
        move |c| {
            let glyph = chars.map(c);
            (glyph != 0).then(|| metrics.advance_width(glyph))
        }
    }

    pub fn advance(&self, glyph: u16, px: f32) -> f32 {
        let font = self.font();
        self.metrics
            .materialize_glyph_metrics(&font, &self.coords)
            .scale(px)
            .advance_width(glyph)
    }

    fn face_metrics(&self) -> FaceMetrics {
        let font = self.font();
        let m = self.metrics.materialize_metrics(&font, &self.coords);
        let m_glyph = self.glyph('M');
        FaceMetrics {
            units_per_em: f32::from(m.units_per_em),
            ascent: m.ascent,
            descent: m.descent,
            leading: m.leading,
            m_advance: self
                .metrics
                .materialize_glyph_metrics(&font, &self.coords)
                .advance_width(m_glyph),
            underline_offset: m.underline_offset,
            strikeout_offset: m.strikeout_offset,
            stroke_size: m.stroke_size,
            x_height: m.x_height,
            cap_height: m.cap_height,
        }
    }
}

/// Named instances start at 1. Zero or an unknown instance selects the default coordinates.
fn instance_coords(font: &FontRef<'_>, instance: u16) -> Box<[NormalizedCoord]> {
    usize::from(instance)
        .checked_sub(1)
        .and_then(|n| font.instances().nth(n))
        .map(|named| named.normalized_coords().collect())
        .unwrap_or_default()
}

type SourceKey = (PathBuf, u32, u16);

fn source_key(face: &FaceRef) -> SourceKey {
    (face.path.clone(), face.index, face.instance)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Resolved {
    Glyph(FaceId, u16),
    /// No face has the character: the primary face's missing-glyph box is drawn.
    Missing,
    /// A face that has it is being loaded; nothing is drawn until it arrives.
    Pending,
}

pub type LoadedFace = (FaceRequest, Result<FaceData, FontError>);

/// Tie requests to their book so a late failure cannot blacklist a face in a new book.
#[derive(Debug)]
pub struct FaceRequest {
    book: Arc<()>,
    source: FaceRef,
}

impl FaceRequest {
    pub fn load(self) -> LoadedFace {
        let data = fonts::load_face(&self.source.path);
        (self, data)
    }
}

enum Loaded {
    Face(FaceId),
    Pending,
    Unavailable,
}

pub struct FontBook {
    config: FontConfig,
    faces: Vec<Face>,
    by_source: FxHashMap<SourceKey, FaceId>,
    failed: FxHashSet<SourceKey>,
    /// The grid's four styles, then the prose family's ([`Primary`]).
    primary: [FaceId; 8],
    ascii: [[u16; 128]; 8],
    regular_metrics: FaceMetrics,
    lists: FallbackLists,
    cache: FxHashMap<(char, Primary), Resolved>,
    clusters: [FxHashMap<Box<str>, Resolved>; 8],
    /// Cached by the bit pattern of the prose font size in pixels.
    prose: Option<(u32, Arc<ProseMetrics>)>,
    bundled: Option<Result<FaceId, ()>>,
    loading: FaceLoading,
    requested: FxHashSet<SourceKey>,
    identity: Arc<()>,
    pending: Vec<FaceRef>,
    generation: u64,
    prewarmed: Vec<(GlyphKey, Option<GlyphImage>)>,
}

impl fmt::Debug for FontBook {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FontBook")
            .field("config", &self.config)
            .field(
                "faces",
                &self
                    .faces
                    .iter()
                    .map(|face| &face.source.name)
                    .collect::<Vec<_>>(),
            )
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

impl FontBook {
    /// Font queries and file mapping can block. The GUI loads the book on a worker.
    /// A missing prose face falls back to the default prose family, then the matching grid style.
    pub fn load(
        source: &dyn FontSource,
        config: &FontConfig,
        loading: FaceLoading,
    ) -> Result<FontBook, FontError> {
        let mut faces = Vec::new();
        let mut by_source = FxHashMap::default();
        let mut primary = [0; 8];
        let mut load = |face: Primary, family: &str| -> Result<FaceId, FontError> {
            let spec = FontSpec {
                proportional: face.prose,
                ..face.style.spec(family)
            };
            let found = source.resolve(&spec)?;
            let key = source_key(&found);
            if let Some(&id) = by_source.get(&key) {
                return Ok(id);
            }
            let loaded = Face::load(&found, fonts::load_face(&found.path)?)?;
            let id = face_id(faces.len());
            by_source.insert(key, id);
            faces.push(loaded);
            Ok(id)
        };
        for face in FontStyle::ALL.map(Primary::from) {
            primary[face.index()] = load(face, &config.family)?;
        }
        let started = Instant::now();
        for face in FontStyle::ALL.map(Primary::prose) {
            let fallback = ned_display::metrics::DEFAULT_PROSE_FAMILY;
            let loaded = load(face, &config.prose_family).or_else(|err| {
                if config.prose_family == fallback {
                    return Err(err);
                }
                tracing::warn!(target: "ned_render", family = %config.prose_family, %err, "using the default prose family");
                load(face, fallback)
            });
            primary[face.index()] = loaded.unwrap_or_else(|err| {
                tracing::warn!(target: "ned_render", %err, "no usable prose face; using the grid face");
                primary[face.style.index()]
            });
        }
        tracing::debug!(target: "ned_render", took = ?started.elapsed(), "loaded prose faces");
        let mut ascii = [[0u16; 128]; 8];
        for (table, &id) in ascii.iter_mut().zip(&primary) {
            let face = &faces[usize::from(id)];
            for (byte, glyph) in table.iter_mut().enumerate() {
                *glyph = face.glyph(char::from(u8::try_from(byte).unwrap_or(b' ')));
            }
        }
        let regular_metrics = faces[usize::from(primary[0])].face_metrics();
        let lists = FallbackLists::load(source, &config.family, config.fallback_lang.as_deref())?;
        Ok(FontBook {
            config: config.clone(),
            faces,
            by_source,
            failed: FxHashSet::default(),
            primary,
            ascii,
            regular_metrics,
            lists,
            cache: FxHashMap::default(),
            clusters: Default::default(),
            prose: None,
            bundled: None,
            loading,
            requested: FxHashSet::default(),
            identity: Arc::new(()),
            pending: Vec::new(),
            generation: 0,
            prewarmed: Vec::new(),
        })
    }

    pub fn config(&self) -> &FontConfig {
        &self.config
    }

    pub fn primary_name(&self, style: FontStyle) -> &str {
        &self.face(self.primary(style)).source.name
    }

    pub fn px_size(&self, scale: f32) -> f32 {
        self.px_size_at(self.config.size_pt, scale)
    }

    pub fn px_size_at(&self, size_pt: f32, scale: f32) -> f32 {
        size_pt * self.config.px_per_pt * scale
    }

    pub fn cell_metrics(&self, px: f32) -> CellMetrics {
        self.regular_metrics.cell(px)
    }

    pub fn metrics_table(&self, scale: f32, epoch: u64) -> MetricsTable {
        self.metrics_table_at(self.config.size_pt, scale, epoch)
    }

    pub fn metrics_table_at(&self, size_pt: f32, scale: f32, epoch: u64) -> MetricsTable {
        let px = self.px_size_at(size_pt, scale);
        MetricsTable {
            prose: Some(
                self.cached_prose(px)
                    .unwrap_or_else(|| Arc::new(prose_metrics(self, px))),
            ),
            ..self.regular_metrics.table(px, scale, epoch)
        }
    }

    pub fn prewarm(&mut self, scale: f32, opaque: bool, background: Rgba) {
        self.prose_at(self.px_size(scale));
        self.prewarm_ascii(scale, opaque, background);
    }

    /// Prewarm while the GPU starts. CoreText's smoothing tone depends on the window background.
    pub fn prewarm_ascii(&mut self, scale: f32, opaque: bool, background: Rgba) {
        let text = self.config.text;
        let lcd = subpixel_text(&text, scale, opaque, true);
        let mut rasterizer = Rasterizer::new(text.hinting, self.config.portable_glyphs);
        let tone = prewarm_tone(rasterizer.tones(), background);
        let mut keys = self.ascii_keys(self.px_size(scale), lcd, text.subpixel_positioning);
        for key in &mut keys {
            key.tone = tone;
        }
        for key in keys {
            let font = self.face(key.face);
            let raster = rasterizer.rasterize_key(font, &key);
            self.prewarmed.push((key, raster));
        }
    }

    /// A fractional advance can place a glyph at any quarter pixel.
    pub(crate) fn ascii_keys(&self, px: f32, lcd: bool, subpixel_positioning: bool) -> Vec<GlyphKey> {
        let size = GlyphKey::size_of(px);
        let whole = self.regular_metrics.cell(px).advance.fract() == 0.0;
        let variants = if subpixel_positioning && !whole {
            VARIANTS
        } else {
            1
        };
        let mut done = FxHashSet::default();
        let mut keys = Vec::new();
        for style in FontStyle::ALL {
            let face = self.primary(style);
            for byte in 0x21..0x7f {
                let glyph = self.ascii[style.index()][byte];
                for variant in 0..variants {
                    let key = GlyphKey {
                        lcd,
                        variant,
                        ..GlyphKey::new(face, glyph, size)
                    };
                    if glyph != 0 && done.insert(key) {
                        keys.push(key);
                    }
                }
            }
        }
        keys
    }

    /// The faces the book waits for ([`FaceLoading::Deferred`]); the caller maps them on a worker and
    /// hands them to [`FontBook::add_faces`].
    pub fn take_pending_loads(&mut self) -> Vec<FaceRequest> {
        self.pending
            .drain(..)
            .map(|source| FaceRequest {
                book: self.identity.clone(),
                source,
            })
            .collect()
    }

    /// Retry pending lookups even after a load failure so they can skip the failed face.
    pub fn add_faces(&mut self, loaded: Vec<LoadedFace>) {
        let mut changed = false;
        for (request, data) in loaded {
            if !Arc::ptr_eq(&request.book, &self.identity) {
                continue;
            }
            let source = request.source;
            let id = source_key(&source);
            if !self.requested.remove(&id) {
                continue;
            }
            changed = true;
            match data.and_then(|data| Face::load(&source, data)) {
                Ok(face) => {
                    self.by_source.insert(id, face_id(self.faces.len()));
                    self.faces.push(face);
                }
                Err(err) => {
                    tracing::warn!(target: "ned_render", face = %source.name, %err, "fallback face skipped");
                    self.failed.insert(id);
                }
            }
        }
        if !changed {
            return;
        }
        self.cache.retain(|_, resolved| *resolved != Resolved::Pending);
        for clusters in &mut self.clusters {
            clusters.retain(|_, resolved| *resolved != Resolved::Pending);
        }
        self.generation += 1;
    }

    /// Bumped whenever faces arrive: rows drawn before may now draw differently.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub(crate) fn primary(&self, face: impl Into<Primary>) -> FaceId {
        self.primary[face.into().index()]
    }

    pub(crate) fn prose_at(&mut self, px: f32) -> Arc<ProseMetrics> {
        if let Some(prose) = self.cached_prose(px) {
            return prose;
        }
        let prose = Arc::new(prose_metrics(self, px));
        self.prose = Some((px.to_bits(), Arc::clone(&prose)));
        prose
    }

    fn cached_prose(&self, px: f32) -> Option<Arc<ProseMetrics>> {
        let (bits, prose) = self.prose.as_ref()?;
        (*bits == px.to_bits()).then(|| Arc::clone(prose))
    }

    pub(crate) fn face(&self, id: FaceId) -> &Face {
        &self.faces[usize::from(id)]
    }

    pub(crate) fn ascii_glyph(&self, face: impl Into<Primary>, byte: u8) -> u16 {
        self.ascii[face.into().index()][usize::from(byte & 0x7f)]
    }

    pub(crate) fn take_prewarmed(&mut self) -> Vec<(GlyphKey, Option<GlyphImage>)> {
        std::mem::take(&mut self.prewarmed)
    }

    pub(crate) fn resolve(&mut self, c: char, style: impl Into<Primary>) -> Resolved {
        let style = style.into();
        let primary = self.primary(style);
        if c.is_ascii() {
            let glyph = self.ascii_glyph(style, c as u8);
            if glyph != 0 {
                return Resolved::Glyph(primary, glyph);
            }
        }
        if let Some(resolved) = self.cache.get(&(c, style)) {
            return *resolved;
        }
        let resolved = self.find_char(c, style);
        self.cache.insert((c, style), resolved);
        resolved
    }

    fn find_char(&mut self, c: char, style: Primary) -> Resolved {
        let mut buffer = [0; 4];
        let text = c.encode_utf8(&mut buffer);
        let emoji = is_emoji_presentation(c);
        if emoji {
            match self.fallback(text, style, true) {
                Resolved::Missing => {}
                found => return found,
            }
        }
        let glyph = self.face(self.primary(style)).glyph(c);
        if glyph != 0 {
            return Resolved::Glyph(self.primary(style), glyph);
        }
        match self.fallback(text, style, false) {
            Resolved::Missing => self.bundled_glyph(c),
            found => found,
        }
    }

    /// Keep a base and its marks in one face for shaping. If none covers the cluster,
    /// use the base's face and omit missing marks.
    pub(crate) fn resolve_cluster(&mut self, cluster: &str, style: impl Into<Primary>) -> Resolved {
        let style = style.into();
        if let Some(resolved) = self.clusters[style.index()].get(cluster) {
            return *resolved;
        }
        let resolved = self.find_cluster(cluster, style);
        let clusters = &mut self.clusters[style.index()];
        if clusters.len() >= CLUSTER_CACHE {
            clusters.clear();
        }
        clusters.insert(cluster.into(), resolved);
        resolved
    }

    fn find_cluster(&mut self, cluster: &str, style: Primary) -> Resolved {
        let Some(base) = cluster.chars().next() else {
            return Resolved::Missing;
        };
        let color = wants_color(cluster);
        let primary = self.primary(style);
        if !color && self.face(primary).covers(cluster) {
            return Resolved::Glyph(primary, 0);
        }
        match self.fallback(cluster, style, color) {
            Resolved::Missing => {}
            found => return found,
        }
        if self.face(primary).glyph(base) != 0 {
            return Resolved::Glyph(primary, 0);
        }
        match self.find_char(base, style) {
            Resolved::Glyph(face, _) => Resolved::Glyph(face, 0),
            other => other,
        }
    }

    fn fallback(&mut self, text: &str, style: Primary, color: bool) -> Resolved {
        let Some(base) = text.chars().next() else {
            return Resolved::Missing;
        };
        let primary = &self.face(self.primary(style)).source;
        let candidates: Vec<FaceRef> = self
            .lists
            .candidates(base, style.style, color)
            .filter(|f| f.face != *primary)
            .map(|f| f.face.clone())
            .collect();
        for source in candidates {
            let face = match self.loaded(source) {
                Loaded::Face(face) => face,
                Loaded::Pending => return Resolved::Pending,
                Loaded::Unavailable => continue,
            };
            let font = self.face(face);
            let glyph = font.glyph(base);
            if glyph != 0 && (text.len() == base.len_utf8() || font.covers(text)) {
                return Resolved::Glyph(face, glyph);
            }
        }
        Resolved::Missing
    }

    fn loaded(&mut self, source: FaceRef) -> Loaded {
        let id = source_key(&source);
        if self.failed.contains(&id) {
            return Loaded::Unavailable;
        }
        if let Some(&face) = self.by_source.get(&id) {
            return Loaded::Face(face);
        }
        if self.loading == FaceLoading::Deferred {
            if self.requested.insert(id) {
                self.pending.push(source);
            }
            return Loaded::Pending;
        }
        self.load_inline(&source)
            .map_or(Loaded::Unavailable, Loaded::Face)
    }

    fn bundled_glyph(&mut self, c: char) -> Resolved {
        let face = *self.bundled.get_or_insert_with(|| {
            let source = FaceRef {
                path: BUNDLED_NAME.into(),
                index: 0,
                instance: 0,
                name: BUNDLED_NAME.to_owned(),
            };
            match Face::load(&source, FaceData::from_static(BUNDLED_SYMBOLS)) {
                Ok(face) => {
                    self.faces.push(face);
                    Ok(face_id(self.faces.len() - 1))
                }
                Err(err) => {
                    tracing::warn!(target: "ned_render", %err, "the bundled symbols font does not parse");
                    Err(())
                }
            }
        });
        match face.map(|face| (face, self.face(face).glyph(c))) {
            Ok((face, glyph)) if glyph != 0 => Resolved::Glyph(face, glyph),
            _ => Resolved::Missing,
        }
    }

    fn load_inline(&mut self, source: &FaceRef) -> Option<FaceId> {
        let id = source_key(source);
        match fonts::load_face(&source.path).and_then(|data| Face::load(source, data)) {
            Ok(face) => {
                let face_id = face_id(self.faces.len());
                self.by_source.insert(id, face_id);
                self.faces.push(face);
                Some(face_id)
            }
            Err(err) => {
                tracing::warn!(target: "ned_render", face = %source.name, %err, "fallback face skipped");
                self.failed.insert(id);
                None
            }
        }
    }
}

/// Fallback lists retain only faces that add coverage, keeping indices within `u16`.
fn face_id(index: usize) -> FaceId {
    FaceId::try_from(index).unwrap_or(FaceId::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing;

    #[test]
    fn a_replaced_books_failure_cannot_blacklist_a_new_face() {
        let mut old = testing::fonts_with(FaceLoading::Deferred);
        assert_eq!(old.resolve('א', FontStyle::Regular), Resolved::Pending);
        let mut book = testing::fonts_with(FaceLoading::Deferred);
        assert_eq!(book.resolve('א', FontStyle::Regular), Resolved::Pending);
        let epoch = book.generation();
        book.add_faces(
            old.take_pending_loads()
                .into_iter()
                .map(|face| (face, Err(FontError::Unsupported)))
                .collect(),
        );
        assert_eq!(book.generation(), epoch);
        let faces = book
            .take_pending_loads()
            .into_iter()
            .map(FaceRequest::load)
            .collect();
        book.add_faces(faces);
        assert!(matches!(
            book.resolve_cluster("א\u{e0100}", FontStyle::Regular),
            Resolved::Glyph(..)
        ));
    }

    #[test]
    fn variable_families_draw_their_named_instances() {
        let cantarell = FontConfig {
            family: "Cantarell".into(),
            ..FontConfig::default()
        };
        let book = testing::book("sans-default.conf", &cantarell, FaceLoading::Inline);
        let (regular, bold) = (book.primary(FontStyle::Regular), book.primary(FontStyle::Bold));
        assert_ne!(regular, bold, "bold is a face of its own");
        let (regular, bold) = (book.face(regular), book.face(bold));
        assert_eq!(regular.source.path, bold.source.path, "one variable file");
        assert!(regular.coords().is_empty() && !bold.coords().is_empty());
        let advance = |face: &Face| face.advance(face.glyph('M'), 100.0);
        assert!(advance(bold) > advance(regular), "bold glyphs are wider");
        let mut rasterizer = crate::glyph::SwashRasterizer::new(false);
        let mut ink = |face: &Face| -> u64 {
            // The rasterizer reads the glyph and the size of a key; the face comes with the font.
            let key = GlyphKey::new(0, face.glyph('l'), GlyphKey::size_of(100.0));
            let l = rasterizer.rasterize_key(face, &key).expect("l has pixels");
            l.data.iter().map(|&a| u64::from(a)).sum()
        };
        let (light, heavy) = (ink(regular), ink(bold));
        assert!(
            heavy > light * 3 / 2,
            "bold stems are heavier: {heavy} against {light}"
        );
    }

    /// Simulate a system without Nerd Fonts so only the bundled face can supply icons.
    struct HebrewOnly(Box<dyn FontSource>);

    impl FontSource for HebrewOnly {
        fn resolve(&self, _: &FontSpec) -> Result<FaceRef, FontError> {
            self.0.resolve(&FontSpec::regular("Noto Sans Hebrew"))
        }

        fn fallback_list(
            &self,
            _: &FontSpec,
            _: Option<&str>,
            _: bool,
        ) -> Result<Vec<fonts::FallbackFace>, FontError> {
            Ok(Vec::new())
        }
    }

    #[test]
    fn the_bundled_symbols_font_ends_every_fallback_chain() {
        let conf = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fonts/fonts.conf");
        let source = HebrewOnly(fonts::config_source(&conf).expect("the pinned fonts load"));
        let mut book =
            FontBook::load(&source, &FontConfig::default(), FaceLoading::Deferred).expect("Hebrew resolves");
        let Resolved::Glyph(face, glyph) = book.resolve('\u{f015}', FontStyle::Regular) else {
            panic!("the home icon comes from the bundled font");
        };
        assert!(glyph != 0 && book.face(face).source.name.contains("bundled"));
        assert!(
            book.take_pending_loads().is_empty(),
            "the bundled font is part of the binary: no worker maps it"
        );
        assert_eq!(book.resolve('\u{65e5}', FontStyle::Regular), Resolved::Missing);
    }
}
