// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Tree nodes override syntax at specific byte positions. Until the next parse,
//! map lookups back through edits to avoid moving every override per keystroke.

use std::cell::Cell;
use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};

use ned_base::Pos;
use ned_text::{ChangeSet, Text, TxMap};
use regex::Regex;
use tree_sitter::Node;

use super::node::{last_child, node_at};
use super::table::{Class, Entry};

/// Generation 0 means no overrides.
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

/// Recomputing starts a generation and invalidates parse checkpoints. Moving
/// entries preserves the generation because edits already invalidate checkpoints.
#[derive(Clone, Debug, Default)]
pub struct Overrides {
    entries: Vec<(Pos, Entry)>,
    generation: u64,
}

impl PartialEq for Overrides {
    fn eq(&self, other: &Self) -> bool {
        self.entries == other.entries
    }
}

impl Eq for Overrides {}

impl Overrides {
    pub const fn new() -> Self {
        Self {
            entries: Vec::new(),
            generation: 0,
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn from_entries(mut entries: Vec<(Pos, Entry)>) -> Self {
        // A stable sort keeps the order of entries for one position, so the last of them survives.
        entries.sort_by_key(|&(pos, _)| pos);
        let mut deduped: Vec<(Pos, Entry)> = Vec::with_capacity(entries.len());
        for (pos, entry) in entries {
            match deduped.last_mut() {
                Some(last) if last.0 == pos => last.1 = entry,
                _ => deduped.push((pos, entry)),
            }
        }
        Self {
            entries: deduped,
            generation: NEXT_GENERATION.fetch_add(1, Ordering::Relaxed),
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn iter(&self) -> impl Iterator<Item = (Pos, Entry)> + '_ {
        self.entries.iter().copied()
    }

    pub fn get(&self, pos: Pos) -> Option<Entry> {
        let i = self.entries.partition_point(|&(p, _)| p < pos);
        self.entries.get(i).filter(|&&(p, _)| p == pos).map(|&(_, e)| e)
    }

    /// Reuse the last index for constant-time lookups during sequential scans.
    #[inline]
    pub(super) fn get_near(&self, pos: Pos, finger: &Cell<usize>) -> Option<Entry> {
        let entries = &self.entries;
        let is_lower_bound =
            |i: usize| (i == 0 || entries[i - 1].0 < pos) && entries.get(i).is_none_or(|&(p, _)| p >= pos);
        let guess = finger.get().min(entries.len());
        let i = [guess, guess + 1, guess.wrapping_sub(1)]
            .into_iter()
            .find(|&i| i <= entries.len() && is_lower_bound(i))
            .unwrap_or_else(|| entries.partition_point(|&(p, _)| p < pos));
        finger.set(i);
        entries.get(i).filter(|&&(p, _)| p == pos).map(|&(_, e)| e)
    }

    pub fn first_at_or_after(&self, pos: Pos) -> Option<Pos> {
        let i = self.entries.partition_point(|&(p, _)| p < pos);
        self.entries.get(i).map(|&(p, _)| p)
    }

    /// Overrides move after text inserted at their position. Replaced characters lose theirs.
    pub fn apply(&mut self, changes: &ChangeSet) {
        let edits = changes.edits();
        if edits.is_empty() {
            return;
        }
        let (mut next, mut delta) = (0, 0isize);
        self.entries.retain_mut(|(pos, _)| {
            while let Some(edit) = edits.get(next).filter(|e| e.at.end <= *pos) {
                delta = delta
                    .saturating_add_unsigned(edit.text.len())
                    .saturating_sub_unsigned(edit.at.len());
                next += 1;
            }
            if edits.get(next).is_some_and(|e| e.at.start <= *pos) {
                return false;
            }
            *pos = pos.saturating_add_signed(delta);
            true
        });
    }

    pub fn moved(&self, change: &TxMap) -> Self {
        // Each edit's replaced range in the overrides' text and what it adds to the length, in order.
        let old: Vec<(Range<Pos>, isize)> = change
            .edits()
            .iter()
            .map(|e| {
                let start = change.backward(e.start);
                let growth = e.new_end as isize - e.old_end as isize;
                (start..start + (e.old_end - e.start), growth)
            })
            .collect();
        let (mut next, mut delta) = (0, 0isize);
        let mut entries = Vec::with_capacity(self.entries.len());
        for &(pos, entry) in &self.entries {
            while let Some((_, growth)) = old.get(next).filter(|(r, _)| r.end <= pos) {
                delta += growth;
                next += 1;
            }
            if old.get(next).is_some_and(|(r, _)| r.start <= pos) {
                continue;
            }
            entries.push((pos.saturating_add_signed(delta), entry));
        }
        Self {
            entries,
            generation: self.generation,
        }
    }

    pub fn moved_through(&self, maps: &[Arc<TxMap>]) -> Self {
        match maps.split_first() {
            None => self.clone(),
            Some((first, rest)) => rest.iter().fold(self.moved(first), |moved, map| moved.moved(map)),
        }
    }

    /// The first position where `self` and `other` differ, from which cached parse states must go.
    pub fn first_difference(&self, other: &Self) -> Option<Pos> {
        let common = self.entries.iter().zip(&other.entries).position(|(a, b)| a != b);
        match common {
            Some(i) => Some(self.entries[i].0.min(other.entries[i].0)),
            None if self.entries.len() == other.entries.len() => None,
            None => {
                let shorter = self.entries.len().min(other.entries.len());
                let longer = if self.entries.len() > shorter {
                    &self.entries
                } else {
                    &other.entries
                };
                Some(longer[shorter].0)
            }
        }
    }
}

/// At a deletion boundary the surviving character came from the end of the deleted range.
pub fn old_position(change: &TxMap, pos: Pos) -> Option<Pos> {
    let edits = change.edits();
    let i = edits.partition_point(|e| e.start <= pos);
    match i.checked_sub(1).map(|i| &edits[i]) {
        Some(edit) if pos < edit.new_end => None,
        Some(edit) if pos == edit.start => Some(change.backward(pos) + (edit.old_end - edit.start)),
        _ => Some(change.backward(pos)),
    }
}

/// Supply maps oldest first. Newly written characters have no old position.
pub fn old_position_through(maps: &[Arc<TxMap>], pos: Pos) -> Option<Pos> {
    maps.iter().rev().try_fold(pos, |p, map| old_position(map, p))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum OverrideKind {
    Rust,
    TemplateArguments,
    Python,
    Zig,
    /// Backslashes in single quotes are literal. Quotes inside `$(…)` cannot close an outer string.
    Sh,
    Jai,
    /// Treat `rem` and `::` lines as comments so sexp motion skips quotes in them.
    Batch,
}

impl OverrideKind {
    pub fn compute(self, root: Node<'_>, text: &Text) -> Overrides {
        let mut entries = Vec::new();
        self.compute_in(root, text, 0..text.len(), &mut entries);
        Overrides::from_entries(entries)
    }

    /// Map `previous` through the edits first. Include both tree changes and edited
    /// ranges in `changed`, all in new text coordinates. Shell `#` rules reach
    /// across nodes and require a full scan.
    pub fn recompute(
        self,
        root: Node<'_>,
        text: &Text,
        previous: &Overrides,
        changed: &[Range<Pos>],
    ) -> Overrides {
        if self == Self::Sh {
            return self.compute(root, text);
        }
        let windows = windows(root, text, changed);
        let outside = |pos: Pos| {
            let i = windows.partition_point(|w| w.end <= pos);
            windows.get(i).is_none_or(|w| w.start > pos)
        };
        let mut entries: Vec<(Pos, Entry)> = previous.iter().filter(|&(pos, _)| outside(pos)).collect();
        for window in &windows {
            let from = entries.len();
            self.compute_in(root, text, window.clone(), &mut entries);
            // A rule may place an entry past what it reads (a line break): outside the window, the
            // previous entry stands.
            let mut i = from;
            while i < entries.len() {
                if window.contains(&entries[i].0) {
                    i += 1;
                } else {
                    entries.swap_remove(i);
                }
            }
        }
        Overrides::from_entries(entries)
    }

    /// `range` must span whole lines. Shell rules still read the whole text.
    pub fn compute_range(self, root: Node<'_>, text: &Text, range: Range<Pos>) -> Overrides {
        let mut entries = Vec::new();
        self.compute_in(root, text, range.clone(), &mut entries);
        entries.retain(|(pos, _)| range.contains(pos));
        Overrides::from_entries(entries)
    }

    fn compute_in(self, root: Node<'_>, text: &Text, range: Range<Pos>, out: &mut Vec<(Pos, Entry)>) {
        match self {
            Self::Rust => {
                char_literal_quotes(root, text, range.clone(), out);
                angle_brackets(root, text, range, &["type_arguments", "type_parameters"], out);
            }
            Self::TemplateArguments => angle_brackets(root, text, range, &["template_argument_list"], out),
            Self::Python => triple_quote_fences(root, text, range, out),
            Self::Zig => zig_multiline_strings(root, text, range, out),
            Self::Sh => sh(root, text, out),
            Self::Jai => jai_strings(root, text, range, out),
            Self::Batch => comment_lines(root, text, range, out),
        }
    }
}

/// Expand to top-level nodes and whole lines. Starting mid-line could change
/// how a run of Python quotes groups into triples.
fn windows(root: Node<'_>, text: &Text, changed: &[Range<Pos>]) -> Vec<Range<Pos>> {
    let mut spans: Vec<Range<Pos>> = changed
        .iter()
        .map(|r| {
            let (mut start, mut end) = (r.start.min(text.len()), r.end.min(text.len()));
            let mut cursor = root.walk();
            // Seek through the balanced repetition nodes to avoid walking every preceding
            // top-level node for each changed range.
            if cursor
                .goto_first_child_for_byte(r.start.saturating_sub(1))
                .is_some()
            {
                loop {
                    let node = cursor.node();
                    if node.start_byte() > r.end {
                        break;
                    }
                    if node.end_byte() >= r.start {
                        start = start.min(node.start_byte());
                        end = end.max(node.end_byte());
                    }
                    if !cursor.goto_next_sibling() {
                        break;
                    }
                }
            }
            let first = text.line_range(text.line_of(start)).start;
            let last = text.line_of(end.saturating_sub(1).max(start));
            let after = if last + 1 < text.line_count() {
                text.line_range(last + 1).start
            } else {
                text.len()
            };
            first..after.max(end)
        })
        .collect();
    spans.sort_by_key(|r| r.start);
    let mut merged: Vec<Range<Pos>> = Vec::with_capacity(spans.len());
    for span in spans {
        match merged.last_mut() {
            Some(last) if span.start <= last.end => last.end = last.end.max(span.end),
            _ => merged.push(span),
        }
    }
    merged
}

fn positions_in(text: &Text, range: Range<Pos>, needle: u8) -> impl Iterator<Item = Pos> + '_ {
    let mut start = range.start;
    text.chunks(range).flat_map(move |chunk| {
        let base = start;
        start += chunk.len();
        chunk
            .bytes()
            .enumerate()
            .filter(move |&(_, b)| b == needle)
            .map(move |(i, _)| base + i)
    })
}

/// Rust: a `'` whose leaf is a `char_literal` is a string quote; lifetimes stay punctuation.
fn char_literal_quotes(root: Node<'_>, text: &Text, range: Range<Pos>, out: &mut Vec<(Pos, Entry)>) {
    for pos in positions_in(text, range, b'\'') {
        if node_at(root, pos, false).kind() == "char_literal" {
            out.push((pos, Entry::new(Class::String)));
        }
    }
}

fn angle_brackets(
    root: Node<'_>,
    text: &Text,
    range: Range<Pos>,
    parents: &[&str],
    out: &mut Vec<(Pos, Entry)>,
) {
    for (needle, entry) in [(b'<', Entry::open('>')), (b'>', Entry::close('<'))] {
        for pos in positions_in(text, range.clone(), needle) {
            let parent = node_at(root, pos, false).parent();
            if parent.is_some_and(|p| parents.contains(&p.kind())) {
                out.push((pos, entry));
            }
        }
    }
}

/// Fence the third opening quote and the first closing quote.
fn triple_quote_fences(root: Node<'_>, text: &Text, range: Range<Pos>, out: &mut Vec<(Pos, Entry)>) {
    let base = range.start;
    let source = text.slice(range).to_cow();
    let bytes = source.as_bytes();
    let mut i = 0;
    while i + 3 <= bytes.len() {
        let triple = &bytes[i..i + 3];
        if triple != b"\"\"\"" && triple != b"'''" {
            i += 1;
            continue;
        }
        match node_at(root, base + i, false).kind() {
            "string_start" => out.push((base + i + 2, Entry::new(Class::StringFence))),
            "string_end" => out.push((base + i, Entry::new(Class::StringFence))),
            _ => {}
        }
        i += 3;
    }
}

/// Fence each Zig multiline string line separately so quotes within it stay literal.
fn zig_multiline_strings(root: Node<'_>, text: &Text, range: Range<Pos>, out: &mut Vec<(Pos, Entry)>) {
    let base = range.start;
    let source = text.slice(range).to_cow();
    let bytes = source.as_bytes();
    let mut pos = 0;
    while pos + 1 < bytes.len() {
        if bytes[pos] != b'\\'
            || bytes[pos + 1] != b'\\'
            || node_at(root, base + pos, false).kind() != "multiline_string"
        {
            pos += 1;
            continue;
        }
        // The line break: its LF, or the CR of a CRLF pair, which scans read as the line break.
        let line_end = bytes[pos..]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(bytes.len(), |n| {
                let lf = pos + n;
                if bytes[lf - 1] == b'\r' { lf - 1 } else { lf }
            });
        out.push((base + pos, Entry::new(Class::StringFence)));
        let punct = Entry::new(Class::Punct);
        out.extend(
            source[pos..line_end]
                .char_indices()
                .skip(1)
                .map(|(i, _)| (base + pos + i, punct)),
        );
        // Whole-line ranges include the break, so only an unterminated final line lacks one.
        if line_end < bytes.len() {
            out.push((base + line_end, Entry::new(Class::StringFence)));
        }
        pos = line_end;
    }
}

fn sh(root: Node<'_>, text: &Text, out: &mut Vec<(Pos, Entry)>) {
    let punct = Entry::new(Class::Punct);
    let symbol = Entry::new(Class::Symbol);
    let fence = Entry::new(Class::StringFence);
    visit_all(root, |node| match node.kind() {
        "heredoc_redirect" => {
            let mut cursor = node.walk();
            out.extend(
                node.children(&mut cursor)
                    .filter(|child| matches!(child.kind(), "heredoc_start" | "heredoc_end"))
                    .filter_map(|child| line_break_from(text, child.start_byte()))
                    .map(|at| (at, fence)),
            );
        }
        "case_item" => {
            let mut cursor = node.walk();
            out.extend(
                node.children(&mut cursor)
                    .filter(|child| matches!(child.kind(), "(" | ")"))
                    .map(|child| (child.start_byte(), punct)),
            );
        }
        "special_variable_name" if matches!(byte_at(text, node.start_byte()), Some(b'?' | b'@')) => {
            out.push((node.start_byte(), symbol));
        }
        "raw_string" => out.extend(positions_in(text, node.byte_range(), b'\\').map(|at| (at, punct))),
        "command_substitution" if has_ancestor(node, "string") => {
            out.extend(positions_in(text, node.byte_range(), b'"').map(|at| (at, punct)));
        }
        _ => {}
    });
    let source = text.slice(0..text.len()).to_cow();
    for found in SH_WORD_HASHES.captures_iter(&source) {
        if let Some(hashes) = (1..=3).find_map(|group| found.get(group)) {
            out.extend(hashes.range().map(|at| (at, symbol)));
        }
    }
}

/// Group 1 matches hashes inside words, after `${` or after an escape.
/// Groups 2 and 3 cover zsh patterns like `foo(#q)` and `(#b)foo`.
static SH_WORD_HASHES: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(clippy::expect_used, reason = "the pattern is a constant")]
    Regex::new(concat!(
        r#"(?m)(?:[^|&;<>(`\\"' \t\n]|\$\{|(?:[^\\]|^)\\(?:\\\\)*.)(#+)"#,
        r#"|[^|&;<>(`\\"' \t\n]\((#+)"#,
        r#"|\((#)[^)]+?\)[^|&;<>)`\\"' \t\n]"#,
    ))
    .expect("a valid pattern")
});

