// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Cache platform fallback lists so glyph lookups scan coverage in memory without calling `FcFontMatch`.

use ned_platform::fonts::{FallbackFace, FontError, FontSource, covering};
use unicode_width::UnicodeWidthChar;

use super::book::FontStyle;

#[derive(Debug, Default)]
pub(crate) struct FallbackLists {
    styles: [Vec<FallbackFace>; 4],
    color: Vec<FallbackFace>,
}

impl FallbackLists {
    pub fn load(source: &dyn FontSource, family: &str, lang: Option<&str>) -> Result<Self, FontError> {
        let mut lists = FallbackLists::default();
        for style in FontStyle::ALL {
            lists.styles[style.index()] = source.fallback_list(&style.spec(family), lang, false)?;
        }
        lists.color = source.fallback_list(&FontStyle::Regular.spec(family), lang, true)?;
        Ok(lists)
    }

    /// Within each list, Han characters try the fallback language's faces first.
    pub fn candidates(&self, c: char, style: FontStyle, color: bool) -> impl Iterator<Item = &FallbackFace> {
        let text = self.styles[style.index()].as_slice();
        let (first, then) = if color {
            (self.color.as_slice(), text)
        } else {
            (text, [].as_slice())
        };
        covering(first, c).chain(covering(then, c))
    }
}

/// Within emoji blocks, wide characters approximate `Emoji_Presentation`.
/// ❤ and ☺ need VS16 to request colour.
pub(crate) fn is_emoji_presentation(c: char) -> bool {
    let code = u32::from(c);
    c.width() == Some(2) && ((0x2300..0x2c00).contains(&code) || (0x1_f000..0x1_fb00).contains(&code))
}

/// ZWJ also joins non-emoji scripts. Only pictographic bases imply emoji.
fn pictographic(c: char) -> bool {
    let code = u32::from(c);
    (0x2600..0x27c0).contains(&code) || (0x1_f000..0x1_fb00).contains(&code) || is_emoji_presentation(c)
}

/// A regional indicator: two of them make a flag.
fn regional_indicator(c: char) -> bool {
    ('\u{1f1e6}'..='\u{1f1ff}').contains(&c)
}

/// VS15 requests text even for a sequence that would otherwise use colour.
pub(crate) fn wants_color(cluster: &str) -> bool {
    let mut chars = cluster.chars();
    let Some(base) = chars.next() else {
        return false;
    };
    let mut sequence = regional_indicator(base);
    for c in chars {
        match c {
            '\u{fe0e}' => return false,
            '\u{fe0f}' | '\u{20e3}' | '\u{1f3fb}'..='\u{1f3ff}' | '\u{e0020}'..='\u{e007f}' => {
                sequence = true
            }
            '\u{200d}' => sequence |= pictographic(base),
            _ => {}
        }
    }
    sequence || is_emoji_presentation(base)
}

/// Whether the coverage check requires a glyph for `c`. Joiners, variation selectors VS1–VS256 and tag
/// characters steer the shaping of their cluster and need no glyph in the face that draws it.
pub(crate) fn shows(c: char) -> bool {
    !matches!(c, '\u{200c}' | '\u{200d}' | '\u{fe00}'..='\u{fe0f}' | '\u{e0100}'..='\u{e01ef}' | '\u{e0020}'..='\u{e007f}')
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ned_platform::fonts::{Coverage, FaceRef};

    use super::*;

    fn face(name: &str, chars: &[char], color: bool) -> FallbackFace {
        FallbackFace {
            face: FaceRef {
                path: format!("/fonts/{name}.ttf").into(),
                index: 0,
                instance: 0,
                name: name.into(),
            },
            coverage: Arc::new(Coverage::of_chars(chars.iter().copied())),
            color,
            han_first: false,
        }
    }

    #[test]
    fn han_characters_try_the_languages_own_faces_first_and_then_the_others() {
        let mut lists = FallbackLists::default();
        let own = FallbackFace {
            han_first: true,
            ..face("japanese", &['日', '∀'], false)
        };
        lists.styles[0] = vec![face("chinese", &['日', '∀', '们'], false), own];
        let names = |c| -> Vec<&str> {
            let faces = lists.candidates(c, FontStyle::Regular, false);
            faces.map(|f| f.face.name.as_str()).collect()
        };
        assert_eq!(names('日'), ["japanese", "chinese"]);
        assert_eq!(names('们'), ["chinese"]);
        assert_eq!(
            names('∀'),
            ["chinese", "japanese"],
            "other characters go by the list"
        );
    }

    #[test]
    fn clusters_ask_for_colour_by_their_sequence() {
        for emoji in [
            "👍",
            "👍🏽",
            "👩\u{200d}💻",
            "🇯🇵",
            "❤\u{fe0f}",
            "1\u{fe0f}\u{20e3}",
            "✨",
        ] {
            assert!(wants_color(emoji), "{emoji:?} is a colour emoji");
        }
        for text in ["❤", "☺", "e\u{301}", "a", "✨\u{fe0e}", "क\u{94d}\u{200d}"] {
            assert!(!wants_color(text), "{text:?} is text");
        }
        assert!(!wants_color("日\u{e0100}"));
        for c in ['e', '\u{301}', '日'] {
            assert!(shows(c), "{c:?}");
        }
        for c in ['\u{200d}', '\u{fe0f}', '\u{e0100}', '\u{e01ef}'] {
            assert!(!shows(c), "{c:?}");
        }
    }
}
