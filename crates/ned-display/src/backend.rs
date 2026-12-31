// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `ned_platform::gpu::BACKENDS` lists the backends built for the platform.

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum RenderBackend {
    /// Automatic backend selection. Prefers a GPU driving the display, then a low-power adapter.
    #[default]
    Auto,
    Vulkan,
    Dx12,
    Metal,
}

impl RenderBackend {
    pub const ALL: [RenderBackend; 4] = [
        RenderBackend::Auto,
        RenderBackend::Vulkan,
        RenderBackend::Dx12,
        RenderBackend::Metal,
    ];

    pub fn name(self) -> &'static str {
        match self {
            RenderBackend::Auto => "auto",
            RenderBackend::Vulkan => "vulkan",
            RenderBackend::Dx12 => "dx12",
            RenderBackend::Metal => "metal",
        }
    }

    pub fn from_name(name: &str) -> Option<RenderBackend> {
        Self::ALL.into_iter().find(|backend| backend.name() == name)
    }
}
