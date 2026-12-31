// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Generate and check Linux icons and desktop metadata. Compare decoded pixels because
//! PNG compression can change across encoder versions.
//! Only Linux icons are checked in. macOS and Windows draw theirs at build time.

use std::fs;
use std::io::Cursor;

use anyhow::{Context, Result};
use ned_platform::icon::{self, Shape};

use crate::args::Args;
use crate::repo::Repo;
use crate::report::{self, Status};

pub const DIR: &str = "xtask/dist/linux/icons/hicolor";

pub const SIZES: [u32; 8] = [16, 24, 32, 48, 64, 128, 256, 512];

fn with_field(text: &str, key: &str, line: &str) -> Option<String> {
    let mut at = 0;
    for current in text.split_inclusive('\n') {
        let body = current.trim_end_matches(['\n', '\r']);
        if body.starts_with(key) {
            let end = at + body.len();
            return Some(format!("{}{line}{}", &text[..at], &text[end..]));
        }
        at += current.len();
    }
    None
}

pub fn run(repo: &Repo, mut args: Args) -> Result<Status> {
    let check = args.flag("check");
    args.finish()?;
    let mut problems = Vec::new();
    // The desktop entry and service must also work when installed directly from the source tree.
    let name = ned_platform::PRODUCT_NAME;
    for (file, key, value) in [
        ("xtask/dist/linux/ned.desktop", "Name=", name),
        (
            "xtask/dist/linux/ned.service",
            "Description=",
            &format!("{name} editor server"),
        ),
    ] {
        let path = repo.path(file);
        let text = fs::read_to_string(&path)?;
        let expected = format!("{key}{value}");
        let updated =
            with_field(&text, key, &expected).with_context(|| format!("{file} is missing {key}"))?;
        if updated != text {
            if check {
                problems.push(format!("{file} needs {expected}. Run `cargo xtask icons`"));
            } else {
                fs::write(path, updated)?;
                println!("icons: wrote {file}");
            }
        }
    }
    for (path, drawing) in files() {
        let file = repo.root.join(DIR).join(&path);
        let current = fs::read(&file).ok();
        let same = match (&drawing, current) {
            (Drawing::Png(size), Some(current)) => {
                decode(&current).is_some_and(|got| got == (*size, icon::rgba(*size, Shape::Square)))
            }
            (Drawing::Svg(text), Some(current)) => current == text.as_bytes(),
            (_, None) => false,
        };
        if same {
            continue;
        }
        if check {
            problems.push(format!(
                "{DIR}/{path} is not the drawing of ned_platform::icon; run `cargo xtask icons`"
            ));
            continue;
        }
        let bytes = match drawing {
            Drawing::Png(size) => png(size, Shape::Square)?,
            Drawing::Svg(text) => text.into_bytes(),
        };
        if let Some(parent) = file.parent() {
            fs::create_dir_all(parent).with_context(|| format!("cannot create {}", parent.display()))?;
        }
        fs::write(&file, &bytes).with_context(|| format!("cannot write {}", file.display()))?;
        println!("icons: wrote {DIR}/{path}");
    }
    Ok(report::problems(
        if check { "icons --check" } else { "icons" },
        &problems,
    ))
}

pub enum Drawing {
    Png(u32),
    Svg(String),
}

pub fn files() -> Vec<(String, Drawing)> {
    let mut files: Vec<(String, Drawing)> = SIZES
        .iter()
        .map(|&size| (format!("{size}x{size}/apps/ned.png"), Drawing::Png(size)))
        .collect();
    files.push((
        "scalable/apps/ned.svg".to_owned(),
        Drawing::Svg(icon::svg(Shape::Square)),
    ));
    files
}

fn decode(bytes: &[u8]) -> Option<(u32, Vec<u8>)> {
    let mut reader = ::png::Decoder::new(Cursor::new(bytes)).read_info().ok()?;
    let mut pixels = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut pixels).ok()?;
    if info.color_type != ::png::ColorType::Rgba
        || info.bit_depth != ::png::BitDepth::Eight
        || info.width != info.height
    {
        return None;
    }
    pixels.truncate(info.buffer_size());
    Some((info.width, pixels))
}

pub fn png(size: u32, shape: Shape) -> Result<Vec<u8>> {
    let pixels = icon::rgba(size, shape);
    let mut png = Vec::new();
    {
        let mut encoder = ::png::Encoder::new(Cursor::new(&mut png), size, size);
        encoder.set_color(::png::ColorType::Rgba);
        encoder.set_depth(::png::BitDepth::Eight);
        encoder.set_compression(::png::Compression::High);
        let mut writer = encoder
            .write_header()
            .context("cannot write the icon's PNG header")?;
        writer
            .write_image_data(&pixels)
            .context("cannot write the icon's PNG")?;
    }
    Ok(png)
}
