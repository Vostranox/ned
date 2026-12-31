// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Compare rendered PNGs with goldens blessed on lavapipe. Adapters may round blends
//! differently, and even lavapipe versions can disagree on filtered textures.

use std::collections::HashSet;
use std::fs;
use std::io::Cursor;
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};

use super::write_file;

/// A single channel beyond this limit fails the image, regardless of the pixel count.
pub(super) const CHANNEL_TOLERANCE: u8 = 2;

/// At most one pixel in this many may differ beyond the adapter's rounding (0.1 %).
pub(super) const PIXELS_PER_DIFFERENCE: usize = 1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Rounding {
    None,
    OffByOne,
}

impl Rounding {
    pub(super) fn for_scene(adapter: &str, filtered_images: bool) -> Rounding {
        if !filtered_images
            && adapter
                .to_ascii_lowercase()
                .contains(super::render::LAVAPIPE_ADAPTER)
        {
            Rounding::None
        } else {
            Rounding::OffByOne
        }
    }

    fn delta(self) -> u8 {
        match self {
            Rounding::None => 0,
            Rounding::OffByOne => 1,
        }
    }
}

/// One cell of the pinned font at scale 1 models a changed glyph or moved cursor.
const CELL: (u32, u32) = (8, 20);

pub(super) const DIFF_BEYOND: [u8; 4] = [255, 0, 0, 255];

pub(super) const DIFF_WITHIN: [u8; 4] = [255, 176, 0, 255];

/// An 8-bit RGBA image, rows from the top. Invariant: at least one pixel, and four bytes per pixel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Image {
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) rgba: Vec<u8>,
}

impl Image {
    pub(super) fn read(path: &Path) -> Result<Image> {
        let bytes = fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
        Image::decode(&bytes).with_context(|| format!("cannot decode {}", path.display()))
    }

    pub(super) fn write(&self, path: &Path) -> Result<()> {
        write_file(path, &self.encode()?)
    }

    pub(super) fn decode(bytes: &[u8]) -> Result<Image> {
        let mut decoder = png::Decoder::new(Cursor::new(bytes));
        decoder.set_transformations(png::Transformations::normalize_to_color8());
        let mut reader = decoder.read_info()?;
        let size = reader.output_buffer_size().context("the image is too large")?;
        let mut pixels = vec![0; size];
        let info = reader.next_frame(&mut pixels)?;
        pixels.truncate(info.buffer_size());
        let rgba = match info.color_type {
            png::ColorType::Rgba => pixels,
            png::ColorType::Rgb => pixels
                .as_chunks::<3>()
                .0
                .iter()
                .flat_map(|&[r, g, b]| [r, g, b, 255])
                .collect(),
            other => bail!("unsupported colour type {other:?}: renders and goldens are RGB or RGBA"),
        };
        ensure!(info.width > 0 && info.height > 0, "the image has no pixels");
        Ok(Image {
            width: info.width,
            height: info.height,
            rgba,
        })
    }

