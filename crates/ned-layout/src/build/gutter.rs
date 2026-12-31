// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Size the gutter for the whole file so scrolling and cursor motion cannot move row breaks.
//! The empty line after a final newline gets no number.

use ned_display::{Gutter, StyleId};
use ned_text::StyledText;

use super::StyleMerge;
use super::runs::face_segments;
use super::virt::text_style;
use crate::conv::u32_of;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum NumberMode {
    #[default]
    Off,
    Absolute,
    Relative,
    /// Reserve space for labels such as `jump.line` without showing numbers.
    Blank,
}

impl NumberMode {
    pub fn numbered(self) -> bool {
        matches!(self, NumberMode::Absolute | NumberMode::Relative)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct LineNumbers {
    pub mode: NumberMode,
    pub current_absolute: bool,
    pub min_digits: u32,
}

impl LineNumbers {
    pub const RELATIVE: Self = Self {
        mode: NumberMode::Relative,
        current_absolute: true,
        min_digits: 2,
    };
}

impl Default for LineNumbers {
    fn default() -> Self {
        Self {
            mode: NumberMode::Off,
            current_absolute: true,
            min_digits: 2,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct GutterStyles {
    pub number: StyleId,
    pub current: StyleId,
}

pub fn digits(numbers: &LineNumbers, lines: u32) -> u32 {
    let least = numbers.min_digits.max(1);
    if numbers.mode.numbered() {
        least.max(digits_of(lines))
    } else {
        least
    }
}

pub fn number(numbers: &LineNumbers, line: u32, cursor_line: u32, styles: &GutterStyles) -> Option<Gutter> {
    let current = line == cursor_line;
    let n = match numbers.mode {
        NumberMode::Off | NumberMode::Blank => return None,
        NumberMode::Absolute => line.saturating_add(1),
        NumberMode::Relative if current && numbers.current_absolute => line.saturating_add(1),
        NumberMode::Relative => line.abs_diff(cursor_line),
    };
    Some(Gutter {
        text: n.to_string().into_boxed_str(),
        style: if current { styles.current } else { styles.number },
        faces: Box::new([]),
        left: current && numbers.mode == NumberMode::Relative && numbers.current_absolute,
    })
}

pub fn text(text: &StyledText, current: bool, styles: &GutterStyles, merge: &mut dyn StyleMerge) -> Gutter {
    Gutter {
        text: Box::from(&*text.text),
        style: if current { styles.current } else { styles.number },
        faces: face_segments(text)
            .into_iter()
            .map(|segment| {
                let start = u32_of(segment.start);
                let style = text_style(merge, text, start, StyleId::DEFAULT);
                (start..u32_of(segment.end), style)
            })
            .filter(|(_, style)| *style != StyleId::DEFAULT)
            .collect(),
        left: false,
    }
}

pub fn digits_of(n: u32) -> u32 {
    n.max(1).ilog10() + 1
}
