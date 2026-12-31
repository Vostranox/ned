// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use super::*;

/// An unknown index shows as `?`. Zero means there is no current match.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Shown {
    pub(super) total: usize,
    pub(super) index: Option<usize>,
}

impl Shown {
    pub(super) fn of(count: Count) -> Shown {
        Shown {
            total: count.total,
            index: Some(count.index.unwrap_or(0)),
        }
    }
}

pub(super) fn search_words(frame: &Frame, opoint: Pos) -> String {
    let mut words = String::new();
    if frame.found == Found::No {
        words.push_str("failing ");
    }
    if frame.wrapped {
        let over = if frame.forward {
            frame.point > opoint
        } else {
            frame.point < opoint
        };
        words.push_str(if over { "overwrapped " } else { "wrapped " });
    }
    if frame.found == Found::No && frame.query.case_sensitive() {
        words.push_str("case-sensitive ");
    }
    if frame.query.regexp {
        words.push_str("regexp ");
    }
    words.push_str("search");
    if !frame.forward {
        words.push_str(" backward");
    }
    let mut chars = words.chars();
    let mut out = String::with_capacity(words.len());
    if let Some(first) = chars.next() {
        out.extend(first.to_uppercase());
        out.push_str(chars.as_str());
    }
    out
}

fn count_shown(frame: &Frame, count: Option<Shown>) -> Option<String> {
    let count = count.filter(|_| !frame.query.text.is_empty() && frame.error.is_none())?;
    let index = count.index.map_or_else(|| String::from("?"), |i| i.to_string());
    Some(format!("{index}/{}", count.total))
}

pub(super) fn prompt_label(frame: &Frame, opoint: Pos, count: Option<Shown>) -> String {
    let mut label = search_words(frame, opoint);
    if let Some(count) = count_shown(frame, count) {
        label.push_str(TAG_GAP);
        label.push_str(&count);
    }
    label.push_str(": ");
    label
}

const TAG_GAP: &str = "  ";

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct LineFaces {
    pub(super) dimmed: Option<FaceId>,
    pub(super) tag: Option<FaceId>,
    pub(super) failing: Option<FaceId>,
}

impl LineFaces {
    pub(super) fn of(ed: &Editor) -> LineFaces {
        let dimmed = ed
            .reg
            .faces
            .id(PLACEHOLDER_FACE)
            .or_else(|| ed.reg.faces.id(DIMMED_FACE));
        LineFaces {
            dimmed,
            tag: ed.reg.faces.id(TAG_FACE).or(dimmed),
            failing: ed
                .reg
                .faces
                .id(FAILING_TAG_FACE)
                .or_else(|| ed.reg.faces.id(FAILING_FACE)),
        }
    }
}

/// On a narrow row the echo area can drop the tag and keep the count.
pub(super) fn echo_line(
    frame: &Frame,
    opoint: Pos,
    count: Option<Shown>,
    suffix: &str,
    faces: LineFaces,
) -> EchoLine {
    let words = search_words(frame, opoint);
    let mut line = EchoLine::default();
    if frame.query.text.is_empty() {
        line.text = format!("{words}{suffix}");
        line.faces.extend(faces.dimmed.map(|face| (0..words.len(), face)));
        return line;
    }
    let left = format!("{}{suffix}", char_descriptions(&frame.query.text));
    let right = left.len() + TAG_GAP.len();
    line.text = format!("{left}{TAG_GAP}{words}");
    if let Some(count) = count_shown(frame, count) {
        line.text.push_str(TAG_GAP);
        line.text.push_str(&count);
    }
    let tag = right..right + words.len();
    line.faces
        .extend(faces.dimmed.map(|face| (tag.end..line.text.len(), face)));
    let tag_face = if frame.found == Found::No {
        faces.failing
    } else {
        faces.tag
    };
    line.faces.extend(tag_face.map(|face| (tag.clone(), face)));
    line.right = Some(right);
    line.tag = tag_face.map(|face| (tag.end, face));
    line
}

pub(super) fn prompt_suffix(frame: &Frame, pending: bool, note: Option<&str>) -> String {
    let mut out = String::new();
    if let Some(error) = &frame.error {
        out.push_str(&format!(" [{error}]"));
    }
    if pending {
        out.push_str(" [searching…]");
    }
    if let Some(note) = note {
        out.push_str(&format!(" [{note}]"));
    }
    out
}

pub(super) fn moved_note(moved: usize, of: usize) -> String {
    format!(" [{moved} of {of} cursors moved]")
}

/// `s` with ASCII control characters in caret notation, such as `^J` for a newline.
pub(crate) fn char_descriptions(s: &str) -> Cow<'_, str> {
    if !s.chars().any(char::is_control) {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match u32::from(c) {
            0x7f => out.push_str("^?"),
            code @ 0..0x20 => {
                out.push('^');
                out.extend(char::from_u32(code + 0x40));
            }
            _ => out.push(c),
        }
    }
    Cow::Owned(out)
}
