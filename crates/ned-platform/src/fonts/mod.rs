// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Font discovery and file loading run on workers. Fallback lookups use cached
//! coverage so they can select a face without opening its file.

#[cfg(target_os = "macos")]
pub mod coretext;
#[cfg(target_os = "macos")]
pub mod coretext_raster;
#[cfg(windows)]
pub mod directwrite;
#[cfg(any(windows, test))]
mod fallback_order;
#[cfg(target_os = "linux")]
pub mod fontconfig;
mod parse;
pub mod pinned;
mod raster;

pub use raster::{GlyphContent, GlyphImage, GlyphRasterizer, GlyphRequest, RasterFont, TONES, tone_of};

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[cfg(not(windows))]
type FontBytes = memmap2::Mmap;
#[cfg(windows)]
type FontBytes = Vec<u8>;
use ned_base::{ErrorKind, Kinded};

#[cfg(target_os = "macos")]
pub type NativeRasterizer = coretext_raster::CoreTextRasterizer;

#[cfg(not(target_os = "macos"))]
#[derive(Debug)]
pub enum NativeRasterizer {}

#[cfg(not(target_os = "macos"))]
impl GlyphRasterizer for NativeRasterizer {
    fn hinting(&self) -> bool {
        match *self {}
    }

    fn set_hinting(&mut self, _hinting: bool) {
        match *self {}
    }

    fn rasterize(&mut self, _font: &RasterFont<'_>, _glyph: &GlyphRequest) -> Option<GlyphImage> {
        match *self {}
    }
}

pub fn native_rasterizer(hinting: bool) -> Option<NativeRasterizer> {
    #[cfg(target_os = "macos")]
    {
        Some(coretext_raster::CoreTextRasterizer::new(hinting))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = hinting;
        None
    }
}

pub const WEIGHT_REGULAR: u16 = 400;

/// CoreText and DirectWrite request bold from this weight up.
pub const WEIGHT_BOLD: u16 = 700;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FontSpec {
    pub family: String,
    /// The CSS weight (400 regular, 700 bold).
    pub weight: u16,
    pub italic: bool,
    /// Use `sans-serif` instead of `monospace` for missing families.
    pub proportional: bool,
}

