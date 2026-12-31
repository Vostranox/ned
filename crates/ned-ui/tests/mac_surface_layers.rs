// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! On macOS a dropped wgpu surface leaves its `CAMetalLayer` and last image behind.
//! An old opaque layer can make a translucent window look opaque.
//! AppKit requires the main thread, so this test uses its own harness.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use std::sync::Arc;

use ned_display::RenderBackend;
use ned_platform::gui::layers;
use ned_render::{Gpu, WindowTarget};
use winit::application::ApplicationHandler;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, EventLoop};
use winit::window::{Window, WindowId};

fn main() {
    if !layers::READABLE {
        println!("mac_surface_layers: macOS only");
        return;
    }
    let event_loop = EventLoop::new().expect("an event loop");
    let mut check = Check::default();
    event_loop.run_app(&mut check).expect("the event loop runs");
    assert!(check.done, "the check ran");
}

#[derive(Default)]
struct Check {
    done: bool,
}

impl ApplicationHandler for Check {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.done {
            return;
        }
        self.done = true;
        let attributes = Window::default_attributes()
            .with_title("ned mac_surface_layers")
            .with_transparent(true)
            .with_visible(false);
        let window = Arc::new(event_loop.create_window(attributes).expect("a window"));
        let shown = || layers::of(&window).expect("an AppKit view");
        let mut gpu = Gpu::init(RenderBackend::Auto).expect("a Metal device");
        let mut target =
            WindowTarget::new(&mut gpu, Arc::clone(&window), (400, 300), 0.7).expect("a surface");
        assert_eq!(shown(), [false], "one translucent layer at 70");
        for opacity in [1.0, 0.7, 1.0, 0.7] {
            target = target
                .set_opacity(&gpu, Arc::clone(&window), opacity)
                .expect("configured");
            let opaque = opacity >= 1.0;
            assert_eq!(
                shown(),
                [opaque],
                "one layer, opaque only at 100, after {opacity}"
            );
            assert_eq!(target.opaque(), opaque, "subpixel text only at 100");
            println!("mac_surface_layers: at {opacity}: layers {:?}", shown());
        }
        // On Metal, recovery after surface loss or a device error reuses the surface and its layer.
        target = target.recreate(&gpu, Arc::clone(&window)).expect("made again");
        assert_eq!(shown(), [false], "one layer after a recreate");
        drop(target);
        let opaque = WindowTarget::new(&mut gpu, Arc::clone(&window), (400, 300), 1.0).expect("a surface");
        drop(opaque);
        let again = WindowTarget::new(&mut gpu, Arc::clone(&window), (400, 300), 0.7).expect("a surface");
        println!(
            "mac_surface_layers: a new surface per change (before the fix) leaves layers {:?}",
            shown()
        );
        drop(again);
        drop(gpu);
        layers::drop_surfaces(&window);
        assert_eq!(
            shown(),
            [] as [bool; 0],
            "no layer left once the surfaces are dropped"
        );
        let mut gpu = Gpu::init(RenderBackend::Auto).expect("a new Metal device");
        let target = WindowTarget::new(&mut gpu, Arc::clone(&window), (400, 300), 0.7).expect("a surface");
        assert_eq!(shown(), [false], "one translucent layer on the new device");
        let target = target
            .set_opacity(&gpu, Arc::clone(&window), 1.0)
            .expect("configured");
        assert_eq!(shown(), [true], "one opaque layer at 100 on the new device");
        drop(target);
        println!("mac_surface_layers: ok");
        event_loop.exit();
    }

    fn window_event(&mut self, _: &ActiveEventLoop, _: WindowId, _: WindowEvent) {}
}
