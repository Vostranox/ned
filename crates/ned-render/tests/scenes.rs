// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The JSON `FrameSnap` scene renderer that `cargo xtask png` drives.
//! Even lavapipe versions can round filtered textures differently in the image scenes.
//! Count every difference on lavapipe in the other scenes to catch drift.
//! `cargo xtask png` isolates lavapipe when configured. Plain `cargo test` relies on loader discovery.

use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use image::ImageDecoder;
use ned_display::image::{Pixels, bank};
use ned_render::{
    FaceLoading, FontBook, Gpu, Image, OffscreenRenderer, Scene, Tolerance, compare, diff_image,
};
use resvg::{tiny_skia, usvg};

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("render") => match &args[1..] {
            [scene, out] => render_one(Path::new(scene), Path::new(out)),
            _ => Err("usage: scenes render <scene.json> <out.png>".to_owned()),
        },
        Some("check") => check(&args[1..]),
        _ => check(&[]),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("scenes: {err}");
            ExitCode::FAILURE
        }
    }
}

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

struct Painter {
    renderer: Option<OffscreenRenderer>,
    adapter: String,
}

impl Painter {
    fn new() -> Painter {
        Painter {
            renderer: None,
            adapter: String::new(),
        }
    }

    fn render(&mut self, scene: &Scene) -> Result<Image, String> {
        let conf = root().join("tests/fonts").join(scene.fonts_conf());
        let source = ned_platform::fonts::config_source(&conf).map_err(|e| e.to_string())?;
        let fonts =
            FontBook::load(&*source, &scene.font(), FaceLoading::Inline).map_err(|e| e.to_string())?;
        let renderer = match self.renderer.take() {
            Some(mut renderer) => {
                renderer.replace_fonts(fonts, scene.scale());
                renderer
            }
            None => {
                let gpu = Gpu::offscreen().map_err(|e| e.to_string())?;
                eprintln!(
                    "scenes: rendering on {} ({})",
                    gpu.adapter().name,
                    gpu.adapter().driver
                );
                self.adapter.clone_from(&gpu.adapter().name);
                OffscreenRenderer::with_gpu(gpu, fonts, scene.scale())
            }
        };
        let renderer = self.renderer.insert(renderer);
        let mut loaded = Vec::new();
        for (id, file) in scene.image_files() {
            // As in the editor, an undecodable image can still draw from a cached texture.
            match load(&file) {
                Ok(pixels) => {
                    bank().put(id, Arc::new(pixels));
                    loaded.push(id);
                }
                Err(err) => eprintln!("scenes: image {}: {err}", file.display()),
            }
        }
        let styles = scene.styles();
        let metrics = renderer.renderer().fonts().metrics_table(scene.scale(), 0);
        let frame = scene.frame(&metrics, &styles);
        let result = renderer.render(&frame, &styles).map_err(|e| e.to_string());
        for id in loaded {
            bank().remove(id);
        }
        result
    }
}

/// The image bank expects premultiplied RGBA. For animated GIFs use only the first frame.
fn load(file: &Path) -> Result<Pixels, String> {
    let bytes = fs::read(file).map_err(|e| format!("cannot read it: {e}"))?;
    if file.extension().is_some_and(|e| e.eq_ignore_ascii_case("svg")) {
        return svg(&bytes);
    }
    let decode = |e: &dyn std::fmt::Display| format!("cannot decode it: {e}");
    let mut decoder = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| decode(&e))?
        .into_decoder()
        .map_err(|e| decode(&e))?;
    let orientation = decoder.orientation().map_err(|e| decode(&e))?;
    let mut image = image::DynamicImage::from_decoder(decoder).map_err(|e| decode(&e))?;
    image.apply_orientation(orientation);
    let mut rgba = image.into_rgba8();
    for pixel in rgba.as_chunks_mut::<4>().0 {
        let alpha = u32::from(pixel[3]);
        for c in &mut pixel[..3] {
            *c = ((u32::from(*c) * alpha + 127) / 255) as u8;
        }
    }
    Ok(Pixels {
        width: rgba.width(),
        height: rgba.height(),
        rgba: Arc::from(rgba.into_raw()),
    })
}

/// An SVG scene image at its own size, linking no file (usvg's own resolver would read any path it names).
fn svg(bytes: &[u8]) -> Result<Pixels, String> {
    let decode = |e: &dyn std::fmt::Display| format!("cannot decode it: {e}");
    let mut options = usvg::Options::default();
    options.image_href_resolver.resolve_string = Box::new(|_, _| None);
    let tree = usvg::Tree::from_data(bytes, &options).map_err(|e| decode(&e))?;
    let size = tree.size().to_int_size();
    let mut pixmap =
        tiny_skia::Pixmap::new(size.width(), size.height()).ok_or_else(|| decode(&"the SVG has no area"))?;
    resvg::render(&tree, tiny_skia::Transform::identity(), &mut pixmap.as_mut());
    Ok(Pixels {
        width: size.width(),
        height: size.height(),
        rgba: Arc::from(pixmap.take()),
    })
}

