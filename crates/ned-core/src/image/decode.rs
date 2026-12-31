// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Decode to premultiplied RGBA8 so transparent pixels cannot bleed colour into edges
//! during area averaging or GPU sampling. The GPU handles raster enlargement.

use std::io::Cursor;
use std::ops::DerefMut;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use image::codecs::gif::GifDecoder;
use image::metadata::Orientation;
use image::{
    AnimationDecoder, DynamicImage, GrayImage, ImageBuffer, ImageDecoder, ImageFormat, ImageReader, Limits,
    RgbImage, Rgba, RgbaImage,
};
use jpeg_decoder::{CodingProcess, PixelFormat};
use ned_base::CancelToken;
use resvg::{tiny_skia, usvg};

use super::{Pixels, pixels};

/// The longest side of a decoded image in pixels, to fit adapters limited to 8192-pixel textures.
/// The renderer also checks the adapter's own texture limit.
pub const MAX_SIDE: u32 = 8192;

/// All frames share this limit. The texture cache has a separate 64 MB budget.
pub const MAX_IMAGE_BYTES: u64 = 32 * 1024 * 1024;

pub const MAX_FRAMES: usize = 512;

/// Bound the input before allocation. A small output can still require a full-size decode.
const MAX_INPUT_SIDE: u32 = 65_535;

const MAX_INPUT_ALLOC: u64 = 1024 * 1024 * 1024;

/// Even a tiny GIF can require a full canvas per frame before downscaling.
const MAX_CANVAS_BYTES: u64 = 256 * 1024 * 1024;

/// Limit composition work while allowing 512 frames at 1920 × 1080.
const MAX_CANVAS_WORK: u64 = 4 * 1024 * 1024 * 1024;

/// The fixed-point one of the resampling weights.
const ONE: u32 = 1 << 16;

/// Browsers display 0 or 10 ms GIF frames for 100 ms.
const MIN_DELAY: Duration = Duration::from_millis(20);

const DEFAULT_DELAY: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Format {
    Png,
    Jpeg,
    Gif,
    /// WebP (its first frame).
    WebP,
    /// SVG, rendered without its text (no font database).
    Svg,
}

impl Format {
    pub fn of_path(path: &Path) -> Option<Format> {
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        match ext.as_str() {
            "png" => Some(Format::Png),
            "jpg" | "jpeg" | "jpe" | "jfif" => Some(Format::Jpeg),
            "gif" => Some(Format::Gif),
            "webp" => Some(Format::WebP),
            "svg" => Some(Format::Svg),
            _ => None,
        }
    }

    /// SVG has no signature here. Use its file name.
    pub fn sniff(bytes: &[u8]) -> Option<Format> {
        if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            Some(Format::Png)
        } else if bytes.starts_with(b"\xff\xd8\xff") {
            Some(Format::Jpeg)
        } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
            Some(Format::Gif)
        } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
            Some(Format::WebP)
        } else {
            None
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Format::Png => "PNG",
            Format::Jpeg => "JPEG",
            Format::Gif => "GIF",
            Format::WebP => "WEBP",
            Format::Svg => "SVG",
        }
    }

    fn raster(self) -> Option<ImageFormat> {
        match self {
            Format::Png => Some(ImageFormat::Png),
            Format::Jpeg => Some(ImageFormat::Jpeg),
            Format::Gif => Some(ImageFormat::Gif),
            Format::WebP => Some(ImageFormat::WebP),
            Format::Svg => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Sizing {
    /// Keep the aspect ratio and never enlarge.
    Fit {
        width: u32,
        height: u32,
    },
    Scale(f32),
}

/// Natural dimensions include EXIF orientation and the requested rotation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Info {
    pub format: Format,
    pub width: u32,
    pub height: u32,
    pub frames: usize,
    /// The frame or canvas budget stopped playback before the end of the file.
    pub more_frames: bool,
}

#[derive(Clone, Debug)]
pub struct Frame {
    pub pixels: Arc<Pixels>,
    pub delay: Duration,
}

#[derive(Clone, Debug)]
pub struct Decoded {
    pub info: Info,
    /// The display size in pixels. The GPU enlarges smaller frames when zooming in on a raster
    /// picture or when the decode limits reduced the frame size.
    pub shown: (u32, u32),
    /// A successful decode always has at least one frame.
    pub frames: Vec<Frame>,
}

impl Decoded {
    pub fn bytes(&self) -> u64 {
        self.frames.iter().map(|f| f.pixels.bytes()).sum()
    }
}

/// PDF search hits blend ink and paper by pixel lightness, as in pdf-tools.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Mark {
    /// Its left, top, width and height, in the picture's own pixels (as stored, before its turns).
    pub rect: (u32, u32, u32, u32),
    pub paper: [u8; 3],
    pub ink: [u8; 3],
}

pub fn draw_marks(image: &mut RgbaImage, stored: (u32, u32), marks: &[Mark]) {
    paint_marks(image, stored, marks, false);
}

