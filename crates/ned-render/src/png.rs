// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Tag offscreen pixels as sRGB so PNG viewers don't convert them twice.

use std::fmt;
use std::fs;
use std::io::{self, Cursor};
use std::path::Path;

use ned_base::{ErrorKind, Kinded};

/// An RGBA8 image, rows top to bottom, sRGB-encoded.
#[derive(Clone, PartialEq, Eq)]
pub struct Image {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
}

impl fmt::Debug for Image {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Image")
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PngError {
    #[error("the image is too large")]
    TooLarge,
    #[error("expected {expected} bytes of pixels, got {got}")]
    Size { expected: usize, got: usize },
    #[error("cannot encode the png: {0}")]
    Encode(String),
    #[error("cannot decode the png: {0}")]
    Decode(String),
    #[error(transparent)]
    Io(#[from] io::Error),
}

impl Kinded for PngError {
    fn kind(&self) -> ErrorKind {
        match self {
            PngError::TooLarge | PngError::Size { .. } | PngError::Decode(_) => ErrorKind::InvalidArgument,
            PngError::Encode(_) => ErrorKind::Internal,
            PngError::Io(err) => ErrorKind::of_io(err),
        }
    }
}

// A square 16K RGBA texture already needs a GiB. Check the product before
// allocating, especially for a diff of a wide image and a tall one.
fn pixel_bytes(width: u32, height: u32) -> Result<usize, PngError> {
    let pixels = u64::from(width) * u64::from(height);
    if pixels > 16_384 * 16_384 {
        return Err(PngError::TooLarge);
    }
    Ok(pixels as usize * 4)
}

impl Image {
    /// Expects tightly packed RGBA8 rows.
    pub fn from_rgba(width: u32, height: u32, pixels: Vec<u8>) -> Result<Image, PngError> {
        let expected = pixel_bytes(width, height)?;
        if pixels.len() != expected {
            return Err(PngError::Size {
                expected,
                got: pixels.len(),
            });
        }
        Ok(Image {
            width,
            height,
            pixels,
        })
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn pixels(&self) -> &[u8] {
        &self.pixels
    }

    /// The pixel at `(x, y)`; transparent black outside the image.
    pub fn pixel(&self, x: u32, y: u32) -> [u8; 4] {
        if x >= self.width || y >= self.height {
            return [0; 4];
        }
        let i = (y as usize * self.width as usize + x as usize) * 4;
        [
            self.pixels[i],
            self.pixels[i + 1],
            self.pixels[i + 2],
            self.pixels[i + 3],
        ]
    }

    pub fn encode_png(&self) -> Result<Vec<u8>, PngError> {
        let mut out = Vec::new();
        let mut encoder = png::Encoder::new(&mut out, self.width, self.height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_source_srgb(png::SrgbRenderingIntent::Perceptual);
        let mut writer = encoder
            .write_header()
            .map_err(|e| PngError::Encode(e.to_string()))?;
        writer
            .write_image_data(&self.pixels)
            .map_err(|e| PngError::Encode(e.to_string()))?;
        writer.finish().map_err(|e| PngError::Encode(e.to_string()))?;
        Ok(out)
    }

    /// Decodes a PNG file's bytes (8-bit RGB or RGBA after palette and bit-depth expansion).
    pub fn decode_png(bytes: &[u8]) -> Result<Image, PngError> {
        let decode = |e: png::DecodingError| PngError::Decode(e.to_string());
        let mut decoder = png::Decoder::new(Cursor::new(bytes));
        decoder.set_transformations(png::Transformations::normalize_to_color8());
        let mut reader = decoder.read_info().map_err(decode)?;
        pixel_bytes(reader.info().width, reader.info().height)?;
        let size = reader
            .output_buffer_size()
            .ok_or_else(|| PngError::Decode("the image is too large".into()))?;
        let mut buf = vec![0; size];
        let info = reader.next_frame(&mut buf).map_err(decode)?;
        buf.truncate(info.buffer_size());
        let pixels = match info.color_type {
            png::ColorType::Rgba => buf,
            png::ColorType::Rgb => buf
                .as_chunks::<3>()
                .0
                .iter()
                .flat_map(|[r, g, b]| [*r, *g, *b, 0xff])
                .collect(),
            other => return Err(PngError::Decode(format!("unsupported colour type {other:?}"))),
        };
        Image::from_rgba(info.width, info.height, pixels)
    }

    pub fn write_png(&self, path: &Path) -> Result<(), PngError> {
        fs::write(path, self.encode_png()?).map_err(PngError::Io)
    }

    pub fn read_png(path: &Path) -> Result<Image, PngError> {
        Image::decode_png(&fs::read(path).map_err(PngError::Io)?)
    }
}

/// The name lavapipe's adapter gives itself: the goldens are blessed on it.
const GOLDENS_ADAPTER: &str = "llvmpipe";

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tolerance {
    /// The largest per-channel difference any pixel may have.
    pub max_delta: u8,
    /// The share of pixels that may differ by more than `rounding`.
    pub max_fraction: f64,
    /// Rounded pixels still have to meet `max_delta` in every channel.
    pub rounding: u8,
}

impl Default for Tolerance {
    fn default() -> Self {
        Self {
            max_delta: 2,
            max_fraction: 0.001,
            rounding: 0,
        }
    }
}

impl Tolerance {
    /// Other adapters may round a blend differently from lavapipe, which produces the goldens.
    pub fn for_adapter(adapter: &str) -> Tolerance {
        let rounding = u8::from(!adapter.to_ascii_lowercase().contains(GOLDENS_ADAPTER));
        Tolerance {
            rounding,
            ..Tolerance::default()
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Comparison {
    pub same_size: bool,
    /// Pixels differing in any channel, by any amount.
    pub differing: usize,
    /// Of those, the pixels within the tolerance's rounding in every channel.
    pub rounded: usize,
    /// Pixels differing by more than the tolerance's delta in some channel.
    pub beyond: usize,
    pub total: usize,
    pub max_delta: u8,
    pub passes: bool,
}

/// If the sizes differ, the counts are zero.
pub fn compare(expected: &Image, actual: &Image, tolerance: &Tolerance) -> Comparison {
    if (expected.width, expected.height) != (actual.width, actual.height) {
        return Comparison {
            same_size: false,
            passes: false,
            differing: 0,
            rounded: 0,
            beyond: 0,
            total: 0,
            max_delta: 0,
        };
    }
    let (mut differing, mut rounded, mut beyond) = (0, 0, 0);
    let mut max_delta = 0;
    for (e, a) in expected
        .pixels
        .as_chunks::<4>()
        .0
        .iter()
        .zip(actual.pixels.as_chunks::<4>().0)
    {
        let delta = channel_delta(e, a);
        max_delta = max_delta.max(delta);
        differing += usize::from(delta > 0);
        rounded += usize::from(delta > 0 && delta <= tolerance.rounding);
        beyond += usize::from(delta > tolerance.max_delta);
    }
    let total = expected.pixels.len() / 4;
    Comparison {
        passes: beyond == 0 && (differing - rounded) as f64 <= total as f64 * tolerance.max_fraction,
        same_size: true,
        differing,
        rounded,
        beyond,
        total,
        max_delta,
    }
}

/// Differences beyond the tolerance's delta in red, other differences in amber, over a dimmed copy
/// of `expected`. The diff uses the larger width and the larger height when the sizes differ.
/// These combined dimensions can exceed the image limit.
pub fn diff_image(expected: &Image, actual: &Image, tolerance: &Tolerance) -> Result<Image, PngError> {
    let width = expected.width.max(actual.width);
    let height = expected.height.max(actual.height);
    let mut pixels = Vec::with_capacity(pixel_bytes(width, height)?);
    for y in 0..height {
        for x in 0..width {
            let e = expected.pixel(x, y);
            let delta = channel_delta(&e, &actual.pixel(x, y));
            if delta > tolerance.max_delta {
                pixels.extend_from_slice(&[0xff, 0, 0, 0xff]);
            } else if delta > 0 {
                pixels.extend_from_slice(&[0xff, 0xbf, 0, 0xff]);
            } else {
                pixels.extend_from_slice(&[e[0] / 3, e[1] / 3, e[2] / 3, 0xff]);
            }
        }
    }
    Ok(Image {
        width,
        height,
        pixels,
    })
}

fn channel_delta(a: &[u8; 4], b: &[u8; 4]) -> u8 {
    a.iter().zip(b).map(|(a, b)| a.abs_diff(*b)).max().unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(width: u32, height: u32, rgba: [u8; 4]) -> Image {
        Image::from_rgba(width, height, rgba.repeat(width as usize * height as usize)).unwrap()
    }

    #[test]
    fn oversized_pixel_products_are_rejected_before_allocating() {
        assert!(matches!(
            Image::from_rgba(1 << 31, 1 << 31, vec![]),
            Err(PngError::TooLarge)
        ));
        let wide = solid(65_536, 1, [0; 4]);
        let tall = solid(1, 65_536, [0; 4]);
        assert!(matches!(
            diff_image(&wide, &tall, &Tolerance::default()),
            Err(PngError::TooLarge)
        ));
    }
}
