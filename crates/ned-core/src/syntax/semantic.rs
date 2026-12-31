// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Server highlights, kept apart from the trees so a new parse or a grammar loading cannot displace
//! them. Like a tree, a result stays in its original coordinates. Paint searches by mapped token end
//! and merges only the visible portions of the tokens.

use std::ops::Range;
use std::sync::LazyLock;

use ned_base::{BufferId, Pos, Version};
use ned_lang::syntax::CharCursor;
use ned_lang::{Face, HighlightSpan};
use ned_text::Text;

use super::composed::{self, Composed, Step};
use super::decorator::{FaceTable, faces};
use super::state::{SyntaxState, next_epoch};
use crate::editor::Editor;

/// Captures in the same family keep the language query's more specific face. A dotted name
/// inherits its nearest listed prefix. A macro can look like a function call or a constant.
const FAMILIES: &[&[&str]] = &[
    &["function", "function.macro"],
    &["type"],
    &[
        "constant",
        "type.enum.variant",
        "constructor",
        "number",
        "boolean",
        "function.macro",
    ],
    &["variable", "property"],
    &["module", "namespace"],
    &["comment"],
    &["operator", "punctuation", "keyword"],
    &["string"],
];

/// One bit per family, indexed by capture so paint never compares names.
static FAMILIES_BY_FACE: LazyLock<Vec<u16>> = LazyLock::new(|| {
    Face::all()
        .map(|face| {
            let mut name = face.capture();
            while let Some(capture) = name {
                let mut mask = 0;
                for (i, family) in FAMILIES.iter().enumerate() {
                    if family.contains(&capture) {
                        mask |= 1 << i;
                    }
                }
                if mask != 0 {
                    return mask;
                }
                name = capture.rsplit_once('.').map(|(parent, _)| parent);
            }
            0
        })
        .collect()
});

pub struct Token {
    pub range: Range<Pos>,
    pub face: Face,
    families: u16,
    gaps_only: bool,
}

impl Token {
    /// The unmodified capture determines the category. For example, a readonly variable can
    /// supply the constant face for a missed name but still agrees with a variable capture.
    pub fn new(range: Range<Pos>, kind: Face) -> Self {
        Self {
            range,
            face: kind,
            families: FAMILIES_BY_FACE[kind.index()],
            // An operator can also be part of a name, such as the C++ function `operator[]`.
            gaps_only: kind.capture() == Some("operator"),
        }
    }

    fn keeps(&self, face: Face) -> bool {
        self.gaps_only || self.face == face || self.families & FAMILIES_BY_FACE[face.index()] != 0
    }
}

pub(super) struct Layer {
    spans: Vec<Token>,
    change: Composed,
    text: Text,
    pub(super) synced: Version,
    pub(super) faces: FaceTable,
    pub(super) epoch: u64,
}

/// Supply sorted, disjoint captures. Stale results leave the previous colours in place.
pub fn set(ed: &mut Editor, b: BufferId, version: Version, spans: Vec<Token>) {
    ed.flush(b);
    if ed.buffers.get(b).is_none_or(|buffer| buffer.version() != version) {
        return;
    }
    if spans.is_empty() {
        clear(ed, b);
        return;
    }
    let faces = faces(ed);
    if let Some(buffer) = ed.buffers.get_mut(b) {
        let text = buffer.text().clone();
        buffer.ext.insert(Layer {
            spans,
            change: Composed::new(text.clone(), version),
            text,
            synced: version,
            faces,
            epoch: next_epoch(),
        });
        if let Some(state) = buffer.ext.get_mut::<SyntaxState>() {
            state.repaint();
        }
    }
}

pub fn clear(ed: &mut Editor, b: BufferId) {
    if let Some(buffer) = ed.buffers.get_mut(b)
        && buffer.ext.remove::<Layer>().is_some()
        && let Some(state) = buffer.ext.get_mut::<SyntaxState>()
    {
        state.repaint();
    }
}

/// Server tokens must follow edits even in buffers without a grammar.
pub(super) fn sync(ed: &mut Editor, b: BufferId) {
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return;
    };
    let Some(layer) = buffer.ext.get::<Layer>() else {
        return;
    };
    let version = buffer.version();
    if layer.synced == version {
        return;
    }
    let changes = buffer
        .changes()
        .since(layer.synced)
        .unwrap_or_else(|| composed::synthetic(&layer.text, buffer.text()));
    let (text, ext) = buffer.text_and_ext();
    if let Some(layer) = ext.get_mut::<Layer>() {
        layer.change.push(&Step::new(&changes, &layer.text, text));
        layer.synced = version;
        layer.text = text.clone();
    }
}

