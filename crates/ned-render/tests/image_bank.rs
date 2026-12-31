// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![cfg(feature = "offscreen")]

use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use ned_display::image::{Pixels, bank};
use ned_display::{FrameSnap, ImageId, StyleTable};
use ned_render::{FaceLoading, FontBook, FontConfig, Image, OffscreenRenderer, Scene};

const CLEAR: [u8; 4] = [0x18, 0x18, 0x18, 0xff];

/// The tests share one device because creating Vulkan instances on several threads at once can crash
/// the loader (see `tests/render.rs`).
static RENDERER: Mutex<Option<OffscreenRenderer>> = Mutex::new(None);

fn renderer() -> MutexGuard<'static, Option<OffscreenRenderer>> {
    let mut shared = RENDERER.lock().unwrap_or_else(PoisonError::into_inner);
    if shared.is_none() {
        *shared = Some(OffscreenRenderer::new(fonts(), 1.0).expect("an offscreen GPU adapter"));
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

fn solid(width: u32, height: u32, rgb: [u8; 3]) -> Arc<Pixels> {
    let rgba: Vec<u8> = (0..width * height)
        .flat_map(|_| [rgb[0], rgb[1], rgb[2], 0xff])
        .collect();
    Arc::new(Pixels {
        width,
        height,
        rgba: Arc::from(rgba),
    })
}

fn frame(r: &OffscreenRenderer, images: &[(u64, i32, i32)]) -> (FrameSnap, StyleTable) {
    let images: Vec<String> = images
        .iter()
        .map(|(id, x, y)| format!(r#"{{ "id": {id}, "rect": [{x}, {y}, 32, 32], "fit": "stretch" }}"#))
        .collect();
    let json = format!(
        r##"{{ "cols": 40, "rows": 6, "clear": "#181818", "styles": [{{ "fg": "#c8c8d5" }}],
              "views": [{{ "rect": [0, 0, 40, 5], "fringes": false,
                          "images": [{}] }}] }}"##,
        images.join(", ")
    );
    let scene = Scene::parse(&json).expect("a valid scene");
    let styles = scene.styles();
    let metrics = r.renderer().fonts().metrics_table(1.0, 0);
    (scene.frame(&metrics, &styles), styles)
}

fn middle(image: &Image, x: u32, y: u32) -> [u8; 4] {
    image.pixel(x + 16, y + 16)
}

#[test]
fn bank_pictures_draw_where_the_snapshot_names_them() {
    let mut shared = renderer();
    let r = shared.as_mut().expect("the shared renderer");
    let id = ImageId(0x0b46_0001);
    bank().put(id, solid(4, 4, [0xe0, 0x20, 0x30]));
    let (snap, styles) = frame(r, &[(id.0, 8, 8)]);

    let image = r.render(&snap, &styles).expect("rendered");
    assert_eq!(middle(&image, 8, 8), [0xe0, 0x20, 0x30, 0xff]);
    assert_eq!(image.pixel(100, 8), CLEAR, "nothing drawn beside the picture");
    assert!(!r.renderer().images_pending());

    // The uploaded texture survives removal. A never-loaded ID should leave no upload pending.
    bank().remove(id);
    let missing = ImageId(0x0b46_0002);
    let (snap, styles) = frame(r, &[(id.0, 8, 8), (missing.0, 60, 8)]);
    let image = r.render(&snap, &styles).expect("rendered");
    assert_eq!(middle(&image, 8, 8), [0xe0, 0x20, 0x30, 0xff]);
    assert_eq!(middle(&image, 60, 8), CLEAR);
    assert!(!r.renderer().images_pending());
}

#[test]
fn more_than_a_frames_uploads_draw_within_the_next_frames() {
    let mut shared = renderer();
    let r = shared.as_mut().expect("the shared renderer");
    // Start with an empty cache so evicting another test's pictures cannot hide uploads.
    r.replace_fonts(fonts(), 1.0);
    // Each 4 MB image stays below the 4 MiB worker threshold. Four fit the 16 MiB frame budget.
    // The first upload counts against the budget even though it may exceed it on its own.
    let colours = [
        [0xe0, 0x20, 0x30],
        [0x20, 0xe0, 0x30],
        [0x20, 0x30, 0xe0],
        [0xe0, 0xe0, 0x30],
        [0x30, 0xe0, 0xe0],
    ];
    let placed: Vec<(u64, i32, i32)> = colours
        .iter()
        .enumerate()
        .map(|(n, rgb)| {
            let id = ImageId(0x0b46_0010 + n as u64);
            bank().put(id, solid(1000, 1000, *rgb));
            (id.0, 8 + 48 * n as i32, 8)
        })
        .collect();
    let (snap, styles) = frame(r, &placed);

    r.prepare(&snap, &styles).expect("prepared");
    assert_eq!(r.renderer().image_textures(), 4);
    assert!(r.renderer().images_pending());
    r.prepare(&snap, &styles).expect("prepared");
    assert_eq!(r.renderer().image_textures(), 5);
    assert!(!r.renderer().images_pending());
    let image = r.render(&snap, &styles).expect("rendered");
    for ((_, x, _), rgb) in placed.iter().zip(colours) {
        let x = u32::try_from(*x).expect("placed right of the origin");
        assert_eq!(middle(&image, x, 8), [rgb[0], rgb[1], rgb[2], 0xff]);
    }
    for (id, _, _) in &placed {
        bank().remove(ImageId(*id));
    }
}

#[test]
fn a_burst_of_large_images_uses_bounded_workers_and_finishes() {
    let mut shared = renderer();
    let r = shared.as_mut().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    r.renderer_mut().set_image_waker(Arc::new(move |id| {
        let _ = tx.send(id);
    }));
    let pixels = solid(1024, 1024, [7, 9, 11]);
    let placed: Vec<_> = (0..6)
        .map(|n| {
            let id = ImageId(0x0b46_0080 + n);
            bank().put(id, pixels.clone());
            (id.0, 8 + 48 * n as i32, 8)
        })
        .collect();
    let (snap, styles) = frame(r, &placed);
    r.prepare(&snap, &styles).unwrap();
    assert_eq!(r.renderer().image_textures_making(), 4);
    assert!(r.renderer().images_queued());
    for _ in &placed {
        assert!(!r.renderer().images_pending(), "the next worker will wake the UI");
        rx.recv_timeout(Duration::from_secs(5))
            .expect("an upload finished");
        r.prepare(&snap, &styles).unwrap();
    }
    assert_eq!(r.renderer().image_textures_making(), 0);
    assert!(!r.renderer().images_queued());
    let image = r.render(&snap, &styles).unwrap();
    // Other tests share this renderer and poll for uploads.
    r.replace_fonts(fonts(), 1.0);
    for (id, x, y) in placed {
        assert_eq!(middle(&image, x as u32, y as u32), [7, 9, 11, 255]);
        bank().remove(ImageId(id));
    }
}
