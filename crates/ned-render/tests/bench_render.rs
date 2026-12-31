// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! B5 excludes submission and GPU waits. Waiting would measure a CPU that idled between frames.
//! B6 discards the first 30 passes to let the GPU clock ramp up.
//! B17 spans two scales to force mask page reuse. The pinned fonts have no colour glyphs.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![cfg(feature = "offscreen")]

use std::hint::black_box;
use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use ned_base::budget::bench_report;
use ned_display::{FrameSnap, RenderBackend, StyleTable};
use ned_render::{FaceLoading, FontBook, FontConfig, Gpu, OffscreenRenderer, Scene};

const COLS: usize = 250;
const ROWS: usize = 80;

const TOKENS: [(&str, u32); 12] = [
    ("    ", 0),
    ("let", 1),
    (" offset ", 0),
    ("=", 0),
    (" self", 2),
    (".rows[", 0),
    ("index", 3),
    ("].x + ", 0),
    ("glyph_width", 5),
    ("(\"wide\")", 4),
    ("; ", 0),
    ("// comment ", 6),
];

fn row_json(shift: usize, line: usize) -> String {
    let mut runs = Vec::new();
    let mut cells = 0;
    let width = COLS - 6;
    for (text, style) in TOKENS.iter().cycle().skip(shift % TOKENS.len()) {
        if cells + text.len() > width {
            break;
        }
        cells += text.len();
        let text = text.replace('"', "\\\"");
        runs.push(format!(r#"{{ "text": "{text}", "style": {style} }}"#));
    }
    format!(
        r#"{{ "gutter": {{ "text": "{}", "style": 7 }}, "runs": [{}] }}"#,
        line + 1,
        runs.join(", ")
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Change {
    None,
    Row,
    UnicodeRow,
    PopupRow,
}

const CANDIDATES: usize = 8;

fn popup_json(rows: usize) -> String {
    let candidates: Vec<String> = (0..rows)
        .map(|i| {
            let style = if i == 0 { 5 } else { 8 };
            format!(r#"{{ "runs": [{{ "text": " candidate_{i:02}      method", "style": {style} }}], "extend": {style} }}"#)
        })
        .collect();
    format!(
        r#"{{ "z": 10, "rect": [20, 12, 30, {}], "border": {{ "style": 7 }}, "rows": [{}] }}"#,
        rows + 2,
        candidates.join(", ")
    )
}

fn scene(change: Change, popup: bool) -> Scene {
    let body = ROWS - 2;
    let rows: Vec<String> = (0..body)
        .map(|i| match (change, i) {
            (Change::Row, 10) => row_json(i + 1, i),
            (Change::UnicodeRow, 10) => format!(
                r#"{{ "gutter": {{ "text": "{}", "style": 7 }}, "runs": [{{ "text": "    the café on the corner keeps its rows in ASCII stretches", "style": 0 }}] }}"#,
                i + 1
            ),
            _ => row_json(i, i),
        })
        .collect();
    let floats = if popup {
        popup_json(CANDIDATES + usize::from(change == Change::PopupRow))
    } else {
        String::new()
    };
    Scene::parse(&format!(
        r##"{{ "cols": {COLS}, "rows": {ROWS}, "clear": "#181818",
              "styles": [{{ "fg": "#c8c8d5" }}, {{ "fg": "#f0ca54", "weight": 700 }}, {{ "fg": "#95a99f" }},
                         {{ "fg": "#96a6c8" }}, {{ "fg": "#87bc61" }}, {{ "fg": "#96a6c8", "bg": "#3e3b3c" }},
                         {{ "fg": "#987956", "italic": true }}, {{ "fg": "#52494e" }}, {{ "fg": "#c8c8d5", "bg": "#1f1f1f" }}],
              "views": [{{ "rect": [0, 0, {COLS}, {}], "gutter": 4, "rows": [{}],
                          "mode_line": {{ "runs": [{{ "text": " NORMAL  main.rs  Rust", "style": 8 }}], "extend": 8 }},
                          "cursors": [{{ "row": 3, "col": 8, "shape": "box", "style": 1 }}] }}],
              "floats": [{floats}],
              "echo": {{ "rows": [{{ "runs": [{{ "text": "bench" }}] }}] }} }}"##,
        ROWS - 1,
        rows.join(", ")
    ))
    .expect("the bench scene parses")
}

/// B6 also takes this lock because concurrent Vulkan instance creation can crash the loader.
static RENDERER: Mutex<Option<OffscreenRenderer>> = Mutex::new(None);

struct Frames {
    styles: StyleTable,
    frame: FrameSnap,
    edited: FrameSnap,
}

fn setup() -> (MutexGuard<'static, Option<OffscreenRenderer>>, Frames) {
    setup_for(Change::Row)
}

fn setup_for(change: Change) -> (MutexGuard<'static, Option<OffscreenRenderer>>, Frames) {
    let mut shared = RENDERER.lock().unwrap_or_else(PoisonError::into_inner);
    let renderer = shared
        .get_or_insert_with(|| OffscreenRenderer::new(bench_fonts(), 1.0).expect("an offscreen GPU adapter"));
    renderer.renderer_mut().set_scale(1.0);
    let frames = warm_frames(renderer, change);
    (shared, frames)
}

fn bench_fonts() -> FontBook {
    let conf = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fonts/fonts.conf");
    let source = ned_platform::fonts::config_source(&conf).expect("pinned fonts");
    FontBook::load(
        &*source,
        &FontConfig {
            // The pinned fonts draw at Linux's pixels per point on every platform.
            px_per_pt: ned_platform::fonts::PINNED_PX_PER_PT,
            portable_glyphs: true,
            ..FontConfig::default()
        },
        FaceLoading::Inline,
    )
    .expect("pinned family")
}

/// Warm both versions, ending on the original so the first timed edit has work to do.
fn warm_frames(renderer: &mut OffscreenRenderer, change: Change) -> Frames {
    let popup = change == Change::PopupRow;
    let (base, edited) = (scene(Change::None, popup), scene(change, popup));
    let styles = base.styles();
    let metrics = renderer.renderer().fonts().metrics_table(1.0, 0);
    let frames = Frames {
        frame: base.frame(&metrics, &styles),
        edited: edited.frame(&metrics, &styles),
        styles,
    };
    for frame in [&frames.frame, &frames.edited, &frames.frame] {
        renderer.prepare(frame, &frames.styles).expect("prepared");
        renderer.draw().expect("drawn");
    }
    // 250 columns of the font's 8.4 px advance.
    assert_eq!(frames.frame.size_px, (2100, 1600));
    frames
}

/// Mean seconds per preparation, including upload recording. With `alternate` off,
/// invalidate all rows before starting the timer.
fn time_prepare(renderer: &mut OffscreenRenderer, frames: &Frames, count: u32, alternate: bool) -> f64 {
    let mut prepared = std::time::Duration::ZERO;
    for i in 0..count {
        let frame = if alternate && i % 2 == 0 {
            &frames.edited
        } else {
            &frames.frame
        };
        if !alternate {
            renderer.renderer_mut().invalidate();
        }
        let started = Instant::now();
        let stats = renderer
            .prepare(black_box(frame), &frames.styles)
            .expect("prepared");
        prepared += started.elapsed();
        black_box(stats);
        renderer.draw().expect("drawn");
    }
    prepared.as_secs_f64() / f64::from(count)
}

#[test]
#[ignore = "bench: cargo xtask bench --report B5"]
fn b5_dirty_row() {
    let (mut shared, frames) = setup();
    let renderer = shared.as_mut().expect("created by setup");
    let per_frame = time_prepare(renderer, &frames, 4000, true);
    bench_report("B5", "dirty_row", per_frame * 1e6, "us");
}

#[test]
#[ignore = "bench: cargo xtask bench --report B5"]
fn b5_unicode_row() {
    let (mut shared, frames) = setup_for(Change::UnicodeRow);
    let renderer = shared.as_mut().expect("created by setup");
    let per_frame = time_prepare(renderer, &frames, 4000, true);
    bench_report("B5", "unicode_row", per_frame * 1e6, "us");
}

#[test]
#[ignore = "bench: cargo xtask bench --report B5"]
fn b5_popup_resize() {
    let (mut shared, frames) = setup_for(Change::PopupRow);
    let renderer = shared.as_mut().expect("created by setup");
    let per_frame = time_prepare(renderer, &frames, 4000, true);
    bench_report("B5", "popup_resize", per_frame * 1e6, "us");
}

#[test]
#[ignore = "bench: cargo xtask bench --report B5"]
fn b5_full_redraw() {
    let (mut shared, frames) = setup();
    let renderer = shared.as_mut().expect("created by setup");
    let per_frame = time_prepare(renderer, &frames, 200, false);
    bench_report("B5", "full_redraw", per_frame * 1e3, "ms");
}

#[test]
#[ignore = "bench: cargo xtask bench --report B6"]
fn b6_gpu_pass() {
    let _guard = RENDERER.lock().unwrap_or_else(PoisonError::into_inner);
    let gpu = Gpu::init(RenderBackend::Auto).expect("the editor's GPU adapter");
    println!("b6_gpu_pass: {:?}", gpu.adapter());
    let mut renderer = OffscreenRenderer::with_gpu(gpu, bench_fonts(), 1.0);
    let _frames = warm_frames(&mut renderer, Change::Row);
    let mut samples = Vec::with_capacity(130);
    for i in 0..130 {
        let Some(pass) = renderer.time_gpu_pass().expect("timed") else {
            println!("b6_gpu_pass: the adapter has no timestamp queries; nothing to report");
            return;
        };
        if i >= 30 {
            samples.push(pass.as_secs_f64());
        }
    }
    samples.sort_by(f64::total_cmp);
    bench_report("B6", "gpu_pass", samples[samples.len() / 2] * 1e3, "ms");
}

/// Latin, Greek, Cyrillic, box drawing and Nerd Font private-use icons.
const GLYPH_RANGES: [(u32, u32); 5] = [
    (0x21, 0x24f),
    (0x370, 0x4ff),
    (0x2500, 0x259f),
    (0xe000, 0xf8ff),
    (0xf0001, 0xf1af0),
];

const ATLAS_COLS: usize = 120;
const ATLAS_ROWS: usize = 40;

/// Glyphs in one row of an atlas frame, fewer than its cells, as some are two cells wide.
const GLYPHS_PER_ROW: usize = 100;

const ATLAS_SCALES: [f32; 2] = [1.0, 2.0];

fn atlas_scenes() -> Vec<Scene> {
    let glyphs: Vec<char> = GLYPH_RANGES
        .iter()
        .flat_map(|&(first, last)| (first..=last).filter_map(char::from_u32))
        .filter(|c| !c.is_control())
        .collect();
    let rows: Vec<serde_json::Value> = (0..4)
        .flat_map(|style| {
            glyphs.chunks(GLYPHS_PER_ROW).map(move |chunk| {
                serde_json::json!({ "runs": [{ "text": chunk.iter().collect::<String>(), "style": style }] })
            })
        })
        .collect();
    rows.chunks(ATLAS_ROWS - 2)
        .map(|screen| {
            let scene = serde_json::json!({
                "cols": ATLAS_COLS, "rows": ATLAS_ROWS, "clear": "#181818",
                "styles": [{ "fg": "#c8c8d5" }, { "fg": "#c8c8d5", "weight": 700 },
                           { "fg": "#c8c8d5", "italic": true }, { "fg": "#c8c8d5", "weight": 700, "italic": true }],
                "views": [{ "rect": [0, 0, ATLAS_COLS, ATLAS_ROWS - 1], "rows": screen,
                            "mode_line": { "runs": [{ "text": " atlas", "style": 0 }] } }],
                "echo": { "rows": [{ "runs": [{ "text": "bench" }] }] }
            });
            Scene::parse(&scene.to_string()).expect("the atlas scene parses")
        })
        .collect()
}

#[test]
#[ignore = "bench: cargo xtask bench --report B17"]
fn b17_atlas() {
    let (mut shared, _frames) = setup();
    let renderer = shared.as_mut().expect("created by setup");
    let mut most = renderer.renderer().atlas_bytes();
    let scenes = atlas_scenes();
    let mut rasterized = 0;
    for scale in ATLAS_SCALES {
        renderer.renderer_mut().set_scale(scale);
        let metrics = renderer.renderer().fonts().metrics_table(scale, 0);
        for scene in &scenes {
            let styles = scene.styles();
            let frame = scene.frame(&metrics, &styles);
            let stats = renderer.prepare(&frame, &styles).expect("prepared");
            renderer.draw().expect("drawn");
            assert_eq!(stats.dropped, 0, "every glyph fits");
            rasterized += stats.rasterized;
            most = most.max(renderer.renderer().atlas_bytes());
        }
    }
    println!(
        "b17_atlas: {} frames at each of {} scales, {rasterized} glyphs rasterized",
        scenes.len(),
        ATLAS_SCALES.len()
    );
    bench_report("B17", "atlas", most as f64 / f64::from(1 << 20), "MiB");
}
