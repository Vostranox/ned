// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! CoreText glyph rasterization. Since macOS 10.14, smoothing widens stems without
//! drawing LCD subpixels, so even LCD requests yield grayscale masks.

#![allow(
    unsafe_code,
    reason = "CoreText's and CoreGraphics' bindings are unsafe functions; each call's preconditions are named \
              where it is made"
)]

use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr;

use objc2_core_foundation::{
    CFData, CFIndex, CFNumber, CFPreferencesGetAppIntegerValue, CFRetained, CFString, CFURL, CGFloat,
    CGPoint, CGRect, CGSize, kCFPreferencesCurrentApplication,
};
use objc2_core_text::{
    CTFont, CTFontDescriptor, CTFontManagerCreateFontDescriptorsFromData,
    CTFontManagerCreateFontDescriptorsFromURL, CTFontSymbolicTraits, kCTFontNameAttribute,
};

use super::parse::{face_postscript_names, user_coords};
use super::{FaceData, GlyphContent, GlyphImage, GlyphRasterizer, GlyphRequest, RasterFont};

type CgRef = *mut c_void;

/// `kCGImageAlphaOnly`.
const ALPHA_ONLY: u32 = 7;
/// `kCGImageAlphaPremultipliedLast` in default byte order.
const PREMULTIPLIED_RGBA: u32 = 1;
/// `kCGImageAlphaNone`.
const OPAQUE: u32 = 0;
/// `kCTFontOrientationHorizontal`.
const HORIZONTAL: u32 = 1;

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGColorSpaceCreateDeviceRGB() -> CgRef;
    fn CGColorSpaceCreateDeviceGray() -> CgRef;
    fn CGColorSpaceRelease(space: CgRef);
    fn CGBitmapContextCreate(
        data: *mut c_void,
        width: usize,
        height: usize,
        bits_per_component: usize,
        bytes_per_row: usize,
        space: CgRef,
        bitmap_info: u32,
    ) -> CgRef;
    fn CGContextRelease(context: CgRef);
    fn CGContextSetShouldAntialias(context: CgRef, should: bool);
    fn CGContextSetAllowsFontSmoothing(context: CgRef, allows: bool);
    fn CGContextSetShouldSmoothFonts(context: CgRef, should: bool);
    fn CGContextSetAllowsFontSubpixelPositioning(context: CgRef, allows: bool);
    fn CGContextSetShouldSubpixelPositionFonts(context: CgRef, should: bool);
    fn CGContextSetAllowsFontSubpixelQuantization(context: CgRef, allows: bool);
    fn CGContextSetShouldSubpixelQuantizeFonts(context: CgRef, should: bool);
    fn CGContextSetGrayFillColor(context: CgRef, gray: CGFloat, alpha: CGFloat);
}

#[link(name = "CoreText", kind = "framework")]
unsafe extern "C" {
    fn CTFontDrawGlyphs(
        font: &CTFont,
        glyphs: *const u16,
        positions: *const CGPoint,
        count: usize,
        context: CgRef,
    );
    fn CTFontGetBoundingRectsForGlyphs(
        font: &CTFont,
        orientation: u32,
        glyphs: *const u16,
        rects: *mut CGRect,
        count: CFIndex,
    ) -> CGRect;
}

/// sRGB values for linear luminance `t / 4`. Tone 0 uses an alpha-only context.
const TONE_GREYS: [u8; super::TONES as usize] = [0, 137, 188, 225, 255];

/// AppKit smooths by default. Only an explicit `AppleFontSmoothing` of zero disables it.
pub fn font_smoothing() -> bool {
    let key = CFString::from_static_str("AppleFontSmoothing");
    let mut found = 0u8;
    // SAFETY: the key and CoreFoundation's application constant are live strings and `found` is a valid
    // byte for the answer.
    let value =
        unsafe { CFPreferencesGetAppIntegerValue(&key, kCFPreferencesCurrentApplication, &mut found) };
    found == 0 || value != 0
}

const FACES: usize = 64;
const SIZES: usize = 8;

struct Face {
    descriptor: CFRetained<CTFontDescriptor>,
    color: bool,
    /// The fonts made at each size (pixels, as `f32` bits).
    sizes: Vec<(u32, CFRetained<CTFont>)>,
}