impl Layer {
    /// A boundary edit leaves the token's original bytes intact. They no longer name the same
    /// identifier when the edit extends it or removes a separator between two names.
    fn changed(&self, token: &Token, start: Pos, chars: &CharCursor<'_>) -> bool {
        if self.change.is_identity() {
            return false;
        }
        if self.change.touched(token.range.clone()) {
            return true;
        }
        let end = start + token.range.len();
        let ident = |c: char| c == '_' || c.is_alphanumeric();
        self.change.written_in(start..end).iter().any(|write| {
            (write.end == start && chars.before(start).is_some_and(ident))
                || (write.start == end && chars.at(end).is_some_and(ident))
        })
    }

    pub(super) fn refine(&self, parts: &[Range<Pos>], syntax: &mut Vec<HighlightSpan>) {
        let chars = CharCursor::new(&self.text);
        let mut out = Vec::with_capacity(syntax.len());
        let mut under = syntax.drain(..).peekable();
        let mut emit = |range: Range<Pos>, face| {
            if !range.is_empty() {
                out.push(HighlightSpan { range, face });
            }
        };
        for part in parts {
            let from = self
                .spans
                .partition_point(|s| self.change.end_to_new(s.range.end) <= part.start);
            for token in &self.spans[from..] {
                let start = self.change.to_new(token.range.start);
                if start >= part.end {
                    break;
                }
                if self.changed(token, start, &chars) {
                    continue;
                }
                let mut range = start.max(part.start)..(start + token.range.len()).min(part.end);
                if range.is_empty() {
                    continue;
                }
                while let Some(run) = under.peek_mut().filter(|s| s.range.start < range.end) {
                    if run.range.end <= range.start {
                        emit(run.range.clone(), run.face);
                    } else if token.keeps(run.face) {
                        emit(range.start..run.range.start, token.face);
                        range.start = run.range.end;
                        if range.is_empty() {
                            break;
                        }
                        emit(run.range.clone(), run.face);
                    } else {
                        emit(run.range.start..range.start, run.face);
                        if run.range.end > range.end {
                            run.range.start = range.end;
                            break;
                        }
                    }
                    under.next();
                }
                emit(range, token.face);
            }
        }
        out.extend(under);
        *syntax = out;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ned_text::ChangeSet;

    fn span(range: Range<Pos>, name: &str) -> HighlightSpan {
        HighlightSpan {
            range,
            face: Face::by_name(name).unwrap(),
        }
    }

    fn token(range: Range<Pos>, name: &str) -> Token {
        Token::new(range, Face::by_name(name).unwrap())
    }

    fn sample() -> Layer {
        let text = Text::from("size() + push_back()");
        Layer {
            spans: vec![token(0..4, "function"), token(9..18, "function.method")],
            change: Composed::new(text.clone(), Version(1)),
            text,
            synced: Version(1),
            faces: FaceTable::default(),
            epoch: next_epoch(),
        }
    }

    #[test]
    fn edits_shift_intact_names_and_expose_syntax_inside_touched_names() {
        for (edit, insert) in [
            (10..10, "X"),
            (12..14, ""),
            (9..18, "other"),
            (9..9, "é"),
            (9..9, "_"),
            (18..18, "s"),
            (18..18, "2"),
        ] {
            let mut layer = sample();
            let mut edits = ChangeSet::builder(layer.text.len());
            edits.insert(0, "é ");
            edits.insert(4, " ");
            edits.replace(edit, insert);
            let edits = edits.build();
            let mut after = layer.text.clone();
            edits.apply(&mut after);
            layer.change.push(&Step::new(&edits, &layer.text, &after));
            layer.text = after.clone();
            let all = 0..after.len();
            let mut spans = vec![span(all.clone(), "variable")];
            layer.refine(std::slice::from_ref(&all), &mut spans);
            assert_eq!(
                spans,
                [
                    span(0..3, "variable"),
                    span(3..7, "function"),
                    span(7..after.len(), "variable")
                ]
            );
        }
    }

    #[test]
    fn deleting_the_separator_between_names_releases_both_tokens() {
        let mut layer = sample();
        let mut edits = ChangeSet::builder(layer.text.len());
        edits.replace(4..9, "");
        let edits = edits.build();
        let mut after = layer.text.clone();
        edits.apply(&mut after);
        layer.change.push(&Step::new(&edits, &layer.text, &after));
        layer.text = after;
        let all = 0..layer.text.len();
        let mut syntax = vec![span(all.clone(), "variable")];
        layer.refine(std::slice::from_ref(&all), &mut syntax);
        assert_eq!(syntax, [span(all, "variable")]);
    }
}