fn paint_marks(image: &mut RgbaImage, stored: (u32, u32), marks: &[Mark], premultiplied: bool) {
    let (w, h) = image.dimensions();
    if w == 0 || h == 0 {
        return;
    }
    let sx = f64::from(w) / f64::from(stored.0.max(1));
    let sy = f64::from(h) / f64::from(stored.1.max(1));
    let side = |at: u32, scale: f64, most: u32| ((f64::from(at) * scale).round() as u32).min(most);
    for mark in marks {
        let (x, y, mw, mh) = mark.rect;
        let (x0, y0) = (side(x, sx, w), side(y, sy, h));
        let (x1, y1) = (
            side(x.saturating_add(mw), sx, w),
            side(y.saturating_add(mh), sy, h),
        );
        for py in y0..y1 {
            for px in x0..x1 {
                let pixel = image.get_pixel_mut(px, py);
                let [r, g, b, a] = pixel.0;
                // On a premultiplied surface both the luminance and white point scale by alpha.
                let white = if premultiplied { u32::from(a) } else { 255 };
                // Rec. 601 luma weights.
                let light = (299 * u32::from(r) + 587 * u32::from(g) + 114 * u32::from(b)) / 1000;
                for c in 0..3 {
                    let (ink, paper) = (u32::from(mark.ink[c]), u32::from(mark.paper[c]));
                    pixel.0[c] = ((ink * white.saturating_sub(light) + paper * light.min(white)) / 255) as u8;
                }
            }
        }
    }
}

/// Reuse only an upright still PNG. Other images need a fresh decode with marks.
pub fn redraw_marks(clean: &Decoded, turns: u8, marks: &[Mark]) -> Option<Decoded> {
    let [frame] = clean.frames.as_slice() else {
        return None;
    };
    if !turns.is_multiple_of(4) || clean.info.format != Format::Png {
        return None;
    }
    let from = &frame.pixels;
    let mut image = RgbaImage::from_raw(from.width, from.height, from.rgba.to_vec())?;
    paint_marks(&mut image, (clean.info.width, clean.info.height), marks, true);
    Some(Decoded {
        info: clean.info,
        shown: clean.shown,
        frames: vec![Frame {
            pixels: Arc::new(pixels(image)),
            delay: Duration::ZERO,
        }],
    })
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum DecodeError {
    #[error("Unknown image format")]
    Unknown,
    #[error("Cannot decode the image: {0}")]
    Invalid(String),
    #[error("The image decoding was cancelled")]
    Cancelled,
}

/// `turns` counts clockwise quarter turns. The file signature takes precedence over `named`.
pub fn decode(
    bytes: &[u8],
    named: Option<Format>,
    sizing: Sizing,
    turns: u8,
    cancel: &CancelToken,
) -> Result<Decoded, DecodeError> {
    decode_marked(bytes, named, sizing, turns, &[], cancel)
}

/// Marks apply only to still raster formats. GIF and SVG ignore them.
pub fn decode_marked(
    bytes: &[u8],
    named: Option<Format>,
    sizing: Sizing,
    turns: u8,
    marks: &[Mark],
    cancel: &CancelToken,
) -> Result<Decoded, DecodeError> {
    let format = Format::sniff(bytes).or(named).ok_or(DecodeError::Unknown)?;
    match format {
        Format::Svg => svg(bytes, sizing, turns),
        Format::Gif => gif(bytes, sizing, turns, cancel),
        Format::Png | Format::Jpeg | Format::WebP => still(bytes, format, sizing, turns, marks, cancel),
    }
}

pub fn shown_size(natural: (u32, u32), sizing: Sizing) -> (u32, u32) {
    let (w, h) = (f64::from(natural.0.max(1)), f64::from(natural.1.max(1)));
    let scale = match sizing {
        Sizing::Fit { width, height } => fit_scale(natural, (width, height)),
        Sizing::Scale(factor) => f64::from(factor.max(0.0)),
    };
    (scaled((w * scale).round(), 1.0), scaled((h * scale).round(), 1.0))
}

pub(super) fn fit_scale(natural: (u32, u32), space: (u32, u32)) -> f64 {
    let ratio = |space: u32, side: u32| f64::from(space) / f64::from(side.max(1));
    ratio(space.0, natural.0).min(ratio(space.1, natural.1)).min(1.0)
}

pub fn decoded_size(natural: (u32, u32), shown: (u32, u32), count: usize, vector: bool) -> (u32, u32) {
    let natural = (natural.0.max(1), natural.1.max(1));
    let within_caps = |size: (u32, u32)| {
        size.0.max(size.1) <= MAX_SIDE && frame_bytes(size) * count.max(1) as u64 <= MAX_IMAGE_BYTES
    };
    // A raster shown at its natural size or larger decodes at exactly that size: the GPU enlarges it, and
    // a size derived from the shown one would be a pixel off and blur it.
    if !vector && shown.0 >= natural.0 && shown.1 >= natural.1 && within_caps(natural) {
        return natural;
    }
    let (w, h) = (f64::from(shown.0.max(1)), f64::from(shown.1.max(1)));
    let mut factor = 1.0_f64;
    if !vector {
        factor = factor.min(f64::from(natural.0) / w);
        factor = factor.min(f64::from(natural.1) / h);
    }
    factor = factor.min(f64::from(MAX_SIDE) / w.max(h));
    let budget = MAX_IMAGE_BYTES as f64 / (4.0 * count.max(1) as f64);
    factor = factor.min((budget / (w * h)).sqrt());
    (scaled(w, factor), scaled(h, factor))
}

fn scaled(side: f64, scale: f64) -> u32 {
    let side = (side * scale).floor();
    if side < 1.0 {
        1
    } else if side >= f64::from(u32::MAX) {
        u32::MAX
    } else {
        side as u32
    }
}

fn limits() -> Limits {
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_INPUT_SIDE);
    limits.max_image_height = Some(MAX_INPUT_SIDE);
    limits.max_alloc = Some(MAX_INPUT_ALLOC);
    limits
}

