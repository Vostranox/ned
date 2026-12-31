// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Share a device because concurrent Vulkan instance creation and teardown can crash the loader.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![cfg(feature = "offscreen")]

use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};

use ned_display::{FrameSnap, MetricsTable, StyleTable};
use ned_render::{FaceLoading, FontBook, FontConfig, FrameStats, Image, OffscreenRenderer, Scene};

const YELLOW: [u8; 4] = [0xf0, 0xca, 0x54, 0xff];

static RENDERER: Mutex<Option<OffscreenRenderer>> = Mutex::new(None);

fn renderer() -> MutexGuard<'static, Option<OffscreenRenderer>> {
    let mut shared = RENDERER.lock().unwrap_or_else(PoisonError::into_inner);
    match shared.as_mut() {
        Some(renderer) => renderer.replace_fonts(fonts(), 1.0),
        None => {
            let renderer =
                OffscreenRenderer::new(fonts(), 1.0).expect("an offscreen GPU adapter (lavapipe or a GPU)");
            *shared = Some(renderer);
        }
    }
    shared
}

fn fonts() -> FontBook {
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

fn scene(views: &str, echo: &str) -> Scene {
    let json = format!(
        r##"{{ "cols": 20, "rows": 4, "clear": "#181818",
              "styles": [{{ "fg": "#c8c8d5" }}, {{ "fg": "#f0ca54" }}, {{ "fg": "#181818", "bg": "#f0ca54" }},
                         {{ "fg": "#c8c8d5", "bg": "#3e3b3c" }}],
              "views": [{views}], "echo": {echo} }}"##
    );
    Scene::parse(&json).expect("a valid scene")
}

/// These tests count pixels in whole 8 × 20 cells even though the font's advance is fractional.
fn frame_of(r: &OffscreenRenderer, scene: &Scene) -> (FrameSnap, StyleTable) {
    let styles = scene.styles();
    let metrics = whole_cells(r.renderer().fonts().metrics_table(1.0, 0));
    (scene.frame(&metrics, &styles), styles)
}

fn whole_cells(mut table: MetricsTable) -> MetricsTable {
    table.true_advance = 0.0;
    for class in &mut table.sizes {
        class.true_advance = None;
    }
    table
}

fn frame(r: &mut OffscreenRenderer, frame: &FrameSnap, styles: &StyleTable) -> FrameStats {
    let stats = r.prepare(frame, styles).expect("prepared");
    r.draw().expect("drawn");
    stats
}

fn render(r: &mut OffscreenRenderer, scene: &Scene) -> Image {
    let (frame, styles) = frame_of(r, scene);
    r.render(&frame, &styles).expect("rendered")
}

fn cell(image: &Image, col: u32, row: u32) -> Vec<[u8; 4]> {
    let mut out = Vec::new();
    for y in row * 20..(row + 1) * 20 {
        for x in col * 8..(col + 1) * 8 {
            out.push(image.pixel(x, y));
        }
    }
    out
}

fn count(pixels: &[[u8; 4]], colour: [u8; 4]) -> usize {
    pixels.iter().filter(|p| **p == colour).count()
}

#[test]
fn only_changed_rows_are_rebuilt() {
    let mut shared = renderer();
    let r = shared.as_mut().expect("created");
    let rows = r#"[{ "runs": [{ "text": "one" }] }, { "runs": [{ "text": "two" }] }]"#;
    let cursor_at = |row, col| {
        scene(
            &format!(
                r#"{{ "rect": [0, 0, 20, 3], "rows": {rows}, "mode_line": {{ "runs": [{{ "text": "ml" }}] }},
                     "cursors": [{{ "row": {row}, "col": {col}, "shape": "box", "style": 2 }}] }}"#
            ),
            r#"{ "rows": [{ "runs": [{ "text": "echo" }] }] }"#,
        )
    };
    let (first, styles) = frame_of(r, &cursor_at(0, 0));
    let image = r.render(&first, &styles).expect("rendered");
    assert_eq!(image.width(), 160);
    let stats = frame(r, &first, &styles);
    assert_eq!(
        (stats.rows, stats.rebuilt),
        (4, 0),
        "two body rows, the mode line and the echo row"
    );
    let (moved, _) = frame_of(r, &cursor_at(0, 2));
    assert_eq!(
        frame(r, &moved, &styles).rebuilt,
        1,
        "a cursor moving within a row"
    );
    let (other_row, _) = frame_of(r, &cursor_at(1, 2));
    assert_eq!(
        frame(r, &other_row, &styles).rebuilt,
        2,
        "a cursor moving to the next row"
    );
    let prepared_only = r.prepare(&moved, &styles).expect("prepared");
    assert_eq!(prepared_only.rebuilt, 2, "the cursor goes back to the first row");
    assert_eq!(
        frame(r, &moved, &styles).rebuilt,
        0,
        "uploads of a frame prepared but not drawn wait for the next submission"
    );
    let image = r.render(&moved, &styles).expect("rendered");
    // The text area starts after the 8 px fringe: column 2 of the text is pixel cell 3.
    assert!(
        count(&cell(&image, 3, 0), YELLOW) > 100,
        "the cursor is where the last frame put it"
    );
    assert_eq!(count(&cell(&image, 3, 1), YELLOW), 0);
    let mut restyled = styles.clone();
    restyled.epoch += 1;
    assert_eq!(
        frame(r, &moved, &restyled).rebuilt,
        4,
        "a new style epoch rebuilds every row"
    );
}