    /// Mark the PNG as sRGB so viewers display the stored colours consistently.
    pub(super) fn encode(&self) -> Result<Vec<u8>> {
        let mut png = Vec::new();
        let mut encoder = png::Encoder::new(&mut png, self.width, self.height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_source_srgb(png::SrgbRenderingIntent::Perceptual);
        let mut writer = encoder.write_header()?;
        writer.write_image_data(&self.rgba)?;
        writer.finish()?;
        Ok(png)
    }

    pub(super) fn pixels(&self) -> &[[u8; 4]] {
        self.rgba.as_chunks().0
    }

    fn same_size(&self, other: &Image) -> bool {
        (self.width, self.height) == (other.width, other.height)
    }

    pub(super) fn colours(&self) -> usize {
        self.pixels().iter().collect::<HashSet<_>>().len()
    }

    pub(super) fn with_moved(&self, count: usize, by: u8) -> Image {
        let mut image = self.clone();
        for pixel in image.rgba.as_chunks_mut::<4>().0.iter_mut().take(count) {
            pixel[0] = shifted(pixel[0], by);
        }
        image
    }

    pub(super) fn with_recoloured_cell(&self) -> Image {
        let mut image = self.clone();
        let (width, height) = (CELL.0.min(self.width), CELL.1.min(self.height));
        for y in 0..height as usize {
            let start = y * self.width as usize;
            for pixel in &mut image.rgba.as_chunks_mut::<4>().0[start..start + width as usize] {
                for channel in &mut pixel[..3] {
                    *channel ^= 0x80;
                }
            }
        }
        image
    }
}

/// `channel` moved by `by` towards the middle, so it never saturates.
fn shifted(channel: u8, by: u8) -> u8 {
    if channel > 127 { channel - by } else { channel + by }
}

#[cfg(test)]
pub(super) fn pattern(width: u32, height: u32) -> Image {
    let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
    for y in 0..height {
        for x in 0..width {
            let pixel = if (x / 6 + y / 10) % 5 == 0 && x % 2 == 0 {
                [220, 222, 210, 255]
            } else if y % 16 < 3 {
                [(x * 255 / width) as u8, 90, (y * 255 / height) as u8, 255]
            } else {
                [24, 26, 33, 255]
            };
            rgba.extend_from_slice(&pixel);
        }
    }
    Image { width, height, rgba }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Comparison {
    pixels: usize,
    pub(super) differing: usize,
    rounded: usize,
    beyond: usize,
    max_delta: u8,
}

impl Comparison {
    pub(super) fn passes(&self) -> bool {
        self.beyond == 0 && (self.differing - self.rounded) * PIXELS_PER_DIFFERENCE <= self.pixels
    }

    pub(super) fn describe(&self) -> String {
        if self.differing == 0 {
            return "identical".to_owned();
        }
        let rounded = if self.rounded > 0 {
            format!(", {} by 1 (this adapter's rounding)", self.rounded)
        } else {
            String::new()
        };
        format!(
            "{} of {} pixels ({:.3} %) differ, {} of them by more than {CHANNEL_TOLERANCE}{rounded}; the \
             largest channel difference is {}",
            self.differing,
            self.pixels,
            self.differing as f64 * 100.0 / self.pixels as f64,
            self.beyond,
            self.max_delta
        )
    }
}

pub(super) fn compare(golden: &Image, actual: &Image, rounding: Rounding) -> Option<Comparison> {
    if !golden.same_size(actual) {
        return None;
    }
    let mut comparison = Comparison {
        pixels: golden.pixels().len(),
        differing: 0,
        rounded: 0,
        beyond: 0,
        max_delta: 0,
    };
    for (a, b) in golden.pixels().iter().zip(actual.pixels()) {
        let delta = pixel_delta(a, b);
        if delta > 0 {
            comparison.differing += 1;
            comparison.max_delta = comparison.max_delta.max(delta);
            if delta <= rounding.delta() {
                comparison.rounded += 1;
            }
        }
        if delta > CHANNEL_TOLERANCE {
            comparison.beyond += 1;
        }
    }
    Some(comparison)
}

fn pixel_delta(a: &[u8; 4], b: &[u8; 4]) -> u8 {
    a.iter().zip(b).map(|(x, y)| x.abs_diff(*y)).max().unwrap_or(0)
}

/// Dim unchanged pixels to grey so red and amber differences stand out on any theme.
pub(super) fn diff_image(golden: &Image, actual: &Image) -> Option<Image> {
    if !golden.same_size(actual) {
        return None;
    }
    let rgba = golden
        .pixels()
        .iter()
        .zip(actual.pixels())
        .flat_map(|(a, b)| match pixel_delta(a, b) {
            0 => {
                let luma = (299 * u32::from(a[0]) + 587 * u32::from(a[1]) + 114 * u32::from(a[2])) / 1000;
                let grey = (16 + luma / 3) as u8;
                [grey, grey, grey, 255]
            }
            delta if delta <= CHANNEL_TOLERANCE => DIFF_WITHIN,
            _ => DIFF_BEYOND,
        })
        .collect();
    Some(Image {
        width: golden.width,
        height: golden.height,
        rgba,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsupported_and_corrupt_pngs_are_errors() {
        let mut grey = Vec::new();
        let mut encoder = png::Encoder::new(&mut grey, 2, 2);
        encoder.set_color(png::ColorType::Grayscale);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(&[0, 64, 128, 255]).unwrap();
        writer.finish().unwrap();
        let unsupported = format!("{:#}", Image::decode(&grey).unwrap_err());
        assert!(unsupported.contains("unsupported colour type"), "{unsupported}");
        assert!(Image::decode(b"not a PNG file").is_err());
        let png = pattern(8, 4).encode().unwrap();
        assert!(Image::decode(&png[..png.len() / 2]).is_err(), "a truncated PNG");
    }

    #[test]
    fn blends_on_other_adapters_and_filtered_images_can_round_by_one() {
        let golden = pattern(100, 20);
        // Model Metal rounding blends by one across 5% of the image.
        let rounded = golden.with_moved(100, 1);
        let lavapipe = "llvmpipe (LLVM 21.1.0, 256 bits)";
        let strict = Rounding::for_scene(lavapipe, false);
        assert!(!compare(&golden, &rounded, strict).unwrap().passes());
        let filtered = Rounding::for_scene(lavapipe, true);
        assert!(compare(&golden, &rounded, filtered).unwrap().passes());
        let metal = Rounding::for_scene("Apple M1", false);
        assert_eq!(filtered, metal);
        assert_eq!(metal, Rounding::OffByOne);
        let comparison = compare(&golden, &rounded, metal).unwrap();
        assert!(comparison.passes(), "{}", comparison.describe());
        assert!(
            comparison
                .describe()
                .contains("0 of them by more than 2, 100 by 1 (this adapter's rounding)"),
            "{}",
            comparison.describe()
        );
        assert!(
            !compare(&golden, &golden.with_moved(3, 2), metal)
                .unwrap()
                .passes(),
            "3 of 2000 pixels 2 off is more than 0.1 %, on any adapter"
        );
        assert!(
            !compare(&golden, &golden.with_moved(1, 3), metal)
                .unwrap()
                .passes()
        );
        assert!(
            !compare(&golden, &golden.with_recoloured_cell(), metal)
                .unwrap()
                .passes()
        );
    }
}
