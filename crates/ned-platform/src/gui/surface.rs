// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Blend in sRGB space on an 8-bit non-sRGB target to preserve theme colours.
//! Mesa may list `Rgba16Float` first, which wgpu maps to extended-linear sRGB.
//! DX12 HWND swapchains offer only opaque alpha.
//! Mesa on Wayland uses premultiplied alpha for translucency. Metal uses postmultiplied alpha.

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PixelFormat {
    Bgra8Unorm,
    Rgba8Unorm,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AlphaMode {
    Auto,
    Opaque,
    PreMultiplied,
    PostMultiplied,
    Inherit,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SurfaceCaps {
    pub formats: Vec<PixelFormat>,
    pub alpha_modes: Vec<AlphaMode>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SurfacePlan {
    /// The index of the chosen format in [`SurfaceCaps::formats`].
    pub format: usize,
    pub alpha: AlphaMode,
    pub translucent: bool,
    /// One frame minimizes input latency when the editor's GPU work is small.
    pub max_frame_latency: u32,
}

/// `None` leaves the fallback format to the caller.
pub fn surface_plan(caps: &SurfaceCaps, opacity: f32) -> Option<SurfacePlan> {
    let format = [PixelFormat::Bgra8Unorm, PixelFormat::Rgba8Unorm]
        .iter()
        .find_map(|wanted| caps.formats.iter().position(|f| f == wanted))?;
    let offers = |mode| caps.alpha_modes.contains(&mode);
    let translucent_mode = [AlphaMode::PreMultiplied, AlphaMode::PostMultiplied]
        .into_iter()
        .find(|mode| offers(*mode));
    let (alpha, translucent) = match translucent_mode {
        Some(mode) if opacity < 1.0 => (mode, true),
        _ if offers(AlphaMode::Opaque) => (AlphaMode::Opaque, false),
        _ => (
            caps.alpha_modes.first().copied().unwrap_or(AlphaMode::Auto),
            false,
        ),
    };
    Some(SurfacePlan {
        format,
        alpha,
        translucent,
        max_frame_latency: 1,
    })
}