impl FontSpec {
    pub fn regular(family: &str) -> Self {
        Self {
            family: family.to_owned(),
            weight: WEIGHT_REGULAR,
            italic: false,
            proportional: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FaceRef {
    pub path: PathBuf,
    pub index: u32,
    /// The named instance of a variable font, counted from 1; 0 draws the font's default instance.
    pub instance: u16,
    pub name: String,
}

/// Each page covers 256 code points. Keep pages sorted and unique for binary search.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Coverage {
    pages: Vec<(u32, [u32; 8])>,
}

impl Coverage {
    /// Round `first` down to a multiple of 256. Bit `i` of word `w` represents
    /// `first + 32 * w + i`. Repeated pages are merged.
    pub fn from_pages(pages: impl IntoIterator<Item = (u32, [u32; 8])>) -> Self {
        let mut sorted: Vec<(u32, [u32; 8])> = pages
            .into_iter()
            .filter(|(_, bits)| bits.iter().any(|word| *word != 0))
            .map(|(first, bits)| (first & !0xff, bits))
            .collect();
        sorted.sort_unstable_by_key(|(first, _)| *first);
        let mut pages: Vec<(u32, [u32; 8])> = Vec::with_capacity(sorted.len());
        for (first, bits) in sorted {
            match pages.last_mut() {
                Some((last, merged)) if *last == first => {
                    for (word, more) in merged.iter_mut().zip(bits) {
                        *word |= more;
                    }
                }
                _ => pages.push((first, bits)),
            }
        }
        Self { pages }
    }

    pub fn of_chars(chars: impl IntoIterator<Item = char>) -> Self {
        Self::from_pages(chars.into_iter().map(|c| {
            let code = u32::from(c);
            let mut bits = [0u32; 8];
            bits[((code & 0xff) / 32) as usize] = 1 << (code % 32);
            (code, bits)
        }))
    }

    /// Ranges are inclusive and may overlap.
    pub fn from_ranges(ranges: impl IntoIterator<Item = (u32, u32)>) -> Self {
        let mut pages: Vec<(u32, [u32; 8])> = Vec::new();
        for (first, last) in ranges {
            let last = last.min(0x10_ffff);
            let mut code = first;
            while code <= last {
                let page = code & !0xff;
                let end = last.min(page | 0xff);
                let mut bits = [0u32; 8];
                for c in code..=end {
                    bits[((c & 0xff) / 32) as usize] |= 1 << (c % 32);
                }
                pages.push((page, bits));
                code = end + 1;
            }
        }
        Self::from_pages(pages)
    }

    pub fn contains(&self, c: char) -> bool {
        let code = u32::from(c);
        match self
            .pages
            .binary_search_by_key(&(code & !0xff), |(first, _)| *first)
        {
            Ok(page) => {
                let bit = code & 0xff;
                self.pages[page].1[(bit / 32) as usize] & (1 << (bit % 32)) != 0
            }
            Err(_) => false,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.pages.is_empty()
    }

    #[cfg_attr(
        not(any(target_os = "macos", windows)),
        allow(dead_code, reason = "fontconfig trims its own lists")
    )]
    pub(crate) fn adds_to<'a>(&self, before: impl IntoIterator<Item = &'a Coverage> + Clone) -> bool {
        self.pages.iter().any(|(first, bits)| {
            let mut covered = [0u32; 8];
            for earlier in before.clone() {
                if let Ok(page) = earlier.pages.binary_search_by_key(first, |(f, _)| *f) {
                    for (word, more) in covered.iter_mut().zip(earlier.pages[page].1) {
                        *word |= more;
                    }
                }
            }
            bits.iter().zip(covered).any(|(word, done)| word & !done != 0)
        })
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn cached_coverage(
    cache: &mut std::collections::HashMap<(PathBuf, u32), Arc<Coverage>>,
    face: &FaceRef,
    read: impl FnOnce() -> Coverage,
) -> Arc<Coverage> {
    Arc::clone(
        cache
            .entry((face.path.clone(), face.index))
            .or_insert_with(|| Arc::new(read())),
    )
}

#[derive(Clone, Debug)]
pub struct FallbackFace {
    pub face: FaceRef,
    pub coverage: Arc<Coverage>,
    pub color: bool,
    /// DirectWrite marks the primary face and language-specific Han faces.
    /// Other platforms already sort the list by language.
    pub han_first: bool,
}

fn is_han(c: char) -> bool {
    matches!(c, '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}' | '\u{f900}'..='\u{faff}' | '\u{20000}'..='\u{323af}')
}

pub fn covering(faces: &[FallbackFace], c: char) -> impl Iterator<Item = &FallbackFace> {
    let han = is_han(c);
    let first = faces.iter().filter(move |face| han && face.han_first);
    let then = faces.iter().filter(move |face| !(han && face.han_first));
    first.chain(then).filter(move |face| face.coverage.contains(c))
}

/// Keep `han_first` faces even with redundant coverage. Han lookup tries them out of order.
#[cfg(any(target_os = "macos", windows, test))]
fn trim_fallbacks(mut faces: Vec<FallbackFace>, color: bool) -> Vec<FallbackFace> {
    if color {
        // Colour faces come first so overlapping text faces cannot displace them in the coverage check.
        faces.sort_by_key(|face| !face.color);
    }
    let mut kept: Vec<FallbackFace> = Vec::with_capacity(faces.len());
    for face in faces {
        let tried_first = face.han_first && !face.coverage.is_empty();
        if tried_first || face.coverage.adds_to(kept.iter().map(|k| &*k.coverage)) {
            kept.push(face);
        }
    }
    kept
}

#[derive(Debug, thiserror::Error)]
pub enum FontError {
    #[error("cannot set up the font library: {0}")]
    Init(String),
    #[error("no font matches `{0}`")]
    NoMatch(String),
    #[error("font not found: `{0}`")]
    NotInstalled(String),
    /// A name or path contains a NUL byte.
    #[error("invalid font name or path `{0}`")]
    InvalidName(String),
    #[error("cannot load the font {}: {error}", path.display())]
    Load {
        path: PathBuf,
        #[source]
        error: io::Error,
    },
    #[error("no font source on this platform yet")]
    Unsupported,
}

impl Kinded for FontError {
    fn kind(&self) -> ErrorKind {
        match self {
            FontError::Init(_) => ErrorKind::Internal,
            FontError::NoMatch(_) | FontError::NotInstalled(_) => ErrorKind::NotFound,
            FontError::InvalidName(_) => ErrorKind::InvalidArgument,
            FontError::Load { error, .. } => ErrorKind::of_io(error),
            FontError::Unsupported => ErrorKind::Unsupported,
        }
    }
}

pub trait FontSource {
    /// A missing grid family must fall back to `monospace` because the platform's
    /// default face can be proportional.
    fn resolve(&self, spec: &FontSpec) -> Result<FaceRef, FontError>;

    /// Aliases count as installed. A fallback match alone does not. Sources that
    /// cannot tell return `true`.
    fn has_family(&self, family: &str) -> Result<bool, FontError> {
        let _ = family;
        Ok(true)
    }

    /// Best match first. `lang` selects Han letter forms and `color` favours emoji.
    fn fallback_list(
        &self,
        spec: &FontSpec,
        lang: Option<&str>,
        color: bool,
    ) -> Result<Vec<FallbackFace>, FontError>;

    /// Installed families only, excluding aliases such as `monospace`.
    fn families(&self) -> Result<Vec<String>, FontError> {
        Err(FontError::Unsupported)
    }

    fn monospace_families(&self) -> Result<Vec<String>, FontError> {
        Err(FontError::Unsupported)
    }

    /// Registration is process-local. The file must stay in place.
    fn register_private(&self, file: &Path) -> Result<(), FontError> {
        let _ = file;
        Err(FontError::Unsupported)
    }
}

fn nul_free(name: &str) -> Result<(), FontError> {
    if name.contains('\0') {
        Err(FontError::InvalidName(name.replace('\0', "\\0")))
    } else {
        Ok(())
    }
}

/// Whether two family names are the same as fontconfig compares them: without case and blanks.
fn same_family(a: &str, b: &str) -> bool {
    let folded = |name: &str| {
        name.chars()
            .filter(|c| !c.is_whitespace())
            .flat_map(char::to_lowercase)
            .collect::<String>()
    };
    folded(a) == folded(b)
}

pub fn sort_families(families: &mut Vec<String>) {
    families.sort_unstable_by(|a, b| a.to_lowercase().cmp(&b.to_lowercase()).then_with(|| a.cmp(b)));
    families.dedup();
}

/// Shared font bytes from disk or the binary. Windows copies file-backed fonts so a cached
/// face cannot prevent the font or its containing directory from being replaced.
#[derive(Clone)]
pub struct FaceData(Bytes);

#[derive(Clone)]
enum Bytes {
    File(Arc<(FontBytes, PathBuf)>),
    Static(&'static [u8]),
}

impl FaceData {
    pub fn from_static(bytes: &'static [u8]) -> FaceData {
        FaceData(Bytes::Static(bytes))
    }

    /// CoreText reopens the file so its fonts cannot outlive the mapped bytes.
    pub fn path(&self) -> Option<&Path> {
        match &self.0 {
            Bytes::File(mapped) => Some(&mapped.1),
            Bytes::Static(_) => None,
        }
    }

    pub fn static_bytes(&self) -> Option<&'static [u8]> {
        match self.0 {
            Bytes::File(_) => None,
            Bytes::Static(bytes) => Some(bytes),
        }
    }
}

impl AsRef<[u8]> for FaceData {
    fn as_ref(&self) -> &[u8] {
        match &self.0 {
            Bytes::File(mapped) => &mapped.0,
            Bytes::Static(bytes) => bytes,
        }
    }
}

impl fmt::Debug for FaceData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FaceData")
            .field("len", &self.as_ref().len())
            .finish()
    }
}

