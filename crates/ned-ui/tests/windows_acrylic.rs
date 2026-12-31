// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Run on the Windows 11 desktop. The hidden window needs neither focus nor screenshot permission.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use std::sync::Arc;
use std::time::{Duration, Instant};

use ned_display::{Backdrop, RenderBackend};
use ned_platform::gui::blur::{self, Applied, Blur, Compositor, Material, Protocol};
use ned_render::{Gpu, WindowTarget};
use winit::application::ApplicationHandler;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::window::{Window, WindowId};

struct Frame {
    native: Box<dyn Compositor>,
    blur: Blur,
    _surface: WindowTarget,
    _gpu: Gpu,
    _window: Arc<Window>,
}

#[derive(Default)]
struct Check {
    frame: Option<Frame>,
    deadline: Option<Instant>,
    finished: bool,
}

const MATERIAL: Material = Material {
    radius: 24.0,
    tint: (28, 32, 48),
    opacity: 70,
};

impl ApplicationHandler for Check {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.frame.is_some() {
            return;
        }
        let attrs = Window::default_attributes()
            .with_transparent(true)
            .with_visible(false);
        let window = Arc::new(event_loop.create_window(attrs).expect("hidden HWND"));
        let mut native = blur::compositor_of(&window);
        if !native.offers(Protocol::Acrylic) {
            println!("windows_acrylic: the desktop has no host backdrop support");
            self.finished = true;
            event_loop.exit();
            return;
        }
        let mut blur = Blur::default();
        assert_eq!(
            blur.follow(&mut *native, Backdrop::Glass, MATERIAL),
            Applied::Asked(Protocol::Acrylic)
        );
        let mut gpu = Gpu::init(RenderBackend::Dx12).expect("DX12");
        let surface =
            WindowTarget::new(&mut gpu, Arc::clone(&window), (320, 200), 0.7).expect("DX12 surface");
        assert!(!surface.opaque());
        native
            .bind_surface(surface.native_surface().as_deref())
            .expect("attach editor visual");
        let deadline = Instant::now() + Duration::from_secs(10);
        self.deadline = Some(deadline);
        event_loop.set_control_flow(ControlFlow::WaitUntil(deadline));
        self.frame = Some(Frame {
            native,
            blur,
            _surface: surface,
            _gpu: gpu,
            _window: window,
        });
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let Some(frame) = &mut self.frame else {
            return;
        };
        if !frame.native.ready().expect("composition commit") {
            assert!(
                self.deadline.is_some_and(|at| Instant::now() < at),
                "desktop target never committed"
            );
            return;
        }
        let native = &mut *frame.native;
        let material = Material {
            radius: 12.5,
            ..MATERIAL
        };
        assert_eq!(
            frame.blur.follow(native, Backdrop::Blur, material),
            Applied::Asked(Protocol::Acrylic)
        );
        assert_eq!(
            frame.blur.follow(
                native,
                Backdrop::Blur,
                Material {
                    radius: 0.0,
                    ..material
                }
            ),
            Applied::Withdrawn
        );
        assert_eq!(
            frame.blur.follow(
                native,
                Backdrop::Blur,
                Material {
                    opacity: 100,
                    ..material
                }
            ),
            Applied::Kept
        );
        self.finished = true;
        event_loop.exit();
    }

    fn window_event(&mut self, _: &ActiveEventLoop, _: WindowId, _: WindowEvent) {}
}

fn main() {
    if !ned_platform::RUNNING_ON_WINDOWS || !ned_platform::test_tools::on_a_desktop() {
        println!("windows_acrylic: requires the Windows desktop");
        return;
    }
    let mut check = Check::default();
    EventLoop::new()
        .expect("event loop")
        .run_app(&mut check)
        .expect("run");
    assert!(check.finished, "material applied and withdrawn");
}