fn invalid(err: impl std::fmt::Display) -> DecodeError {
    DecodeError::Invalid(err.to_string())
}

fn check(cancel: &CancelToken) -> Result<(), DecodeError> {
    if cancel.is_cancelled() {
        Err(DecodeError::Cancelled)
    } else {
        Ok(())
    }
}

/// Downscaling comes before orientation and rotation because turning the smaller picture costs less.
fn still(
    bytes: &[u8],
    format: Format,
    sizing: Sizing,
    turns: u8,
    marks: &[Mark],
    cancel: &CancelToken,
) -> Result<Decoded, DecodeError> {
    let scaled = match format {
        Format::Jpeg => scaled_jpeg(bytes, sizing, turns),
        _ => None,
    };
    let (image, stored, orientation) = match scaled {
        Some(scaled) => scaled,
        None => whole(bytes, format)?,
    };
    check(cancel)?;
    let sizes = StillSizes::new(stored, orientation, sizing, turns);
    let mut drawn = fitted(image, sizes.decoded);
    if !marks.is_empty() {
        paint_marks(&mut drawn, stored, marks, true);
    }
    let mut image = DynamicImage::ImageRgba8(drawn);
    check(cancel)?;
    image.apply_orientation(orientation);
    Ok(Decoded {
        info: Info {
            format,
            width: sizes.natural.0,
            height: sizes.natural.1,
            frames: 1,
            more_frames: false,
        },
        shown: sizes.shown,
        frames: vec![Frame {
            pixels: Arc::new(pixels(turned(image.into_rgba8(), turns))),
            delay: Duration::ZERO,
        }],
    })
}

struct StillSizes {
    natural: (u32, u32),
    shown: (u32, u32),
    /// The size it is decoded at, as stored (before its orientation and turns).
    decoded: (u32, u32),
}

impl StillSizes {
    fn new(stored: (u32, u32), orientation: Orientation, sizing: Sizing, turns: u8) -> Self {
        let sideways = matches!(
            orientation,
            Orientation::Rotate90
                | Orientation::Rotate270
                | Orientation::Rotate90FlipH
                | Orientation::Rotate270FlipH
        ) != (turns % 2 == 1);
        let swap = |(w, h): (u32, u32)| if sideways { (h, w) } else { (w, h) };
        let natural = swap(stored);
        let shown = shown_size(natural, sizing);
        Self {
            natural,
            shown,
            decoded: swap(decoded_size(natural, shown, 1, false)),
        }
    }
}

fn whole(bytes: &[u8], format: Format) -> Result<(DynamicImage, (u32, u32), Orientation), DecodeError> {
    let mut reader =
        ImageReader::with_format(Cursor::new(bytes), format.raster().ok_or(DecodeError::Unknown)?);
    reader.limits(limits());
    let mut decoder = reader.into_decoder().map_err(invalid)?;
    let orientation = decoder.orientation().map_err(invalid)?;
    let image = DynamicImage::from_decoder(decoder).map_err(invalid)?;
    let stored = (image.width(), image.height());
    Ok((image, stored, orientation))
}

/// Use the smallest IDCT scale that covers the target. Lossless JPEGs need the fallback
/// because `jpeg-decoder` returns full-size planes even when it reports scaled dimensions.
/// Both JPEG decoders ignore ICC profiles.
fn scaled_jpeg(bytes: &[u8], sizing: Sizing, turns: u8) -> Option<(DynamicImage, (u32, u32), Orientation)> {
    let mut decoder = jpeg_decoder::Decoder::new(bytes);
    decoder.read_info().ok()?;
    let info = decoder.info()?;
    if info.coding_process == CodingProcess::Lossless {
        return None;
    }
    let stored = (u32::from(info.width), u32::from(info.height));
    let orientation = decoder
        .exif_data()
        .and_then(Orientation::from_exif_chunk)
        .unwrap_or(Orientation::NoTransforms);
    let size = StillSizes::new(stored, orientation, sizing, turns).decoded;
    let image = decoded_at_least(decoder, size)?;
    Some((image, stored, orientation))
}

