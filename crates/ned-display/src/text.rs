// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The platform supplies default gamma and contrast for live `font.*` settings.

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Antialiasing {
    /// Fall back to grayscale for translucent frames, scales of 2 or more, colour glyphs
    /// or GPUs without dual-source blending.
    Subpixel,
    #[default]
    Grayscale,
}

impl Antialiasing {
    pub const ALL: [Antialiasing; 2] = [Antialiasing::Subpixel, Antialiasing::Grayscale];

    pub fn name(self) -> &'static str {
        match self {
            Antialiasing::Subpixel => "subpixel",
            Antialiasing::Grayscale => "grayscale",
        }
    }

    pub fn from_name(name: &str) -> Option<Antialiasing> {
        Self::ALL.into_iter().find(|aa| aa.name() == name)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SubpixelOrder {
    #[default]
    Rgb,
    Bgr,
}

impl SubpixelOrder {
    pub const ALL: [SubpixelOrder; 2] = [SubpixelOrder::Rgb, SubpixelOrder::Bgr];

    pub fn name(self) -> &'static str {
        match self {
            SubpixelOrder::Rgb => "rgb",
            SubpixelOrder::Bgr => "bgr",
        }
    }

    pub fn from_name(name: &str) -> Option<SubpixelOrder> {
        Self::ALL.into_iter().find(|order| order.name() == name)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TextRendering {
    pub antialiasing: Antialiasing,
    pub subpixel_order: SubpixelOrder,
    pub hinting: bool,
    /// Round glyph positions to quarter pixels instead of whole pixels.
    pub subpixel_positioning: bool,
    /// The display gamma the coverage is corrected for, 1.0–2.2; 1.0 corrects nothing (`font.gamma`).
    pub gamma: f32,
    /// Grayscale coverage boost for light text on dark backgrounds.
    pub contrast: f32,
    /// Coverage boost for subpixel glyphs.
    pub subpixel_contrast: f32,
}

impl TextRendering {
    /// Subpixel antialiasing is opt-in because dual-source blending can nearly double GPU time.
    pub const DEFAULT: TextRendering = TextRendering {
        antialiasing: Antialiasing::Grayscale,
        subpixel_order: SubpixelOrder::Rgb,
        hinting: true,
        subpixel_positioning: true,
        gamma: 1.8,
        contrast: 1.0,
        subpixel_contrast: 0.5,
    };

    /// PNG scenes use this with a possible quarter-pixel positioning override.
    pub const PLAIN: TextRendering = TextRendering {
        antialiasing: Antialiasing::Grayscale,
        subpixel_order: SubpixelOrder::Rgb,
        hinting: false,
        subpixel_positioning: false,
        gamma: 1.0,
        contrast: 0.0,
        subpixel_contrast: 0.0,
    };
}

impl Default for TextRendering {
    fn default() -> Self {
        Self::DEFAULT
    }
}
