// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Lay out each icon as one cell so sprites and text fallbacks align across frontends.
//! Text frames advance the braille spinner without changing the underlying row.

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Icon {
    pub name: &'static str,
    /// The bundled Symbols Nerd Font comes last in every fallback chain.
    pub glyph: &'static str,
    /// The text fallback; empty for none.
    pub fallback: &'static str,
    /// The shape the GUI draws over the glyph; `None` draws the glyph.
    pub shape: Option<IconShape>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IconShape {
    Dot,
    Ring,
    Lock,
    Warning,
    Spinner,
    Error,
    Info,
    Folder,
    FolderOpen,
    File,
    ChevronRight,
    ChevronDown,
    Check,
    Close,
    /// A filled dot sized for a UI label.
    Indicator,
    /// A hollow dot sized for a UI label.
    IndicatorRing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IconSize {
    /// About the x-height, centred on it, as a bullet sits in text (`•`).
    XHeight,
    /// About the cap height, on the baseline, as a capital stands.
    CapHeight,
    /// One em, centred on the capitals' middle.
    Em,
}

const SPINNER_FRAMES: [&str; 8] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧"];

/// The window draws three positions of the arc per braille glyph.
pub const SPINNER_STEPS_PER_GLYPH: u8 = 3;
pub const SPINNER_STEPS: u8 = SPINNER_STEPS_PER_GLYPH * SPINNER_FRAMES.len() as u8;

impl IconShape {
    pub const ALL: [IconShape; 16] = [
        IconShape::Dot,
        IconShape::Ring,
        IconShape::Lock,
        IconShape::Warning,
        IconShape::Spinner,
        IconShape::Error,
        IconShape::Info,
        IconShape::Folder,
        IconShape::FolderOpen,
        IconShape::File,
        IconShape::ChevronRight,
        IconShape::ChevronDown,
        IconShape::Check,
        IconShape::Close,
        IconShape::Indicator,
        IconShape::IndicatorRing,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            IconShape::Dot => "dot",
            IconShape::Ring => "ring",
            IconShape::Lock => "lock",
            IconShape::Warning => "warning",
            IconShape::Spinner => "spinner",
            IconShape::Error => "error",
            IconShape::Info => "info",
            IconShape::Folder => "folder",
            IconShape::FolderOpen => "folder-open",
            IconShape::File => "file",
            IconShape::ChevronRight => "chevron-right",
            IconShape::ChevronDown => "chevron-down",
            IconShape::Check => "check",
            IconShape::Close => "close",
            IconShape::Indicator => "indicator",
            IconShape::IndicatorRing => "indicator-ring",
        }
    }

    pub fn of_name(name: &str) -> Option<IconShape> {
        Self::ALL.into_iter().find(|shape| shape.name() == name)
    }

    pub const fn frames(self) -> &'static [&'static str] {
        match self {
            IconShape::Dot => &["●"],
            IconShape::Ring => &["○"],
            IconShape::Lock => &["\u{f023}"],
            IconShape::Warning => &["!"],
            IconShape::Spinner => &SPINNER_FRAMES,
            IconShape::Error => &["x"],
            IconShape::Info => &["i"],
            IconShape::Folder => &["\u{f07b}"],
            IconShape::FolderOpen => &["\u{f07c}"],
            IconShape::File => &["\u{f016}"],
            IconShape::ChevronRight => &["\u{eab6}"],
            IconShape::ChevronDown => &["\u{eab4}"],
            IconShape::Check => &["✓"],
            IconShape::Close => &["×"],
            IconShape::Indicator => &["●"],
            IconShape::IndicatorRing => &["○"],
        }
    }

    pub fn frame_of(self, text: &str) -> usize {
        self.frames().iter().position(|f| *f == text).unwrap_or(0)
    }

    pub fn size(self) -> IconSize {
        match self {
            IconShape::Dot | IconShape::Ring => IconSize::XHeight,
            IconShape::Lock
            | IconShape::Warning
            | IconShape::Spinner
            | IconShape::Error
            | IconShape::Info => IconSize::CapHeight,
            IconShape::Folder
            | IconShape::FolderOpen
            | IconShape::File
            | IconShape::ChevronRight
            | IconShape::ChevronDown
            | IconShape::Check
            | IconShape::Close
            | IconShape::Indicator
            | IconShape::IndicatorRing => IconSize::Em,
        }
    }
}

impl Icon {
    pub const DOT: Icon = Icon::shaped(IconShape::Dot);
    pub const LOCK: Icon = Icon::shaped(IconShape::Lock);
    pub const WARNING: Icon = Icon::shaped(IconShape::Warning);
    pub const SPINNER: Icon = Icon::shaped(IconShape::Spinner);

    pub const fn new(name: &'static str, glyph: &'static str, fallback: &'static str) -> Icon {
        Icon {
            name,
            glyph,
            fallback,
            shape: None,
        }
    }

    const fn shaped(shape: IconShape) -> Icon {
        let glyph = shape.frames()[0];
        Icon {
            name: shape.name(),
            glyph,
            fallback: glyph,
            shape: Some(shape),
        }
    }

    pub fn frame(self, k: usize) -> &'static str {
        match self.shape {
            Some(shape) => shape.frames()[k % shape.frames().len()],
            None => self.glyph,
        }
    }
}
