// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! This test has its own binary so its device is the process's only one. Creating devices on several
//! threads at once can crash the Vulkan loader.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use ned_display::RenderBackend;
use ned_platform::gpu::BACKENDS;
use ned_render::Gpu;

/// `render.backend` validation would reject this choice before it reached `Gpu::init`.
#[test]
fn a_backend_without_a_device_falls_back_to_auto() {
    let lacking = RenderBackend::ALL
        .into_iter()
        .find(|backend| *backend != RenderBackend::Auto && !BACKENDS.contains(&backend.name()))
        .expect("a backend this platform lacks");
    let gpu = Gpu::init(lacking).expect("auto's device");
    assert_eq!(gpu.backend(), lacking, "made for the value asked for");
    assert!(gpu.refused().is_some_and(|why| !why.is_empty()), "{gpu:?}");
    let on = &gpu.adapter().backend;
    assert!(
        BACKENDS.iter().any(|name| on.eq_ignore_ascii_case(name)),
        "an adapter on one of the platform's backends: {on}"
    );
}