#[allow(unsafe_code, reason = "memory-maps the font file")]
pub fn load_face(path: &Path) -> Result<FaceData, FontError> {
    let load_error = |error| FontError::Load {
        path: path.to_owned(),
        error,
    };
    #[cfg(windows)]
    let bytes = std::fs::read(path).map_err(load_error)?;
    #[cfg(not(windows))]
    let bytes = {
        let file = std::fs::File::open(path).map_err(load_error)?;
        // SAFETY: installed font files backing glyphs must remain unmodified while in use.
        unsafe { memmap2::Mmap::map(&file) }.map_err(load_error)?
    };
    Ok(FaceData(Bytes::File(Arc::new((bytes, path.to_owned())))))
}

pub fn system_source() -> Result<Box<dyn FontSource>, FontError> {
    #[cfg(target_os = "linux")]
    {
        Ok(Box::new(fontconfig::FontconfigSource::system()?))
    }
    #[cfg(target_os = "macos")]
    {
        Ok(Box::new(coretext::CoreTextSource::new()))
    }
    #[cfg(windows)]
    {
        Ok(Box::new(directwrite::DirectWriteSource::system()?))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        Err(FontError::Unsupported)
    }
}

/// Limit discovery to the pinned configuration without changing the process environment.
pub fn config_source(config: &Path) -> Result<Box<dyn FontSource>, FontError> {
    #[cfg(target_os = "linux")]
    {
        Ok(Box::new(fontconfig::FontconfigSource::from_file(config)?))
    }
    #[cfg(not(target_os = "linux"))]
    {
        Ok(Box::new(pinned::PinnedSource::from_config(config)?))
    }
}

/// Use the same cell sizes for PNG goldens even on macOS, where a point is one pixel.
pub const PINNED_PX_PER_PT: f32 = 96.0 / 72.0;

/// Pixels per point at scale 1.
pub fn dpi_rule() -> f32 {
    if cfg!(target_os = "macos") {
        1.0
    } else {
        PINNED_PX_PER_PT
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coverage_of_ranges_spans_pages_and_merges_overlaps() {
        let coverage =
            Coverage::from_ranges([(0x20, 0x7e), (0x5d0, 0x5ea), (0x60, 0x130), (0x1_f600, 0x1_f600)]);
        for c in [
            ' ',
            '~',
            '\u{ff}',
            '\u{100}',
            '\u{130}',
            '\u{5d0}',
            '\u{5ea}',
            '\u{1f600}',
        ] {
            assert!(coverage.contains(c), "{c:?}");
        }
        for c in ['\u{1f}', '\u{131}', '\u{5cf}', '\u{5eb}', '\u{1f601}'] {
            assert!(!coverage.contains(c), "{c:?}");
        }
        assert_eq!(coverage.pages.len(), 4, "0x000, 0x100, 0x500 and 0x1f600's page");
        assert!(Coverage::from_ranges([(0x10_fff0, u32::MAX)]).contains('\u{10ffff}'));
    }
}
