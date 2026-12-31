// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! CoreText already smooths glyphs for blending in sRGB. Neutral gamma and contrast
//! avoid a second correction in the shader on macOS.

pub const GAMMA: f64 = if cfg!(target_os = "macos") { 1.0 } else { 1.8 };

/// Grayscale contrast stays at full strength up to half brightness and tapers to zero at 0.75.
pub const CONTRAST: f64 = if cfg!(target_os = "macos") { 0.0 } else { 1.0 };