fn comment_lines(root: Node<'_>, text: &Text, range: Range<Pos>, out: &mut Vec<(Pos, Entry)>) {
    visit_kind_in(root, &range, "comment", |node| {
        if range.contains(&node.start_byte()) {
            out.push((node.start_byte(), Entry::new(Class::CommentStart)));
            if let Some(at) = line_break_from(text, node.end_byte()) {
                out.push((at, Entry::new(Class::CommentEnd)));
            }
        }
    });
}

/// The scanner's closing word ends a Jai `#string`. Quotes and backslashes in the body are literal.
fn jai_strings(root: Node<'_>, text: &Text, range: Range<Pos>, out: &mut Vec<(Pos, Entry)>) {
    let fence = Entry::new(Class::StringFence);
    visit_kind_in(root, &range, "string_directive", |node| {
        out.push((node.start_byte(), fence));
        if let Some(end) = last_child(node, true)
            && end.kind() == "heredoc_end"
            && !end.is_missing()
        {
            out.push((text.floor_char_boundary(end.end_byte() - 1), fence));
        }
        let within = node.start_byte().max(range.start)..node.end_byte().min(range.end);
        out.extend(positions_in(text, within, b'\\').map(|at| (at, Entry::new(Class::Punct))));
    });
}

/// Visits outermost nodes of `kind` intersecting `range`.
fn visit_kind_in<'t>(root: Node<'t>, range: &Range<Pos>, kind: &str, mut visit: impl FnMut(Node<'t>)) {
    let mut cursor = root.walk();
    loop {
        let node = cursor.node();
        let inside = node.start_byte() < range.end && node.end_byte() > range.start;
        if inside && node.kind() == kind {
            visit(node);
        } else if inside && cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return;
            }
        }
    }
}