/// IDCT scales are 1/8, 1/4, 1/2 and full size. Area averaging handles the rest.
fn decoded_at_least(mut decoder: jpeg_decoder::Decoder<&[u8]>, size: (u32, u32)) -> Option<DynamicImage> {
    let side = |length: u32| u16::try_from(length).unwrap_or(u16::MAX);
    // `scale` stops when either side reaches its target. Asking for one side at a time with the
    // other set to the maximum finds the smallest scale that covers both.
    let (_, height) = decoder.scale(side(size.0), u16::MAX).ok()?;
    if u32::from(height) < size.1 {
        decoder.scale(u16::MAX, side(size.1)).ok()?;
    }
    let pixels = on_this_thread(|| decoder.decode()).ok()?;
    let info = decoder.info()?;
    let (w, h) = (u32::from(info.width), u32::from(info.height));
    // `from_raw` accepts extra bytes. Checking the exact length avoids displaying a cropped image
    // when the pixels don't match the dimensions reported by `jpeg-decoder`.
    let area = usize::from(info.width) * usize::from(info.height);
    let fits = |channels: usize| pixels.len() == area * channels;
    match info.pixel_format {
        PixelFormat::L8 if fits(1) => GrayImage::from_raw(w, h, pixels).map(DynamicImage::ImageLuma8),
        PixelFormat::RGB24 if fits(3) => RgbImage::from_raw(w, h, pixels).map(DynamicImage::ImageRgb8),
        PixelFormat::CMYK32 if fits(4) => {
            RgbImage::from_raw(w, h, cmyk_to_rgb(&pixels)).map(DynamicImage::ImageRgb8)
        }
        _ => None,
    }
}

/// `jpeg-decoder` already undoes Adobe inversion and converts YCCK to CMYK.
fn cmyk_to_rgb(cmyk: &[u8]) -> Vec<u8> {
    let times = |a: u8, b: u8| ((u32::from(a) * u32::from(b) + 127) / 255) as u8;
    cmyk.as_chunks::<4>()
        .0
        .iter()
        .flat_map(|&[c, m, y, k]| [c, m, y].map(|ink| times(255 - ink, 255 - k)))
        .collect()
}

/// A decode has one CPU permit. Rayon's global pool would bypass that limit and thread priorities.
/// Reuse the current thread's pool if it already belongs to one.
fn on_this_thread<T: Send>(f: impl FnOnce() -> T + Send) -> T {
    thread_local! {
        static ALONE: Option<rayon::ThreadPool> = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .use_current_thread()
            .build()
            .ok();
    }
    ALONE.with(|pool| match pool {
        Some(pool) => pool.install(f),
        None => f(),
    })
}

/// Resampling opaque RGB directly avoids a full-size RGBA copy.
fn fitted(image: DynamicImage, size: (u32, u32)) -> RgbaImage {
    let natural = (image.width(), image.height());
    if image.color().has_alpha() {
        let mut rgba = image.into_rgba8();
        premultiply(&mut rgba);
        if natural == size {
            rgba
        } else {
            resampled(rgba.as_raw(), natural, 4, size)
        }
    } else {
        resampled(image.into_rgb8().as_raw(), natural, 3, size)
    }
}

fn premultiply(rgba: &mut [u8]) {
    for pixel in rgba.as_chunks_mut::<4>().0 {
        let alpha = u32::from(pixel[3]);
        if alpha < 255 {
            for c in &mut pixel[..3] {
                *c = ((u32::from(*c) * alpha + 127) / 255) as u8;
            }
        }
    }
}

/// Input must be opaque RGB or premultiplied RGBA.
fn resampled(src: &[u8], size: (u32, u32), channels: usize, to: (u32, u32)) -> RgbaImage {
    let sw = size.0 as usize;
    let (dw, dh) = (to.0.clamp(1, size.0.max(1)), to.1.clamp(1, size.1.max(1)));
    let (rows, cols) = (taps(size.1, dh), taps(size.0, dw));
    let stride = sw * channels;
    let mut out = vec![0_u8; dw as usize * dh as usize * 4];
    let mut sums = vec![0_u32; stride];
    // A row averaged down, with 8 more bits than a byte so that the second pass rounds only once.
    let mut row = vec![0_u16; stride];
    for ((first, weights), out_row) in rows.iter().zip(out.chunks_exact_mut(dw as usize * 4)) {
        sums.fill(0);
        for (k, weight) in weights.iter().enumerate() {
            let Some(src_row) = src.get((first + k) * stride..(first + k + 1) * stride) else {
                break;
            };
            for (sum, v) in sums.iter_mut().zip(src_row) {
                *sum += weight * u32::from(*v);
            }
        }
        for (r, sum) in row.iter_mut().zip(&sums) {
            *r = ((sum + 128) >> 8) as u16;
        }
        for ((first, weights), pixel) in cols.iter().zip(out_row.as_chunks_mut::<4>().0) {
            let mut acc = [0_u32; 4];
            for (k, weight) in weights.iter().enumerate() {
                let at = (first + k) * channels;
                for (a, v) in acc.iter_mut().zip(&row[at..at + channels]) {
                    *a += weight * u32::from(*v);
                }
            }
            for (p, a) in pixel.iter_mut().zip(acc) {
                *p = ((a + (1 << 23)) >> 24) as u8;
            }
            if channels == 3 {
                pixel[3] = 255;
            }
        }
    }
    RgbaImage::from_raw(dw, dh, out).unwrap_or_else(|| RgbaImage::new(1, 1))
}