pub struct CoreTextRasterizer {
    hinting: bool,
    smoothing: bool,
    faces: HashMap<(u64, Vec<i16>), Face>,
}

impl CoreTextRasterizer {
    /// CoreText does not hint. Keep `hinting` to report the `font.hinting` setting.
    pub fn new(hinting: bool) -> Self {
        Self::with_smoothing(hinting, font_smoothing())
    }

    pub fn with_smoothing(hinting: bool, smoothing: bool) -> Self {
        Self {
            hinting,
            smoothing,
            faces: HashMap::new(),
        }
    }

    fn face(&mut self, font: &RasterFont<'_>) -> Option<&mut Face> {
        let key = (font.id, font.coords.to_vec());
        if !self.faces.contains_key(&key) {
            let face = open(font.data, font.index, font.coords)?;
            if self.faces.len() >= FACES {
                self.faces.clear();
            }
            self.faces.insert(key.clone(), face);
        }
        self.faces.get_mut(&key)
    }
}

// SAFETY: what the rasterizer holds are CoreText fonts and font descriptors, immutable CoreFoundation
// objects Apple documents as safe to use from any thread (Core Text Programming Guide, "Thread safety":
// font objects can be used simultaneously by multiple threads), retained and released atomically; the
// rasterizer draws on one thread at a time (`&mut self`). A renderer moves to the thread that draws with it.
unsafe impl Send for CoreTextRasterizer {}

impl Default for CoreTextRasterizer {
    fn default() -> Self {
        Self::new(true)
    }
}

impl std::fmt::Debug for CoreTextRasterizer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CoreTextRasterizer")
            .field("smoothing", &self.smoothing)
            .field("faces", &self.faces.len())
            .finish_non_exhaustive()
    }
}

fn open(data: &FaceData, index: u32, coords: &[i16]) -> Option<Face> {
    let descriptors = if let Some(path) = data.path() {
        let url = CFURL::from_file_path(path)?;
        // SAFETY: the URL is live; the result is a new array or null.
        unsafe { CTFontManagerCreateFontDescriptorsFromURL(&url) }?
    } else {
        let bytes = CFData::from_static_bytes(data.static_bytes()?);
        // SAFETY: the data is live (and its bytes static); the result is a new array.
        unsafe { CTFontManagerCreateFontDescriptorsFromData(&bytes) }
    };
    // SAFETY: CoreText documents the array as holding font descriptors.
    let descriptors = unsafe { descriptors.cast_unchecked::<CTFontDescriptor>() };
    // CoreText gives each named instance a descriptor, so face indices can shift.
    // Match PostScript names first.
    let names = face_postscript_names(data.as_ref(), index);
    let mut descriptor = descriptors
        .iter()
        .find(|descriptor| name_of(descriptor).is_some_and(|name| names.contains(&name)))
        .or_else(|| descriptors.get(usize::try_from(index).ok()?))?;
    // Set every axis even for the default face. The first descriptor can be a different weight.
    for (tag, value) in user_coords(data.as_ref(), index, coords) {
        let axis = CFNumber::new_i64(i64::from(tag));
        // SAFETY: the descriptor and the number are live; the result is a new descriptor.
        descriptor = unsafe { descriptor.copy_with_variation(&axis, CGFloat::from(value)) };
    }
    // SAFETY: the descriptor is live and a null matrix asks for the identity transform.
    let probe = unsafe { CTFont::with_font_descriptor(&descriptor, 12.0, ptr::null()) };
    // SAFETY: the font is live.
    let color = unsafe { probe.symbolic_traits() }.contains(CTFontSymbolicTraits::TraitColorGlyphs);
    Some(Face {
        descriptor,
        color,
        sizes: Vec::new(),
    })
}

fn name_of(descriptor: &CTFontDescriptor) -> Option<String> {
    // SAFETY: the descriptor is live and the attribute name is CoreText's own constant.
    let name = unsafe { descriptor.attribute(kCTFontNameAttribute) }?;
    Some(name.downcast::<CFString>().ok()?.to_string())
}

