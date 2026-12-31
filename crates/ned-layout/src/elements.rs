// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Line elements use the same cluster widths as the renderer ([`ned_display::cluster_cells`]).
//! An ASCII byte can take a combining mark, so the fast path checks the next byte too.

use ned_base::FaceId;
use ned_display::cluster_cells;
use ned_text::{CursorRel, ProseStyle, Side, StyledText};
use unicode_segmentation::UnicodeSegmentation;

use crate::build::virt::sub_text;
use crate::conv::u32_of;
use crate::params::SizeTable;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ElemKind {
    Text,
    /// Tab stops count from the logical line start, even after a wrap.
    Tab,
    Escape,
    Virtual,
    /// Use the variable-pitch face's advance instead of a whole cell count.
    Prose,
}

/// One element: the cluster at line-relative bytes `start..end`. Inline virtual text sits at its anchor
/// (`start == end`); a replacement covers the bytes it conceals.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Elem {
    pub start: u32,
    pub end: u32,
    pub kind: ElemKind,
    /// Its cells (0 for a TAB, resolved at placement).
    pub cells: u8,
    /// A space or TAB: a word-wrap break may follow it.
    pub ws: bool,
    pub size: u8,
    /// A virtual element's piece (an index into its line's pieces).
    pub piece: u16,
    /// A virtual element's byte offset in its piece's text.
    pub offset: u16,
}

impl Elem {
    pub(crate) fn ascii(at: u32, b: u8) -> Self {
        let (kind, cells, ws) = match b {
            b'\t' => (ElemKind::Tab, 0, true),
            b' ' => (ElemKind::Text, 1, true),
            0x00..=0x1f | 0x7f => (ElemKind::Escape, 2, false),
            _ => (ElemKind::Text, 1, false),
        };
        Self {
            start: at,
            end: at.saturating_add(1),
            kind,
            cells,
            ws,
            size: 0,
            piece: 0,
            offset: 0,
        }
    }

    /// Only printable, single-cell ASCII at the default size qualifies.
    pub fn is_ascii(&self) -> bool {
        self.kind == ElemKind::Text && self.size == 0 && self.end == self.start + 1
    }