/// Each output sample has a starting input index and weights summing to [`ONE`].
fn taps(from: u32, to: u32) -> Vec<(usize, Vec<u32>)> {
    let scale = f64::from(from) / f64::from(to.max(1));
    (0..to)
        .map(|i| {
            let (left, right) = (f64::from(i) * scale, f64::from(i + 1) * scale);
            let first = left.floor() as u32;
            let end = (right.ceil() as u32).clamp(first + 1, from.max(first + 1));
            // Round shared edges once so even a large reduction sums to exactly ONE.
            let mut previous = 0;
            let weights = (first..end)
                .map(|j| {
                    let edge = if j + 1 == end {
                        ONE
                    } else {
                        ((f64::from(j + 1) - left) / scale * f64::from(ONE)).round() as u32
                    };
                    let weight = edge - previous;
                    previous = edge;
                    weight
                })
                .collect();
            (first as usize, weights)
        })
        .collect()
}

fn gif(bytes: &[u8], sizing: Sizing, turns: u8, cancel: &CancelToken) -> Result<Decoded, DecodeError> {
    let mut decoder = GifDecoder::new(Cursor::new(bytes)).map_err(invalid)?;
    decoder.set_limits(limits()).map_err(invalid)?;
    let canvas = decoder.dimensions();
    let limit = gif_frame_limit(canvas)?;
    let frames = decoder.into_frames().map(|frame| {
        let frame = frame.map_err(invalid)?;
        let (numer, denom) = frame.delay().numer_denom_ms();
        let delay = Duration::from_micros(u64::from(numer) * 1000 / u64::from(denom.max(1)));
        let delay = if delay < MIN_DELAY { DEFAULT_DELAY } else { delay };
        Ok((frame.into_buffer(), delay))
    });
    let mut decoded = animation(frames, limit, canvas, sizing, turns, cancel)?;
    if decoded.info.frames == limit {
        decoded.info.more_frames = gif_descriptor(bytes, limit, cancel).is_some();
        check(cancel)?;
    }
    Ok(decoded)
}

fn gif_frame_limit(canvas: (u32, u32)) -> Result<usize, DecodeError> {
    let bytes = frame_bytes(canvas);
    if bytes > MAX_CANVAS_BYTES {
        return Err(DecodeError::Invalid(format!(
            "the GIF's canvas of {}x{} is too large",
            canvas.0, canvas.1
        )));
    }
    Ok(MAX_FRAMES.min(usize::try_from(MAX_CANVAS_WORK / bytes.max(1)).unwrap_or(usize::MAX)))
}

/// Locate the next image descriptor without composing its canvas. Skip colour tables
/// and length-prefixed data so a separator in a comment or compressed bytes cannot count.
fn gif_descriptor<'a>(bytes: &'a [u8], mut skip: usize, cancel: &CancelToken) -> Option<&'a [u8; 10]> {
    let palette = |flags: u8| {
        if flags & 0x80 == 0 {
            0
        } else {
            6usize << (flags & 7)
        }
    };
    let mut rest = bytes.get(13 + palette(*bytes.get(10)?)..)?;
    loop {
        rest = match *rest.first()? {
            0x21 => rest.get(2..)?, // Extension and label.
            0x2c => {
                let (descriptor, data) = rest.split_first_chunk::<10>()?;
                if skip == 0 {
                    return Some(descriptor);
                }
                skip -= 1;
                data.get(palette(descriptor[9]) + 1..)? // Local palette and LZW code size.
            }
            _ => return None,
        };
        loop {
            cancel.check().ok()?;
            let (&len, data) = rest.split_first()?;
            rest = data.get(usize::from(len)..)?;
            if len == 0 {
                break;
            }
        }
    }
}

/// Shrink each frame before composing the next so only one full canvas is needed at a time.
/// Generic storage lets tests count live canvases.
fn animation<C>(
    mut frames: impl Iterator<Item = Result<(ImageBuffer<Rgba<u8>, C>, Duration), DecodeError>>,
    limit: usize,
    canvas: (u32, u32),
    sizing: Sizing,
    turns: u8,
    cancel: &CancelToken,
) -> Result<Decoded, DecodeError>
where
    C: DerefMut<Target = [u8]> + Into<Vec<u8>>,
{
    let natural = turned_size(canvas, turns);
    let shown = shown_size(natural, sizing);
    let mut size = decoded_size(natural, shown, 1, false);
    let mut kept: Vec<(RgbaImage, Duration)> = Vec::new();
    while kept.len() < limit {
        check(cancel)?;
        let Some(frame) = frames.next() else { break };
        let (mut whole, delay) = frame?;
        premultiply(&mut whole);
        let unturned = turned_size(size, turns);
        let small = if unturned == canvas {
            let (w, h) = whole.dimensions();
            RgbaImage::from_raw(w, h, whole.into_raw().into())
                .ok_or_else(|| invalid("a frame is cut short"))?
        } else {
            resampled(&whole, canvas, 4, unturned)
        };
        kept.push((turned(small, turns), delay));
        if frame_bytes(size) * kept.len() as u64 > MAX_IMAGE_BYTES {
            // Room for twice as many: a frame is shrunk again at most once per doubling.
            size = decoded_size(natural, shown, kept.len() * 2, false);
            for (image, _) in &mut kept {
                *image = resampled(image.as_raw(), image.dimensions(), 4, size);
            }
        }
    }
    if kept.is_empty() {
        return Err(DecodeError::Invalid("the GIF has no frame".to_owned()));
    }
    let count = kept.len();
    let frames = kept
        .into_iter()
        .map(|(image, delay)| Frame {
            pixels: Arc::new(pixels(image)),
            delay: if count > 1 { delay } else { Duration::ZERO },
        })
        .collect();
    Ok(Decoded {
        info: Info {
            format: Format::Gif,
            width: natural.0,
            height: natural.1,
            frames: count,
            more_frames: false,
        },
        shown,
        frames,
    })
}

