// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

/// `render.backend` choices in `auto` preference order. macOS excludes MoltenVK.
pub const BACKENDS: &[&str] = if cfg!(windows) {
    &["dx12", "vulkan"]
} else if cfg!(target_os = "macos") {
    &["metal"]
} else {
    &["vulkan"]
};