fn line_break_from(text: &Text, pos: Pos) -> Option<Pos> {
    let end = text.line_range(text.line_of(pos)).end;
    (end < text.len()).then_some(end)
}

fn visit_all<'t>(root: Node<'t>, mut f: impl FnMut(Node<'t>)) {
    let mut cursor = root.walk();
    loop {
        f(cursor.node());
        if cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return;
            }
        }
    }
}

fn has_ancestor(node: Node<'_>, kind: &str) -> bool {
    std::iter::successors(node.parent(), Node::parent).any(|n| n.kind() == kind)
}

fn byte_at(text: &Text, pos: Pos) -> Option<u8> {
    (pos < text.len()).then(|| text.rope().byte(pos))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn punct() -> Entry {
        Entry::new(Class::Punct)
    }

    const RECOMPUTE_CASES: [(OverrideKind, &str, &str, &[&str]); 4] = [
        (
            OverrideKind::Rust,
            "rust",
            "use std::fmt;\n\nfn first<T: Clone>(v: Vec<T>) -> Option<T> {\n    let c = 'x';\n    v.first().cloned()\n}\n\nstruct S<'a> {\n    name: &'a str,\n}\n\nimpl<'a> S<'a> {\n    fn quote(&self) -> char {\n        if 1 < 2 && 3 > 2 { '\\'' } else { '\"' }\n    }\n}\n",
            &[
                "'a'",
                "<T>",
                "'",
                "<",
                ">",
                "\n",
                "fn g<U>(x: Vec<u8>) -> char { 'y' }\n",
                "/*",
                "*/",
                "\"",
                "{",
                "}",
                "Vec<Vec<u8>>",
            ],
        ),
        (
            OverrideKind::TemplateArguments,
            "cpp",
            "#include <vector>\n\ntemplate <class T> struct Box {\n  std::vector<T> items;\n};\n\nint main() {\n  Box<int> b;\n  return 1 < 2 ? 0 : 1 > 0;\n}\n",
            &[
                "<int>",
                "<",
                ">",
                "template <class U> struct S {};\n",
                "}",
                "\n",
                "std::vector<std::vector<int>> v;\n",
            ],
        ),
        (
            OverrideKind::Python,
            "python",
            "\"\"\"Module docs.\"\"\"\n\ndef f():\n    '''A docstring\n    on two lines.'''\n    return \"x\"\n\nclass C:\n    s = \"\"\"a\nb\"\"\"\n",
            &[
                "\"\"\"",
                "'''",
                "\"",
                "'",
                "\n",
                "def g():\n    return 1\n",
                "x = '''a\nb'''\n",
                "    ",
            ],
        ),
        (
            OverrideKind::Zig,
            "zig",
            "const std = @import(\"std\");\n\nconst text =\n    \\\\first \"line\n    \\\\second\n;\n\npub fn main() void {\n    const s = \"x\";\n    _ = s;\n}\n",
            &[
                "\\\\",
                "\\\\ line \"q\"\n",
                "\n",
                "\"",
                "const t =\n    \\\\a\n;\n",
                ";",
            ],
        ),
    ];

    fn point(text: &Text, pos: Pos) -> tree_sitter::Point {
        let (row, column) = text.to_line_col(pos, ned_base::ColumnUnit::Byte);
        tree_sitter::Point::new(row as usize, column as usize)
    }

    #[test]
    fn recomputing_after_an_edit_equals_computing() {
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = move |bound: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            usize::try_from(state % bound.max(1) as u64).unwrap()
        };
        for (kind, grammar, source, snippets) in RECOMPUTE_CASES {
            let mut parser = tree_sitter::Parser::new();
            parser
                .set_language(&crate::grammar::builtin::language(grammar).unwrap())
                .unwrap();
            let mut source = source.to_owned();
            let mut text = Text::from(source.as_str());
            let mut tree = parser.parse(&source, None).unwrap();
            let mut overrides = kind.compute(tree.root_node(), &text);
            for step in 0..300 {
                let at = text.floor_char_boundary(next(text.len() + 1));
                let end = text.floor_char_boundary((at + next(9)).min(text.len()));
                let insert = if next(3) == 0 {
                    ""
                } else {
                    snippets[next(snippets.len())]
                };
                let mut builder = ChangeSet::builder(text.len());
                builder.replace(at..end, insert);
                let changes = builder.build();
                let (start_position, old_end_position) = (point(&text, at), point(&text, end));
                changes.apply(&mut text);
                source.replace_range(at..end, insert);
                let new_end = at + insert.len();
                tree.edit(&tree_sitter::InputEdit {
                    start_byte: at,
                    old_end_byte: end,
                    new_end_byte: new_end,
                    start_position,
                    old_end_position,
                    new_end_position: point(&text, new_end),
                });
                let new_tree = parser.parse(&source, Some(&tree)).unwrap();
                let mut changed: Vec<Range<Pos>> = tree
                    .changed_ranges(&new_tree)
                    .map(|r| r.start_byte..r.end_byte)
                    .collect();
                changed.push(at..new_end);
                let mut previous = overrides.clone();
                previous.apply(&changes);
                let recomputed = kind.recompute(new_tree.root_node(), &text, &previous, &changed);
                let computed = kind.compute(new_tree.root_node(), &text);
                assert_eq!(
                    recomputed, computed,
                    "{grammar}, step {step}: {insert:?} over {at}..{end}"
                );
                overrides = recomputed;
                tree = new_tree;
            }
        }
    }

    #[test]
    fn lazy_lookup_follows_the_survivor_of_a_deletion() {
        use crate::syntax::{PpssCache, Syntax, SyntaxDef};
        let text = Text::from("axy");
        let overrides = Overrides::from_entries(vec![(2, punct())]);
        let (def, cache) = (SyntaxDef::plain(), PpssCache::new());
        let mut s = Syntax::new(&text, &def, &overrides, &cache);
        let maps = ["", "bb"].map(|prefix| {
            let mut changes = ChangeSet::builder(3);
            if !prefix.is_empty() {
                changes.insert(0, prefix);
            }
            changes.delete(1..2);
            [Arc::new(TxMap::new(&text, &changes.build()))]
        });
        for (map, p) in maps.iter().zip([1, 3]) {
            s = s.through(map);
            assert_eq!(s.overrides().iter().next().unwrap().0, p);
            assert_eq!(old_position_through(map, p), Some(2));
        }
    }
}