fn render_one(scene: &Path, out: &Path) -> Result<(), String> {
    let loaded = Scene::load(scene).map_err(|e| format!("{}: {e}", scene.display()))?;
    let image = Painter::new().render(&loaded)?;
    image
        .write_png(out)
        .map_err(|e| format!("{}: {e}", out.display()))?;
    println!(
        "scenes: {} -> {} ({}x{})",
        scene.display(),
        out.display(),
        image.width(),
        image.height()
    );
    Ok(())
}

fn collect_entries(
    dir: &Path,
    entries: impl IntoIterator<Item = io::Result<fs::DirEntry>>,
) -> Result<Vec<fs::DirEntry>, String> {
    entries
        .into_iter()
        .collect::<io::Result<_>>()
        .map_err(|e| format!("{}: {e}", dir.display()))
}

fn all_areas() -> Result<Vec<String>, String> {
    let dir = root().join("tests/scenes");
    let entries = fs::read_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let mut areas: Vec<String> = collect_entries(&dir, entries)?
        .into_iter()
        .filter(|e| e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    areas.sort();
    Ok(areas)
}

fn scenes_of(area: &str) -> Result<Vec<PathBuf>, String> {
    let dir = root().join("tests/scenes").join(area);
    let entries = fs::read_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let mut scenes: Vec<PathBuf> = collect_entries(&dir, entries)?
        .into_iter()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .collect();
    scenes.sort();
    Ok(scenes)
}

fn check(areas: &[String]) -> Result<(), String> {
    let areas = if areas.is_empty() {
        all_areas()?
    } else {
        areas.to_vec()
    };
    let bless = env::var_os("NED_BLESS").is_some_and(|v| v == "1");
    let mut painter = Painter::new();
    let mut failures = Vec::new();
    let mut checked = 0;
    for area in &areas {
        let goldens = root().join("tests/golden/png").join(area);
        for scene_path in scenes_of(area)? {
            let stem = scene_path
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            let name = format!("{area}/{stem}");
            let scene = Scene::load(&scene_path).map_err(|e| format!("{name}: {e}"))?;
            let result = painter.render(&scene);
            for (id, _) in scene.image_files() {
                assert!(
                    bank().get(id).is_none(),
                    "{name} left image {id:?} for the next scene"
                );
            }
            let image = result.map_err(|e| format!("{name}: {e}"))?;
            let mut tolerance = Tolerance::for_adapter(&painter.adapter);
            // Match xtask's comparison of JSON image scenes. Mesa 25 and 26 round
            // bilinear filtering differently even on the same CPU.
            if area == "image" {
                tolerance.rounding = 1;
            }
            let golden = goldens.join(format!("{stem}.png"));
            checked += 1;
            if bless {
                fs::create_dir_all(&goldens).map_err(|e| format!("{}: {e}", goldens.display()))?;
                image.write_png(&golden).map_err(|e| format!("{name}: {e}"))?;
                println!("scenes: {name}: blessed {}x{}", image.width(), image.height());
                continue;
            }
            if !golden.is_file() {
                failures.push(format!(
                    "{name}: no golden {} (bless with NED_BLESS=1)",
                    golden.display()
                ));
                continue;
            }
            let expected = Image::read_png(&golden).map_err(|e| format!("{name}: {e}"))?;
            let result = compare(&expected, &image, &tolerance);
            if result.passes {
                println!(
                    "scenes: {name}: ok ({} of {} pixels differ, max delta {})",
                    result.differing, result.total, result.max_delta
                );
                continue;
            }
            let actual = goldens.join(format!("{stem}.actual.png"));
            let diff = goldens.join(format!("{stem}.diff.png"));
            image.write_png(&actual).map_err(|e| format!("{name}: {e}"))?;
            diff_image(&expected, &image, &tolerance)
                .and_then(|image| image.write_png(&diff))
                .map_err(|e| format!("{name}: {e}"))?;
            failures.push(format!(
                "{name}: {} of {} pixels differ, {} beyond {} (max delta {}, same size: {}); see {} and {}",
                result.differing,
                result.total,
                result.beyond,
                tolerance.max_delta,
                result.max_delta,
                result.same_size,
                actual.display(),
                diff.display()
            ));
        }
    }
    println!("scenes: {checked} scene(s) in {}", areas.join(", "));
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("\n"))
    }
}