fn frame_bytes((w, h): (u32, u32)) -> u64 {
    u64::from(w) * u64::from(h) * 4
}

pub(super) fn turned_size((w, h): (u32, u32), turns: u8) -> (u32, u32) {
    if turns % 2 == 1 { (h, w) } else { (w, h) }
}

fn svg(bytes: &[u8], sizing: Sizing, turns: u8) -> Result<Decoded, DecodeError> {
    let tree = usvg::Tree::from_data(bytes, &svg_options()).map_err(invalid)?;
    let size = tree.size();
    let stored = (
        scaled(f64::from(size.width()), 1.0),
        scaled(f64::from(size.height()), 1.0),
    );
    // Fit the rotated dimensions to the window, then render in the SVG's original orientation.
    let natural = turned_size(stored, turns);
    let shown = shown_size(natural, sizing);
    let (w, h) = turned_size(decoded_size(natural, shown, 1, true), turns);
    let mut pixmap = tiny_skia::Pixmap::new(w, h).ok_or_else(|| invalid("the SVG has no area"))?;
    let transform = tiny_skia::Transform::from_scale(
        w as f32 / stored.0.max(1) as f32,
        h as f32 / stored.1.max(1) as f32,
    );
    resvg::render(&tree, transform, &mut pixmap.as_mut());
    // tiny-skia's pixels are premultiplied RGBA8 already.
    let image =
        RgbaImage::from_raw(w, h, pixmap.take()).ok_or_else(|| invalid("the SVG's pixels do not fit"))?;
    Ok(Decoded {
        info: Info {
            format: Format::Svg,
            width: natural.0,
            height: natural.1,
            frames: 1,
            more_frames: false,
        },
        shown,
        frames: vec![Frame {
            pixels: Arc::new(pixels(turned(image, turns))),
            delay: Duration::ZERO,
        }],
    })
}

/// Allow embedded data only. The default resolver bypasses the VFS and can block on a FIFO
/// or read an unbounded device into memory.
fn svg_options() -> usvg::Options<'static> {
    let mut options = usvg::Options::default();
    options.image_href_resolver.resolve_string = Box::new(|_, _| None);
    options
}