#[test]
fn rows_with_more_quads_than_their_slot_holds_lose_none() {
    let mut shared = renderer();
    let r = shared.as_mut().expect("created");
    // Twenty clusters of a base and five marks can take up to six glyphs a cell, more than the
    // 2 × 20 + 24 foreground quads budgeted for this row.
    let heavy = "x\u{301}\u{300}\u{302}\u{303}\u{304}".repeat(20);
    let s = scene(
        &format!(
            r#"{{ "rect": [0, 0, 20, 3], "fringes": false, "rows": [{{ "runs": [{{ "text": "{heavy}" }}] }}],
                  "cursors": [{{ "row": 0, "col": 19, "shape": "bar", "width": 2, "style": 1 }}] }}"#
        ),
        r#"{ "rows": [] }"#,
    );
    let (frame_snap, styles) = frame_of(r, &s);
    let stats = r.prepare(&frame_snap, &styles).expect("prepared");
    assert!(
        stats.upload_bytes / 32 > 2 * 20 + 24,
        "the row holds more quads than a slot of 20 columns: {stats:?}"
    );
    assert_eq!(stats.dropped, 0);
    let image = r.render(&frame_snap, &styles).expect("rendered");
    for y in 0..20 {
        assert_eq!(image.pixel(152, y), YELLOW, "the cursor ends the row at ({y})");
    }
    assert_eq!(
        frame(r, &frame_snap, &styles).rebuilt,
        0,
        "the row keeps its larger slot"
    );
}

#[test]
fn a_popup_opening_growing_or_closing_rebuilds_only_its_own_rows() {
    let mut shared = renderer();
    let r = shared.as_mut().expect("created");
    let with_popup = |candidates: Option<usize>| {
        let float = candidates.map_or(String::new(), |n| {
            let rows: Vec<String> = (0..n)
                .map(|i| format!(r#"{{ "runs": [{{ "text": " candidate {i}" }}], "extend": 3 }}"#))
                .collect();
            format!(
                r#", "floats": [{{ "z": 10, "rect": [2, 1, 14, {}], "border": {{ "style": 1 }}, "rows": [{}] }}]"#,
                n + 1,
                rows.join(", ")
            )
        });
        let rows = r#"[{ "runs": [{ "text": "one" }] }, { "runs": [{ "text": "two" }] },
                       { "runs": [{ "text": "three" }] }, { "runs": [{ "text": "four" }] }]"#;
        Scene::parse(&format!(
            r##"{{ "cols": 20, "rows": 6, "clear": "#181818",
                  "styles": [{{ "fg": "#c8c8d5" }}, {{ "fg": "#f0ca54" }}, {{ "fg": "#181818", "bg": "#f0ca54" }},
                             {{ "fg": "#c8c8d5", "bg": "#3e3b3c" }}],
                  "views": [{{ "rect": [0, 0, 20, 5], "rows": {rows}, "mode_line": {{ "runs": [{{ "text": "ml" }}] }} }}],
                  "echo": {{ "rows": [{{ "runs": [{{ "text": "echo" }}] }}] }}{float} }}"##
        ))
        .expect("a valid scene")
    };
    let (none, styles) = frame_of(r, &with_popup(None));
    let before = r.render(&none, &styles).expect("rendered");
    let (two, _) = frame_of(r, &with_popup(Some(2)));
    assert_eq!(
        frame(r, &two, &styles).rebuilt,
        3,
        "the popup's frame and its two rows; the window's six rows stay"
    );
    let (three, _) = frame_of(r, &with_popup(Some(3)));
    assert_eq!(
        frame(r, &three, &styles).rebuilt,
        4,
        "a taller frame cuts its rows off lower: the frame, the two rows and the new one"
    );
    assert_eq!(frame(r, &none, &styles).rebuilt, 0, "closing it rebuilds nothing");
    let after = r.render(&none, &styles).expect("rendered");
    assert!(after == before, "nothing of the popup is left");
}

#[test]
fn a_new_scale_draws_what_a_fresh_renderer_at_that_scale_draws() {
    let mut shared = renderer();
    let r = shared.as_mut().expect("created");
    let s = scene(
        r#"{ "rect": [0, 0, 20, 3], "rows": [{ "runs": [{ "text": "scale" }, { "text": " │▌─", "style": 1 }] }],
             "cursors": [{ "row": 0, "col": 1, "shape": "box", "style": 2 }] }"#,
        r#"{ "rows": [{ "runs": [{ "text": "echo" }] }] }"#,
    );
    render(r, &s);
    r.renderer_mut().set_scale(2.0);
    let styles = s.styles();
    let at_two = s.frame(&whole_cells(r.renderer().fonts().metrics_table(2.0, 1)), &styles);
    let rescaled = r.render(&at_two, &styles).expect("rendered");
    r.replace_fonts(fonts(), 2.0);
    let fresh = r.render(&at_two, &styles).expect("rendered");
    assert!(rescaled.width() >= 320, "the frame is twice as large");
    assert!(
        rescaled == fresh,
        "glyphs, sprites and metrics are keyed by the new size"
    );
}
