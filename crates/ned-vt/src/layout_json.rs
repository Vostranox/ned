// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Packed `GhosttyCell` bit positions depend on the linked build. Read them from
//! `ghostty_type_json()`.

use serde_json::Value;

use crate::backend::VtError;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BitField {
    pub lsb: u32,
    pub width: u32,
}

impl BitField {
    #[inline]
    pub fn get(self, word: u64) -> u64 {
        (word >> self.lsb) & self.mask_low()
    }

    pub fn mask(self) -> u64 {
        self.mask_low() << self.lsb
    }

    fn mask_low(self) -> u64 {
        if self.width >= 64 {
            u64::MAX
        } else {
            (1 << self.width) - 1
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CellLayout {
    /// What `content` holds: 0 a code point, 1 a code point starting a grapheme, 2 a palette background,
    /// 3 an RGB background.
    pub content_tag: BitField,
    pub codepoint: BitField,
    pub palette: BitField,
    pub rgb: [BitField; 3],
    /// The page-local style id (0 is the default style).
    pub style_id: BitField,
    /// 0 narrow, 1 wide, 2 spacer tail, 3 spacer head.
    pub wide: BitField,
    pub hyperlink: BitField,
}

impl CellLayout {
    pub fn parse(manifest: &str) -> Result<Self, VtError> {
        let root: Value =
            serde_json::from_str(manifest).map_err(|e| VtError::Layout(format!("not JSON: {e}")))?;
        let bits = &root["types"]["GhosttyCell"]["bits"];
        let content = field(bits, 64, "content")?;
        let arms = &bits["content"]["arms"];
        let inner = |arm: &str, name: &str| {
            field(&arms[arm]["bits"], content.width, name).map(|f| BitField {
                lsb: content.lsb + f.lsb,
                width: f.width,
            })
        };
        Ok(Self {
            content_tag: field(bits, 64, "content_tag")?,
            codepoint: inner("CODEPOINT", "codepoint")?,
            palette: inner("BG_COLOR_PALETTE", "index")?,
            rgb: [
                inner("BG_COLOR_RGB", "r")?,
                inner("BG_COLOR_RGB", "g")?,
                inner("BG_COLOR_RGB", "b")?,
            ],
            style_id: field(bits, 64, "style_id")?,
            wide: field(bits, 64, "wide")?,
            hyperlink: field(bits, 64, "hyperlink")?,
        })
    }

    /// Protection and OSC 133 marks do not change what is drawn.
    pub fn presentation_mask(&self) -> u64 {
        self.content_tag.mask()
            | self.codepoint.mask()
            | self.palette.mask()
            | self.rgb.iter().fold(0, |mask, f| mask | f.mask())
            | self.style_id.mask()
            | self.wide.mask()
            | self.hyperlink.mask()
    }
}

fn field(bits: &Value, limit: u32, name: &str) -> Result<BitField, VtError> {
    let number = |key: &str| {
        bits[name][key]
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .filter(|n| *n <= 64)
            .ok_or_else(|| VtError::Layout(format!("GhosttyCell has no {name}.{key}")))
    };
    let lsb = number("lsb")?;
    let width = number("width")?;
    if width == 0 || lsb + width > limit {
        return Err(VtError::Layout(format!("invalid GhosttyCell field {name}")));
    }
    Ok(BitField { lsb, width })
}

#[cfg(test)]
mod tests {
    use super::*;

    const MANIFEST: &str = include_str!("../../../tests/data/vt/cell-layout.json");

    #[test]
    fn fields_must_fit_the_word_and_their_union() {
        for (name, lsb, width) in [
            ("wide", 64, 1),
            ("style_id", 60, 8),
            ("content", 41, 24),
            ("content", 2, 23),
        ] {
            let mut root: Value = serde_json::from_str(MANIFEST).unwrap();
            let bits = &mut root["types"]["GhosttyCell"]["bits"][name];
            bits["lsb"] = lsb.into();
            bits["width"] = width.into();
            assert!(matches!(
                CellLayout::parse(&root.to_string()),
                Err(VtError::Layout(_))
            ));
        }
    }
}