    pub fn is_buffer(&self) -> bool {
        self.kind != ElemKind::Virtual
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct InlineText {
    pub at: u32,
    pub side: Side,
    pub cursor: CursorRel,
    pub text: StyledText,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Concealed {
    pub start: u32,
    pub end: u32,
    pub replacement: Option<StyledText>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SizedText {
    pub start: u32,
    pub end: u32,
    pub pct: u16,
    pub face: FaceId,
    /// The variable-pitch style the text is set in; `None` on the grid.
    pub prose: Option<ProseStyle>,
}

/// Include only decorations that can move row breaks. They enter the line cache key.
/// Offsets are line-relative. Sort inline text by anchor, `After` before `Before`
/// except where preedit cursor rules decide the order. Conceals must be sorted
/// and disjoint. Sized text stays in drawing order.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct LineDecor {
    pub inline: Vec<InlineText>,
    pub conceal: Vec<Concealed>,
    pub sized: Vec<SizedText>,
}

impl LineDecor {
    pub fn is_empty(&self) -> bool {
        self.inline.is_empty() && self.conceal.is_empty() && self.sized.is_empty()
    }

    pub fn before(&self, cut: u32) -> Self {
        Self {
            inline: self.inline.iter().filter(|t| t.at < cut).cloned().collect(),
            conceal: self.conceal.iter().filter(|c| c.start < cut).cloned().collect(),
            sized: self.sized.iter().filter(|s| s.start < cut).cloned().collect(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Piece {
    pub start: u32,
    pub end: u32,
    pub text: StyledText,
    /// Where a cursor at the anchor is drawn; `None` for a replacement.
    pub cursor: Option<CursorRel>,
}

/// Splits `text` (one line without its break) into elements, replacing `out`.
pub fn elements(text: &str, out: &mut Vec<Elem>) {
    out.clear();
    let bytes = text.as_bytes();
    let alone = |i: usize| bytes[i] < 0x80 && bytes.get(i + 1).is_none_or(|b| *b < 0x80);
    let mut i = 0;
    while i < bytes.len() {
        if alone(i) {
            out.push(Elem::ascii(u32_of(i), bytes[i]));
            i += 1;
            continue;
        }
        // A Prepend character may join the first ASCII byte that looks
        // independent. Resume the fast path only at a grapheme boundary.
        let base = i;
        for (at, cluster) in text[base..].grapheme_indices(true) {
            let start = base + at;
            if start > base && alone(start) {
                break;
            }
            i = start + cluster.len();
            out.push(if cluster.len() == 1 {
                Elem::ascii(u32_of(start), cluster.as_bytes()[0])
            } else {
                cluster_elem(start, cluster)
            });
        }
    }
}

pub fn elements_with(
    text: &str,
    decor: &LineDecor,
    sizes: &SizeTable,
    out: &mut Vec<Elem>,
    pieces: &mut Vec<Piece>,
) {
    pieces.clear();
    if decor.inline.is_empty() && decor.conceal.is_empty() {
        elements(text, out);
    } else {
        let mut buffer = Vec::new();
        elements(text, &mut buffer);
        merge_virtual(&buffer, decor, out, pieces);
    }
    for sized in &decor.sized {
        let class = sizes.class_of(sized.pct);
        let prose = sized.prose.is_some() && sizes.prose.is_some();
        for e in out
            .iter_mut()
            .filter(|e| e.is_buffer() && sized.start <= e.start && e.start < sized.end)
        {
            e.size = class;
            if prose && matches!(e.kind, ElemKind::Text | ElemKind::Prose) {
                e.kind = ElemKind::Prose;
            } else if e.kind == ElemKind::Prose {
                // A later text on the grid over prose takes it back to the grid.
                e.kind = ElemKind::Text;
            }
        }
    }
}

fn merge_virtual(buffer: &[Elem], decor: &LineDecor, out: &mut Vec<Elem>, pieces: &mut Vec<Piece>) {
    out.clear();
    let mut inline = decor.inline.iter().peekable();
    let mut conceal = decor.conceal.iter().peekable();
    let mut k = 0;
    while k < buffer.len() {
        let at = buffer[k].start;
        while let Some(text) = inline.next_if(|t| t.at <= at) {
            push_piece(out, pieces, text.at, text.at, &text.text, Some(text.cursor));
        }
        if let Some(hidden) = conceal.next_if(|c| c.start <= at) {
            if let Some(replacement) = &hidden.replacement {
                push_piece(out, pieces, hidden.start, hidden.end, replacement, None);
            }
            while k < buffer.len() && buffer[k].start < hidden.end {
                k += 1;
            }
            continue;
        }
        out.push(buffer[k]);
        k += 1;
    }
    for text in inline {
        push_piece(out, pieces, text.at, text.at, &text.text, Some(text.cursor));
    }
}

fn push_piece(
    out: &mut Vec<Elem>,
    pieces: &mut Vec<Piece>,
    start: u32,
    end: u32,
    text: &StyledText,
    cursor: Option<CursorRel>,
) {
    // The last cluster draws to the end of the piece, so truncate its text where measurement stops.
    const LIMIT: usize = u16::MAX as usize;
    if pieces.len() >= LIMIT {
        return;
    }
    let piece = pieces.len() as u16;
    let mut kept = text.text.len();
    for (at, cluster) in text.text.grapheme_indices(true) {
        if at + cluster.len() > LIMIT {
            kept = at;
            break;
        }
        out.push(Elem {
            start,
            end,
            kind: ElemKind::Virtual,
            cells: cluster_cells(cluster).max(1),
            ws: cluster == " ",
            size: 0,
            piece,
            offset: at as u16,
        });
    }
    pieces.push(Piece {
        start,
        end,
        text: sub_text(text, 0..kept),
        cursor,
    });
}

fn cluster_elem(at: usize, cluster: &str) -> Elem {
    let control = cluster.chars().next().is_some_and(char::is_control);
    Elem {
        start: u32_of(at),
        end: u32_of(at + cluster.len()),
        kind: if control { ElemKind::Escape } else { ElemKind::Text },
        cells: cluster_cells(cluster),
        ws: false,
        size: 0,
        piece: 0,
        offset: 0,
    }
}

/// Control characters use `^@` through `^_`, `^?` for DEL and `\NNN` in octal for C1.
pub fn escape_text(cluster: &str, out: &mut String) {
    let c = cluster.chars().next().unwrap_or('\0');
    match u32::from(c) {
        0x7f => out.push_str("^?"),
        code @ 0x00..=0x1f => {
            out.push('^');
            out.push(char::from_u32(code + 0x40).unwrap_or('?'));
        }
        code => {
            out.push('\\');
            out.push_str(&format!("{code:o}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cells(s: &str) -> Vec<(u32, u8, ElemKind)> {
        let mut out = Vec::new();
        elements(s, &mut out);
        out.iter().map(|e| (e.start, e.cells, e.kind)).collect()
    }

    #[test]
    fn virtual_text_stops_at_the_byte_and_piece_limits() {
        let (mut elems, mut pieces) = (Vec::new(), Vec::new());
        let limit = usize::from(u16::MAX);
        push_piece(
            &mut elems,
            &mut pieces,
            0,
            0,
            &StyledText::plain(&"x".repeat(limit + 2), Some(FaceId(7))),
            None,
        );
        assert_eq!(elems.len(), limit);
        assert_eq!(elems[limit - 1].offset, 65_534);
        assert_eq!(pieces[0].text.text.len(), limit);
        assert_eq!(&*pieces[0].text.faces, &[(0..65_535, FaceId(7))]);
        let text = StyledText::plain("y", None);
        for _ in 0..limit {
            push_piece(&mut elems, &mut pieces, 0, 0, &text, None);
        }
        assert_eq!(pieces.len(), limit);
        assert_eq!(elems.len(), limit * 2 - 1);
        assert_eq!(elems.last().map(|e| e.piece), Some(65_534));
        assert_eq!(size_of::<Elem>(), 16);
    }

    #[test]
    fn clusters_take_their_cells() {
        use ElemKind::*;
        assert_eq!(cells("ab"), [(0, 1, Text), (1, 1, Text)]);
        assert_eq!(
            cells("e\u{301}x"),
            [(0, 1, Text), (3, 1, Text)],
            "combining marks join"
        );
        assert_eq!(cells("日本"), [(0, 2, Text), (3, 2, Text)]);
        assert_eq!(cells("👍🏽"), [(0, 2, Text)]);
        assert_eq!(cells("👩\u{200d}💻"), [(0, 2, Text)]);
        assert_eq!(cells("a\tb"), [(0, 1, Text), (1, 0, Tab), (2, 1, Text)]);
        assert_eq!(cells("\u{1}\u{85}"), [(0, 2, Escape), (1, 4, Escape)]);
        assert_eq!(
            cells("x\r"),
            [(0, 1, Text), (1, 2, Escape)],
            "a CR without LF is ^M"
        );
    }

    #[test]
    fn the_text_crate_measures_clusters_like_the_renderer() {
        let mut clusters: Vec<String> = (0u32..0x3_0000)
            .step_by(7)
            .filter_map(char::from_u32)
            .map(String::from)
            .collect();
        clusters.extend(["e\u{301}", "👍🏽", "👩\u{200d}💻", "❤\u{fe0f}", "\r\n", "\t"].map(String::from));
        for cluster in &clusters {
            assert_eq!(
                ned_text::cluster_cells(cluster),
                cluster_cells(cluster),
                "{cluster:?}"
            );
        }
    }
}