fn turned(image: RgbaImage, turns: u8) -> RgbaImage {
    match turns % 4 {
        1 => image::imageops::rotate90(&image),
        2 => image::imageops::rotate180(&image),
        3 => image::imageops::rotate270(&image),
        _ => image,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::GenericImageView;

    fn never() -> CancelToken {
        CancelToken::never()
    }

    #[test]
    fn the_caps_bound_every_decoded_size() {
        let (w, h) = decoded_size((40_000, 30_000), (40_000, 30_000), 1, false);
        assert!(w <= MAX_SIDE && h <= MAX_SIDE);
        assert!(u64::from(w) * u64::from(h) * 4 <= MAX_IMAGE_BYTES);
        assert_eq!(
            decoded_size((40, 20), (80, 40), 1, false),
            (40, 20),
            "a raster is never enlarged"
        );
        assert_eq!(
            decoded_size((40, 20), (80, 40), 1, true),
            (80, 40),
            "a vector is drawn at its size"
        );
        let (w, h) = decoded_size((1000, 1000), (1000, 1000), 100, false);
        assert!(
            u64::from(w) * u64::from(h) * 4 * 100 <= MAX_IMAGE_BYTES,
            "frames share the cap"
        );
    }

    #[test]
    fn transparent_pixels_do_not_bleed_into_their_neighbours() {
        let image = RgbaImage::from_raw(2, 1, vec![255, 0, 0, 255, 0, 255, 0, 0]).unwrap();
        let mut png = Cursor::new(Vec::new());
        image.write_to(&mut png, ImageFormat::Png).unwrap();
        let fit = Sizing::Fit { width: 1, height: 1 };
        let decoded = decode(png.get_ref(), None, fit, 0, &never()).unwrap();
        assert_eq!(
            &decoded.frames[0].pixels.rgba[..],
            &[128, 0, 0, 128],
            "half-covered red, premultiplied"
        );
    }

    /// Each frame changes just one pixel, so even a huge canvas takes few bytes on disk.
    fn sparse_gif(side: u16, frames: u16) -> Vec<u8> {
        let mut out = b"GIF89a".to_vec();
        out.extend(side.to_le_bytes());
        out.extend(side.to_le_bytes());
        out.extend([0x80, 0, 0, 0, 0, 0, 255, 255, 255]);
        for i in 0..frames {
            out.extend([0x21, 0xf9, 4, 0x04, 5, 0, 0, 0]);
            out.push(0x2c);
            out.extend((i % side).to_le_bytes());
            out.extend([0, 0, 1, 0, 1, 0, 0]);
            out.extend([2, 2, if i % 2 == 0 { 0x44 } else { 0x4c }, 0x01, 0]);
        }
        out.push(0x3b);
        out
    }

    struct Counted(Vec<u8>, std::rc::Rc<std::cell::Cell<usize>>);

    impl std::ops::Deref for Counted {
        type Target = [u8];
        fn deref(&self) -> &[u8] {
            &self.0
        }
    }

    impl DerefMut for Counted {
        fn deref_mut(&mut self) -> &mut [u8] {
            &mut self.0
        }
    }

    impl Drop for Counted {
        fn drop(&mut self) {
            self.1.set(self.1.get() - 1);
        }
    }

    impl From<Counted> for Vec<u8> {
        fn from(mut counted: Counted) -> Vec<u8> {
            std::mem::take(&mut counted.0)
        }
    }

    #[test]
    fn the_frame_count_marks_only_a_truncated_animation() {
        for extra in [0, 1] {
            let gif = sparse_gif(2, u16::try_from(MAX_FRAMES + extra).unwrap());
            let decoded = decode(&gif, None, Sizing::Scale(1.0), 0, &never()).unwrap();
            assert_eq!(decoded.info.frames, MAX_FRAMES);
            assert_eq!(decoded.info.more_frames, extra != 0);
        }
        let mut gif = sparse_gif(2, u16::try_from(MAX_FRAMES).unwrap());
        gif.pop();
        gif.extend([0x21, 0xfe, 1, 0x2c, 0, 0x3b]); // A comment containing a separator.
        let decoded = decode(&gif, None, Sizing::Scale(1.0), 0, &never()).unwrap();
        assert!(!decoded.info.more_frames);
        gif.pop();
        gif.extend([0x2c, 0, 0, 0, 0, 1, 0, 1, 0, 0, 0xff]); // Invalid LZW code size.
        let decoded = decode(&gif, None, Sizing::Scale(1.0), 0, &never()).unwrap();
        assert!(decoded.info.more_frames);
        assert_eq!(decoded.frames.len(), MAX_FRAMES);
    }

    #[test]
    fn neither_gif_budget_requests_a_canvas_beyond_the_limit() {
        for (canvas, expected) in [((1, 1), MAX_FRAMES), ((8192, 8192), 16)] {
            let limit = gif_frame_limit(canvas).unwrap();
            assert_eq!(limit, expected);
            // Stand in for full canvases with single pixels.
            let frames = (0..limit)
                .map(|_| Ok((RgbaImage::new(1, 1), DEFAULT_DELAY)))
                .chain(std::iter::once(Err(invalid("bad next frame"))));
            let decoded = animation(frames, limit, (1, 1), Sizing::Scale(1.0), 0, &never()).unwrap();
            assert_eq!(decoded.frames.len(), limit);
        }
    }

    #[test]
    fn an_animation_holds_one_canvas_at_a_time() {
        let alive = std::rc::Rc::new(std::cell::Cell::new(0));
        let mut most = 0;
        let canvas = (400, 400);
        let frames = (0..60).map(|_| {
            alive.set(alive.get() + 1);
            most = most.max(alive.get());
            let storage = Counted(vec![255; 400 * 400 * 4], std::rc::Rc::clone(&alive));
            let image = ImageBuffer::from_raw(canvas.0, canvas.1, storage).unwrap();
            Ok((image, Duration::from_millis(50)))
        });
        let fit = Sizing::Fit {
            width: 50,
            height: 50,
        };
        let decoded = animation(frames, gif_frame_limit(canvas).unwrap(), canvas, fit, 1, &never()).unwrap();
        assert_eq!((decoded.info.frames, decoded.frames.len()), (60, 60));
        assert_eq!(most, 1, "canvases alive at once");
        assert_eq!(alive.get(), 0);
        let gif = sparse_gif(40, 3);
        let decoded = decode(&gif, None, fit, 0, &never()).unwrap();
        assert_eq!(decoded.frames.len(), 3, "a real GIF goes the same way");
    }

    #[test]
    fn an_animation_with_a_huge_canvas_is_refused() {
        let gif = sparse_gif(u16::MAX, 2);
        let err = decode(&gif, None, Sizing::Scale(1.0), 0, &never()).unwrap_err();
        assert!(
            matches!(&err, DecodeError::Invalid(why) if why.contains("canvas")),
            "{err}"
        );
    }

    #[test]
    fn an_svg_draws_the_pictures_it_holds_not_the_files_it_links() {
        let linked = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/data/images/gradient.png"
        );
        let svg = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="2" height="1"><image xlink:href="data:image/png;base64,{RED}" width="1" height="1"/><image xlink:href="{linked}" x="1" width="1" height="1"/></svg>"#
        );
        let decoded = decode(svg.as_bytes(), Some(Format::Svg), Sizing::Scale(1.0), 0, &never()).unwrap();
        let rgba = &decoded.frames[0].pixels.rgba;
        assert_eq!(&rgba[..4], &[255, 0, 0, 255], "the picture inside it");
        assert_eq!(
            &rgba[4..8],
            &[0, 0, 0, 0],
            "no file is read (a FIFO's name would block for good)"
        );
    }

    /// A 1 × 1 opaque red PNG.
    const RED: &str =
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";

    fn gradient_jpeg(w: u32, h: u32) -> Vec<u8> {
        let image = image::RgbImage::from_fn(w, h, |x, y| {
            image::Rgb([(x * 255 / w) as u8, (y * 255 / h) as u8, 160])
        });
        let mut out = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 95)
            .encode_image(&image)
            .unwrap();
        out
    }

    fn whole_fitted(bytes: &[u8], size: (u32, u32)) -> RgbaImage {
        let (image, _, orientation) = whole(bytes, Format::Jpeg).unwrap();
        let mut image = DynamicImage::ImageRgba8(fitted(image, size));
        image.apply_orientation(orientation);
        image.into_rgba8()
    }

    fn assert_close(decoded: &Decoded, expected: &RgbaImage, tolerance: u8, what: &str) {
        let pixels = &decoded.frames[0].pixels;
        assert_eq!((pixels.width, pixels.height), expected.dimensions(), "{what}");
        let worst = pixels
            .rgba
            .iter()
            .zip(expected.as_raw())
            .map(|(a, b)| a.abs_diff(*b))
            .max()
            .unwrap_or(0);
        assert!(worst <= tolerance, "{what}: a channel is {worst} off");
    }

    #[test]
    fn a_jpeg_at_each_eighth_looks_like_its_full_decode() {
        let jpeg = gradient_jpeg(256, 192);
        for side in [32, 64, 128, 256] {
            let size = (side, side * 3 / 4);
            let fit = Sizing::Fit {
                width: size.0,
                height: size.1,
            };
            let (scaled, natural, _) = scaled_jpeg(&jpeg, fit, 0).unwrap();
            assert_eq!(natural, (256, 192));
            assert_eq!((scaled.width(), scaled.height()), size, "decoded at an eighth");
            let decoded = decode(&jpeg, None, fit, 0, &never()).unwrap();
            assert_eq!((decoded.info.width, decoded.info.height), (256, 192));
            assert_close(&decoded, &whole_fitted(&jpeg, size), 6, &format!("{size:?}"));
        }
    }

    #[test]
    fn progressive_and_cmyk_jpegs_match_the_full_decode() {
        let progressive = include_bytes!("../../../../tests/data/images/progressive.jpg");
        let cmyk = include_bytes!("../../../../tests/data/images/cmyk.jpg");
        let fit = |width, height| Sizing::Fit { width, height };
        let (scaled, _, _) = scaled_jpeg(progressive, fit(16, 12), 0).unwrap();
        assert_eq!(scaled.dimensions(), (16, 12));
        assert!(scaled_jpeg(cmyk, Sizing::Scale(1.0), 0).is_some());
        for (name, jpeg, sizing, size, tolerance) in [
            ("progressive", &progressive[..], fit(16, 12), (16, 12), 10),
            ("CMYK", &cmyk[..], Sizing::Scale(1.0), (64, 48), 1),
            ("CMYK half", &cmyk[..], fit(32, 24), (32, 24), 6),
        ] {
            let decoded = decode(jpeg, None, sizing, 0, &never()).unwrap();
            assert_close(&decoded, &whole_fitted(jpeg, size), tolerance, name);
        }
    }

    #[test]
    fn a_jpeg_jpeg_decoder_refuses_decodes_as_before() {
        let jpeg = gradient_jpeg(64, 48);
        let cut = &jpeg[..jpeg.len() * 2 / 3];
        let fit = Sizing::Fit {
            width: 32,
            height: 24,
        };
        assert!(
            scaled_jpeg(cut, fit, 0).is_none(),
            "jpeg-decoder wants the whole file"
        );
        let decoded = decode(cut, None, fit, 0, &never()).unwrap();
        assert_close(&decoded, &whole_fitted(cut, (32, 24)), 0, "the image crate's");
    }

    #[test]
    fn a_lossless_jpeg_keeps_the_image_crates_path() {
        let jpeg = include_bytes!("../../../../tests/data/images/lossless.jpg");
        let fit = Sizing::Fit {
            width: 16,
            height: 12,
        };
        for sizing in [fit, Sizing::Scale(1.0)] {
            assert!(scaled_jpeg(jpeg, sizing, 0).is_none(), "{sizing:?}");
            assert_eq!(
                decode(jpeg, None, sizing, 0, &never()).err(),
                whole(jpeg, Format::Jpeg).err(),
                "{sizing:?}"
            );
        }
        assert!(decoded_at_least(jpeg_decoder::Decoder::new(&jpeg[..]), (16, 12)).is_none());
    }
}