impl Face {
    fn at(&mut self, px: f32) -> CFRetained<CTFont> {
        let bits = px.to_bits();
        if let Some((_, font)) = self.sizes.iter().find(|(size, _)| *size == bits) {
            return font.clone();
        }
        // SAFETY: the descriptor is live and a null matrix asks for the identity transform.
        let font = unsafe { CTFont::with_font_descriptor(&self.descriptor, CGFloat::from(px), ptr::null()) };
        if self.sizes.len() >= SIZES {
            self.sizes.remove(0);
        }
        self.sizes.push((bits, font.clone()));
        font
    }
}

struct Context(CgRef);

impl Drop for Context {
    fn drop(&mut self) {
        // SAFETY: the context is one this module created and releases once.
        unsafe { CGContextRelease(self.0) }
    }
}

impl GlyphRasterizer for CoreTextRasterizer {
    fn hinting(&self) -> bool {
        self.hinting
    }

    fn set_hinting(&mut self, hinting: bool) {
        self.hinting = hinting;
    }

    fn tones(&self) -> bool {
        self.smoothing
    }

    fn rasterize(&mut self, font: &RasterFont<'_>, glyph: &GlyphRequest) -> Option<GlyphImage> {
        if !(glyph.px.is_finite() && glyph.px > 0.0) {
            return None;
        }
        let smoothing = self.smoothing;
        let face = self.face(font)?;
        let color = face.color;
        let ct = face.at(glyph.px);
        let id = glyph.glyph;
        let mut rect = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(0.0, 0.0));
        // SAFETY: the font is live, and one glyph and one rectangle are passed with a count of 1.
        unsafe { CTFontGetBoundingRectsForGlyphs(&ct, HORIZONTAL, &id, &mut rect, 1) };
        if rect.size.width <= 0.0 || rect.size.height <= 0.0 {
            return None;
        }
        let x = CGFloat::from(glyph.x_offset);
        // Smoothing widens stems beyond the antialiased edge.
        let margin = if smoothing { 2 } else { 1 };
        let left = (rect.origin.x + x).floor() as i32 - margin;
        let right = (rect.origin.x + rect.size.width + x).ceil() as i32 + margin;
        let bottom = rect.origin.y.floor() as i32 - margin;
        let top = (rect.origin.y + rect.size.height).ceil() as i32 + margin;
        let width = u32::try_from(right - left).ok()?;
        let height = u32::try_from(top - bottom).ok()?;
        // For lighter text, grey on opaque black gives the same smoothing as RGB at lower cost.
        let grey = TONE_GREYS[usize::from(glyph.tone.min(super::TONES - 1))];
        let draw = if color {
            Draw::Color
        } else if smoothing && grey > 0 {
            Draw::Tone(grey)
        } else {
            Draw::Alpha
        };
        let bytes_per_pixel = if draw == Draw::Color { 4 } else { 1 };
        let row = width as usize * bytes_per_pixel;
        let mut data = vec![0u8; row * height as usize];
        // SAFETY: the buffer holds `height` rows of `row` bytes and outlives the context (dropped first,
        // below); the colour space is released after the context retained it, and an alpha-only context
        // takes no colour space.
        let context = unsafe {
            let (space, info) = match draw {
                Draw::Alpha => (ptr::null_mut(), ALPHA_ONLY),
                Draw::Tone(_) => (CGColorSpaceCreateDeviceGray(), OPAQUE),
                Draw::Color => (CGColorSpaceCreateDeviceRGB(), PREMULTIPLIED_RGBA),
            };
            let context = CGBitmapContextCreate(
                data.as_mut_ptr().cast(),
                width as usize,
                height as usize,
                8,
                row,
                space,
                info,
            );
            if !space.is_null() {
                CGColorSpaceRelease(space);
            }
            context
        };
        if context.is_null() {
            return None;
        }
        let context = Context(context);
        let origin = CGPoint::new(x - CGFloat::from(left), -CGFloat::from(bottom));
        let smooth = smoothing && !color;
        // SAFETY: the context is live; the font is live, and one glyph and one position are passed with a
        // count of 1.
        unsafe {
            CGContextSetShouldAntialias(context.0, true);
            CGContextSetAllowsFontSmoothing(context.0, smooth);
            CGContextSetShouldSmoothFonts(context.0, smooth);
            CGContextSetAllowsFontSubpixelPositioning(context.0, true);
            CGContextSetShouldSubpixelPositionFonts(context.0, true);
            CGContextSetAllowsFontSubpixelQuantization(context.0, false);
            CGContextSetShouldSubpixelQuantizeFonts(context.0, false);
            let grey = match draw {
                Draw::Tone(grey) => CGFloat::from(grey) / 255.0,
                Draw::Alpha | Draw::Color => 0.0,
            };
            CGContextSetGrayFillColor(context.0, grey, 1.0);
            CTFontDrawGlyphs(&ct, &id, &origin, 1, context.0);
        }
        drop(context);
        let (content, data) = match draw {
            Draw::Color => (GlyphContent::Color, data),
            Draw::Alpha => (GlyphContent::Mask, data),
            Draw::Tone(grey) => (GlyphContent::Mask, tone_coverage(data, grey)),
        };
        crop(GlyphImage {
            content,
            width,
            height,
            left,
            top,
            data,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Draw {
    Alpha,
    Tone(u8),
    Color,
}

/// Recover coverage by dividing each pixel by the grey drawn on black.
/// CoreGraphics blends in sRGB, matched by the macOS shader defaults of gamma 1 and contrast 0.
fn tone_coverage(mut pixels: Vec<u8>, grey: u8) -> Vec<u8> {
    let grey = u32::from(grey);
    for px in &mut pixels {
        *px = ((u32::from(*px) * 255 + grey / 2) / grey).min(255) as u8;
    }
    pixels
}

fn crop(image: GlyphImage) -> Option<GlyphImage> {
    let bpp = if image.content == GlyphContent::Color {
        4
    } else {
        1
    };
    let (w, h) = (image.width as usize, image.height as usize);
    let inked = |x: usize, y: usize| {
        let at = (y * w + x) * bpp;
        image.data[at..at + bpp].iter().any(|&b| b != 0)
    };
    let rows: Vec<usize> = (0..h).filter(|&y| (0..w).any(|x| inked(x, y))).collect();
    let (&first_row, &last_row) = (rows.first()?, rows.last()?);
    let cols: Vec<usize> = (0..w)
        .filter(|&x| (first_row..=last_row).any(|y| inked(x, y)))
        .collect();
    let (&first_col, &last_col) = (cols.first()?, cols.last()?);
    if (first_row, last_row, first_col, last_col) == (0, h - 1, 0, w - 1) {
        return Some(image);
    }
    let width = last_col - first_col + 1;
    let mut data = Vec::with_capacity(width * (last_row - first_row + 1) * bpp);
    for y in first_row..=last_row {
        let at = (y * w + first_col) * bpp;
        data.extend_from_slice(&image.data[at..at + width * bpp]);
    }
    Some(GlyphImage {
        content: image.content,
        width: u32::try_from(width).ok()?,
        height: u32::try_from(last_row - first_row + 1).ok()?,
        left: image.left + i32::try_from(first_col).ok()?,
        top: image.top - i32::try_from(first_row).ok()?,
        data,
    })
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::fonts::load_face;

    #[link(name = "CoreText", kind = "framework")]
    unsafe extern "C" {
        fn CTFontGetGlyphsForCharacters(
            font: &CTFont,
            chars: *const u16,
            glyphs: *mut u16,
            count: CFIndex,
        ) -> bool;
    }

    fn pinned(file: &str) -> FaceData {
        load_face(
            &Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../tests/fonts")
                .join(file),
        )
        .unwrap()
    }

    fn glyph_of(data: &FaceData, index: u32, c: char) -> u16 {
        let mut face = open(data, index, &[]).expect("CoreText opens the face");
        let font = face.at(12.0);
        let mut units = [0u16; 2];
        let units = c.encode_utf16(&mut units);
        let mut glyphs = [0u16; 2];
        // SAFETY: the font is live; `units` and `glyphs` hold `units.len()` elements.
        let found = unsafe {
            CTFontGetGlyphsForCharacters(&font, units.as_ptr(), glyphs.as_mut_ptr(), units.len() as CFIndex)
        };
        assert!(found, "{c:?} has a glyph");
        glyphs[0]
    }

    fn draw(
        r: &mut CoreTextRasterizer,
        data: &FaceData,
        index: u32,
        coords: &[i16],
        c: char,
        x_offset: f32,
    ) -> Option<GlyphImage> {
        let font = RasterFont {
            data,
            index,
            id: data.as_ref().as_ptr() as u64 + u64::from(index),
            coords,
        };
        let request = GlyphRequest {
            glyph: glyph_of(data, index, c),
            px: 14.0,
            x_offset,
            lcd: false,
            tone: 0,
        };
        r.rasterize(&font, &request)
    }

    fn total(image: &GlyphImage) -> u64 {
        image.data.iter().map(|&b| u64::from(b)).sum()
    }

    #[test]
    fn a_letter_is_a_mask_on_the_baseline() {
        let mut r = CoreTextRasterizer::default();
        let regular = pinned("JetBrainsMonoNerdFontMono-Regular.ttf");
        let h = draw(&mut r, &regular, 0, &[], 'H', 0.0).expect("H has pixels");
        assert_eq!(h.content, GlyphContent::Mask);
        assert_eq!(h.data.len(), (h.width * h.height) as usize);
        // JetBrains Mono's caps are 730/1000 em: 10.2 px at 14 px, plus the margin.
        assert!((10..=13).contains(&h.top), "{h:?}");
        assert!(
            (-1..=2).contains(&h.left) && (7..=12).contains(&h.width),
            "{} {}",
            h.left,
            h.width
        );
        assert!(h.data.contains(&255), "the stems cover whole pixels");
        assert!(
            draw(&mut r, &regular, 0, &[], ' ', 0.0).is_none(),
            "a space has no pixels"
        );
        assert_eq!(
            r.rasterize(
                &RasterFont {
                    data: &regular,
                    index: 0,
                    id: 1,
                    coords: &[]
                },
                &GlyphRequest {
                    glyph: 1,
                    px: 0.0,
                    x_offset: 0.0,
                    lcd: false,
                    tone: 0
                }
            ),
            None,
            "no size, no pixels"
        );
        r.set_hinting(false);
        assert!(!r.hinting());
    }

    #[test]
    fn bold_collections_and_variable_instances_draw_their_own_faces() {
        let mut r = CoreTextRasterizer::default();
        let regular = pinned("JetBrainsMonoNerdFontMono-Regular.ttf");
        let bold = pinned("JetBrainsMonoNerdFontMono-Bold.ttf");
        let thin = total(&draw(&mut r, &regular, 0, &[], 'H', 0.0).unwrap());
        let heavy = total(&draw(&mut r, &bold, 0, &[], 'H', 0.0).unwrap());
        assert!(heavy > thin * 11 / 10, "bold covers more: {heavy} > {thin}");
        // CoreText lists Thin first even though the axes default to another weight.
        let cantarell = pinned("variable/Cantarell-VF.otf");
        let default = total(&draw(&mut r, &cantarell, 0, &[], 'H', 0.0).unwrap());
        let explicit = total(&draw(&mut r, &cantarell, 0, &[0], 'H', 0.0).unwrap());
        assert_eq!(default, explicit, "no coordinates are the defaults");
        let thinnest = total(&draw(&mut r, &cantarell, 0, &[-16384], 'H', 0.0).unwrap());
        assert!(
            default > thinnest * 11 / 10,
            "the default is not the thinnest instance: {default} > {thinnest}"
        );
        let widest = total(&draw(&mut r, &cantarell, 0, &[16384], 'H', 0.0).unwrap());
        assert!(
            widest > default * 11 / 10,
            "the heaviest instance covers more: {widest} > {default}"
        );
        let menlo = load_face(Path::new("/System/Library/Fonts/Menlo.ttc")).unwrap();
        let upright = draw(&mut r, &menlo, 0, &[], 'H', 0.0).unwrap();
        let slanted = draw(&mut r, &menlo, 3, &[], 'H', 0.0).unwrap();
        assert_ne!(
            upright.data, slanted.data,
            "face 3 of the collection, Menlo Bold Italic"
        );
    }
}
