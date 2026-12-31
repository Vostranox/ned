// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Line diffs help preserve anchors and selections across reloads. Histogram diff is quadratic
//! on repeated lines, so split large inputs at shared unique lines and replace any piece
//! still over the limit in one edit.

use std::borrow::Cow;
use std::convert::Infallible;
use std::ops::Range;

use imara_diff::{Algorithm, Diff, InternedInput, TokenSource};
use ned_base::{CancelToken, Cancelled};
use ropey::RopeSlice;
use rustc_hash::FxHashMap;

use crate::change::{Assoc, ChangeSet, ChangeSetBuilder};
use crate::text::{Text, note_read};

/// Count both sides together. Doubling this limit raises the worst case from about 2 ms to 20 ms.
pub const MAX_DIFF_LINES: usize = 4096;

const POLL_LINES: usize = 1 << 14;

/// The words of `text` as byte ranges: runs of word characters, runs of whitespace, and every other
/// character alone.
pub fn words_of(text: &str) -> Vec<Range<usize>> {
    words(text).collect()
}

fn words(text: &str) -> impl Iterator<Item = Range<usize>> {
    #[derive(PartialEq, Eq, Clone, Copy)]
    enum Class {
        Word,
        Space,
        Other,
    }
    let class = |c: char| {
        if c.is_alphanumeric() || c == '_' {
            Class::Word
        } else if c.is_whitespace() {
            Class::Space
        } else {
            Class::Other
        }
    };
    let mut chars = text.char_indices().peekable();
    std::iter::from_fn(move || {
        let (start, c) = chars.next()?;
        let kind = class(c);
        if kind != Class::Other {
            while chars.next_if(|&(_, c)| class(c) == kind).is_some() {}
        }
        Some(start..chars.peek().map_or(text.len(), |&(at, _)| at))
    })
}

/// The smallest replacement turning one string into the other, at character boundaries.
pub fn changed_text<'a>(before: &str, after: &'a str) -> (Range<usize>, &'a str) {
    let head = common_prefix(before, after);
    let tail = common_suffix(&before[head..], &after[head..]);
    (head..before.len() - tail, &after[head..after.len() - tail])
}

fn common_prefix(a: &str, b: &str) -> usize {
    a.char_indices()
        .zip(b.chars())
        .find(|((_, x), y)| x != y)
        .map_or_else(|| a.len().min(b.len()), |((at, _), _)| at)
}

fn common_suffix(a: &str, b: &str) -> usize {
    a.chars()
        .rev()
        .zip(b.chars().rev())
        .take_while(|(x, y)| x == y)
        .map(|(x, _)| x.len_utf8())
        .sum()
}

/// Align words across reflow and changes to table borders. Only the gaps between
/// matching words need editing. Appends and large replacements stay one edit.
pub fn word_changes(before: &str, after: &str) -> ChangeSet {
    let mut out = ChangeSet::builder(before.len());
    let (at, new) = changed_text(before, after);
    let old = &before[at.clone()];
    if !old.is_empty()
        && !new.is_empty()
        && let Some((a, left)) = word_lines(old, MAX_DIFF_LINES)
        && let Some((b, right)) = word_lines(new, MAX_DIFF_LINES - left.len())
    {
        let (mut x, mut y) = (0, 0);
        let mut gap = |x: Range<usize>, y: Range<usize>| {
            let (part, text) = changed_text(&old[x.clone()], &new[y]);
            let base = at.start + x.start;
            out.replace(base + part.start..base + part.end, text);
        };
        // Wrapping can split a single token many times. If only layout changed,
        // match the characters in order, even in a run of identical words.
        if content_chars(old)
            .map(|(_, c)| c)
            .eq(content_chars(new).map(|(_, c)| c))
        {
            for ((i, c), (j, _)) in content_chars(old).zip(content_chars(new)) {
                if x != i || y != j {
                    gap(x..i, y..j);
                }
                (x, y) = (i + c.len_utf8(), j + c.len_utf8());
            }
        } else {
            let changes = line_diff(&a, &b);
            for (i, word) in left.iter().enumerate() {
                let start = a.line_range(i as u32).start;
                if changes.replaces(start) {
                    continue;
                }
                let other = &right[b.line_of(changes.map(start, Assoc::After)) as usize];
                gap(x..word.start, y..other.start);
                (x, y) = (word.end, other.end);
            }
        }
        gap(x..old.len(), y..new.len());
    } else {
        out.replace(at, new);
    }
    out.build()
}

fn layout(c: char) -> bool {
    c.is_whitespace() || matches!(c, '\u{2500}'..='\u{257f}')
}

fn content_chars(text: &str) -> impl Iterator<Item = (usize, char)> {
    text.char_indices().filter(|&(_, c)| !layout(c))
}

fn word_lines(text: &str, limit: usize) -> Option<(Text, Vec<Range<usize>>)> {
    let mut lines = String::new();
    let mut ranges = Vec::new();
    for word in words(text) {
        let token = &text[word.clone()];
        if token.starts_with(layout) {
            continue;
        }
        if ranges.len() == limit {
            return None;
        }
        lines.push_str(token);
        lines.push('\n');
        ranges.push(word);
    }
    Some((Text::from(lines.as_str()), ranges))
}

/// Each edit replaces whole lines, including their line breaks.
pub fn line_diff(a: &Text, b: &Text) -> ChangeSet {
    match bounded::<Infallible>(a, b, &mut || Ok(())) {
        Ok(changes) => changes,
        Err(never) => match never {},
    }
}

pub fn line_diff_within(a: &Text, b: &Text, cancel: &CancelToken) -> Result<ChangeSet, Cancelled> {
    bounded(a, b, &mut || cancel.check())
}

fn bounded<E>(old: &Text, new: &Text, poll: &mut impl FnMut() -> Result<(), E>) -> Result<ChangeSet, E> {
    poll()?;
    let mut out = ChangeSet::builder(old.len());
    let shared = common_prefix_bytes(old, new, poll)?;
    if shared == old.len() && shared == new.len() {
        return Ok(out.build());
    }
    // A shared prefix can end mid-character. Keep only complete lines.
    let head = old.line_range(old.line_of(shared)).start;
    let tail = common_tail(old, new, head, poll)?;
    let (a_end, b_end) = (old.len() - tail, new.len() - tail);
    let middle = Middle {
        a: LineTable::of(old.rope().byte_slice(head..a_end), poll)?,
        b: LineTable::of(new.rope().byte_slice(head..b_end), poll)?,
        base: head,
    };
    let (a_lines, b_lines) = (middle.a.len(), middle.b.len());
    if a_lines + b_lines <= MAX_DIFF_LINES {
        poll()?;
        middle.diff(&mut out, 0..a_lines, 0..b_lines);
        poll()?;
        return Ok(out.build());
    }
    let mut from = (0, 0);
    for cut in middle.cuts(poll)? {
        poll()?;
        middle.piece(&mut out, from.0..cut.0, from.1..cut.1);
        from = cut;
    }
    poll()?;
    middle.piece(&mut out, from.0..a_lines, from.1..b_lines);
    poll()?;
    Ok(out.build())
}

fn histogram(a: &Text, b: &Text) -> ChangeSet {
    #[cfg(test)]
    tests::HISTOGRAMS.with(|n| n.set(n.get() + 1));
    let input = InternedInput::new(TextLines(a), TextLines(b));
    let mut diff = Diff::compute(Algorithm::Histogram, &input);
    diff.postprocess_no_heuristic(&input);
    let (from, to) = (a.rope(), b.rope());
    let mut changes = ChangeSet::builder(a.len());
    for hunk in diff.hunks() {
        let removed =
            from.line_to_byte(hunk.before.start as usize)..from.line_to_byte(hunk.before.end as usize);
        let added = to.line_to_byte(hunk.after.start as usize)..to.line_to_byte(hunk.after.end as usize);
        changes.replace(removed, &b.slice(added).to_cow());
    }
    changes.build()
}

/// Keep the possibly empty token after the last LF so a missing final newline counts as a change.
struct TextLines<'a>(&'a Text);

impl<'a> TokenSource for TextLines<'a> {
    type Token = RopeSlice<'a>;
    type Tokenizer = ropey::iter::Lines<'a>;

    fn tokenize(&self) -> Self::Tokenizer {
        self.0.rope().lines()
    }

    fn estimate_tokens(&self) -> u32 {
        crate::to_u32(self.0.rope().len_lines())
    }
}

fn common_prefix_bytes<E>(a: &Text, b: &Text, poll: &mut impl FnMut() -> Result<(), E>) -> Result<usize, E> {
    let (mut x, mut y) = (a.rope().chunks(), b.rope().chunks());
    let (mut ca, mut cb): (&[u8], &[u8]) = (&[], &[]);
    let mut same = 0;
    loop {
        if ca.is_empty() {
            match x.next() {
                Some(chunk) => ca = chunk.as_bytes(),
                None => return Ok(same),
            }
            continue;
        }
        if cb.is_empty() {
            match y.next() {
                Some(chunk) => cb = chunk.as_bytes(),
                None => return Ok(same),
            }
            continue;
        }
        poll()?;
        let k = ca.len().min(cb.len());
        note_read(k);
        let equal = if ca[..k] == cb[..k] {
            k
        } else {
            ca.iter().zip(cb).take_while(|(p, q)| p == q).count()
        };
        same += equal;
        if equal < k {
            return Ok(same);
        }
        (ca, cb) = (&ca[k..], &cb[k..]);
    }
}

fn common_suffix_bytes<E>(
    a: &Text,
    b: &Text,
    limit: usize,
    poll: &mut impl FnMut() -> Result<(), E>,
) -> Result<usize, E> {
    let (mut x, ..) = a.rope().chunks_at_byte(a.len());
    let (mut y, ..) = b.rope().chunks_at_byte(b.len());
    let (mut ca, mut cb): (&[u8], &[u8]) = (&[], &[]);
    let mut same = 0;
    while same < limit {
        if ca.is_empty() {
            match x.prev() {
                Some(chunk) => ca = chunk.as_bytes(),
                None => break,
            }
            continue;
        }
        if cb.is_empty() {
            match y.prev() {
                Some(chunk) => cb = chunk.as_bytes(),
                None => break,
            }
            continue;
        }
        poll()?;
        let k = ca.len().min(cb.len()).min(limit - same);
        note_read(k);
        let (ta, tb) = (&ca[ca.len() - k..], &cb[cb.len() - k..]);
        let equal = if ta == tb {
            k
        } else {
            ta.iter()
                .rev()
                .zip(tb.iter().rev())
                .take_while(|(p, q)| p == q)
                .count()
        };
        same += equal;
        if equal < k {
            break;
        }
        (ca, cb) = (&ca[..ca.len() - k], &cb[..cb.len() - k]);
    }
    Ok(same)
}

/// The suffix must start on a line boundary in both texts and leave `head` intact.
fn common_tail<E>(
    old: &Text,
    new: &Text,
    head: usize,
    poll: &mut impl FnMut() -> Result<(), E>,
) -> Result<usize, E> {
    let limit = old.len().min(new.len()) - head;
    let same = common_suffix_bytes(old, new, limit, poll)?;
    if same == 0 {
        return Ok(0);
    }
    let (a_start, b_start) = (old.len() - same, new.len() - same);
    // The shared bytes may start inside a character: only a byte before them is looked at.
    let line_start = |text: &Text, at: usize| at == head || text.rope().byte(at - 1) == b'\n';
    if line_start(old, a_start) && line_start(new, b_start) {
        return Ok(same);
    }
    let next = old.rope().byte_to_line(a_start) + 1;
    Ok(old.len() - old.rope().line_to_byte(next))
}

struct LineTable<'t> {
    text: Cow<'t, str>,
    starts: Vec<usize>,
}

impl<'t> LineTable<'t> {
    fn of<E>(slice: RopeSlice<'t>, poll: &mut impl FnMut() -> Result<(), E>) -> Result<Self, E> {
        let mut text = match slice.as_str() {
            Some(s) => Cow::Borrowed(s),
            None => Cow::Owned(String::with_capacity(slice.len_bytes())),
        };
        let mut starts = Vec::with_capacity(slice.len_lines() + 1);
        starts.push(0);
        let mut base = 0;
        for chunk in slice.chunks() {
            poll()?;
            note_read(chunk.len());
            if let Cow::Owned(copy) = &mut text {
                copy.push_str(chunk);
            }
            starts.extend(chunk.match_indices('\n').map(|(at, _)| base + at + 1));
            base += chunk.len();
        }
        if starts.last() != Some(&text.len()) {
            starts.push(text.len());
        }
        Ok(LineTable { text, starts })
    }

    fn len(&self) -> usize {
        self.starts.len() - 1
    }

    fn line(&self, i: usize) -> &str {
        &self.text[self.starts[i]..self.starts[i + 1]]
    }

    fn bytes(&self, lines: &Range<usize>) -> Range<usize> {
        self.starts[lines.start]..self.starts[lines.end]
    }
}

struct Middle<'t> {
    a: LineTable<'t>,
    b: LineTable<'t>,
    base: usize,
}

#[derive(Clone, Copy, Default)]
struct Occurrences {
    in_a: u32,
    in_b: u32,
    at_a: usize,
    at_b: usize,
}

impl Middle<'_> {
    fn piece(&self, out: &mut ChangeSetBuilder, mut ra: Range<usize>, mut rb: Range<usize>) {
        while !ra.is_empty() && !rb.is_empty() && self.a.line(ra.start) == self.b.line(rb.start) {
            ra.start += 1;
            rb.start += 1;
        }
        while !ra.is_empty() && !rb.is_empty() && self.a.line(ra.end - 1) == self.b.line(rb.end - 1) {
            ra.end -= 1;
            rb.end -= 1;
        }
        if ra.len() + rb.len() <= MAX_DIFF_LINES {
            self.diff(out, ra, rb);
        } else {
            self.replace(out, &ra, &rb);
        }
    }

    fn diff(&self, out: &mut ChangeSetBuilder, ra: Range<usize>, rb: Range<usize>) {
        if ra.is_empty() || rb.is_empty() {
            self.replace(out, &ra, &rb);
            return;
        }
        // If the only line has no match, skip interning what may be an entire file.
        let lacks = |table: &LineTable<'_>, lines: &Range<usize>, line: &str| {
            lines.clone().all(|i| table.line(i) != line)
        };
        if (ra.len() == 1 && lacks(&self.b, &rb, self.a.line(ra.start)))
            || (rb.len() == 1 && lacks(&self.a, &ra, self.b.line(rb.start)))
        {
            self.replace(out, &ra, &rb);
            return;
        }
        let (at, bt) = (self.a.bytes(&ra), self.b.bytes(&rb));
        let old = Text::from(&self.a.text[at.clone()]);
        let new = Text::from(&self.b.text[bt]);
        let start = self.base + at.start;
        for edit in histogram(&old, &new).edits() {
            out.replace(start + edit.at.start..start + edit.at.end, &edit.text);
        }
    }

    fn replace(&self, out: &mut ChangeSetBuilder, ra: &Range<usize>, rb: &Range<usize>) {
        let (at, bt) = (self.a.bytes(ra), self.b.bytes(rb));
        if !at.is_empty() || !bt.is_empty() {
            out.replace(self.base + at.start..self.base + at.end, &self.b.text[bt]);
        }
    }

    fn cuts<E>(&self, poll: &mut impl FnMut() -> Result<(), E>) -> Result<Vec<(usize, usize)>, E> {
        let anchors = self.anchors(poll)?;
        let size = |from: (usize, usize), to: (usize, usize)| (to.0 - from.0) + (to.1 - from.1);
        let mut cuts = Vec::new();
        let mut from = (0, 0);
        let mut fits = None;
        for &anchor in &anchors {
            if size(from, anchor) <= MAX_DIFF_LINES {
                fits = Some(anchor);
                continue;
            }
            if let Some(cut) = fits.take() {
                cuts.push(cut);
                from = cut;
            }
            if size(from, anchor) <= MAX_DIFF_LINES {
                fits = Some(anchor);
            } else {
                // No intervening anchor can bring this piece under the limit.
                cuts.push(anchor);
                from = anchor;
            }
        }
        if let Some(cut) = fits
            && size(from, (self.a.len(), self.b.len())) > MAX_DIFF_LINES
        {
            cuts.push(cut);
        }
        Ok(cuts)
    }

    /// The lines that occur exactly once on each side, as `(line in a, line in b)`, in the longest order
    /// both sides share (patience diff).
    fn anchors<E>(&self, poll: &mut impl FnMut() -> Result<(), E>) -> Result<Vec<(usize, usize)>, E> {
        let mut seen: FxHashMap<&str, Occurrences> = FxHashMap::default();
        seen.reserve(self.a.len());
        for i in 0..self.a.len() {
            if i % POLL_LINES == 0 {
                poll()?;
            }
            let entry = seen.entry(self.a.line(i)).or_default();
            entry.in_a = entry.in_a.saturating_add(1);
            entry.at_a = i;
        }
        for j in 0..self.b.len() {
            if j % POLL_LINES == 0 {
                poll()?;
            }
            if let Some(entry) = seen.get_mut(self.b.line(j)) {
                entry.in_b = entry.in_b.saturating_add(1);
                entry.at_b = j;
            }
        }
        let mut pairs: Vec<(usize, usize)> = seen
            .into_values()
            .filter(|o| o.in_a == 1 && o.in_b == 1)
            .map(|o| (o.at_a, o.at_b))
            .collect();
        pairs.sort_unstable();
        Ok(longest_increasing(&pairs))
    }
}

/// Pairs must be sorted by the first index and have distinct second indices.
fn longest_increasing(pairs: &[(usize, usize)]) -> Vec<(usize, usize)> {
    let mut tails: Vec<usize> = Vec::new();
    let mut previous: Vec<Option<usize>> = vec![None; pairs.len()];
    for (k, &(_, second)) in pairs.iter().enumerate() {
        let len = tails.partition_point(|&t| pairs[t].1 < second);
        previous[k] = len.checked_sub(1).map(|l| tails[l]);
        if len == tails.len() {
            tails.push(k);
        } else {
            tails[len] = k;
        }
    }
    let mut out = Vec::with_capacity(tails.len());
    let mut at = tails.last().copied();
    while let Some(k) = at {
        out.push(pairs[k]);
        at = previous[k];
    }
    out.reverse();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrapping_inside_a_token_preserves_each_character() {
        let wide = "0123456789abcdef".repeat(4);
        let narrow = format!(
            "{}\n    {}\n    {}\n    {}",
            &wide[..20],
            &wide[20..40],
            &wide[40..60],
            &wide[60..]
        );
        for (before, after, selected, expected) in
            [(&wide, &narrow, 32..40, 37..45), (&narrow, &wide, 37..45, 32..40)]
        {
            let changes = word_changes(before, after);
            let mut text = Text::from(before.as_str());
            changes.apply(&mut text);
            assert_eq!(text, Text::from(after.as_str()));
            let mapped = changes.map(selected.start, Assoc::After)..changes.map(selected.end, Assoc::Before);
            assert_eq!(mapped, expected);
            assert_eq!(before[selected], after[mapped]);
        }
    }

    #[test]
    fn reflow_keeps_positions_in_unchanged_words() {
        for (before, after) in [
            ("one two three\n  four five", "one\n  two three four\n  five"),
            ("┌──┐\n│ three │\n└──┘", "┌──────┐\n│    three     │\n└──────┘"),
            ("[λ three](dest) more", "λ three more!"),
        ] {
            let changes = word_changes(before, after);
            let mut text = Text::from(before);
            changes.apply(&mut text);
            assert_eq!(text, Text::from(after));
            let Some(start) = before.find("three") else {
                panic!("missing word in {before}");
            };
            assert_eq!(
                Some(changes.map(start + 2, Assoc::Before)),
                after.find("three").map(|p| p + 2)
            );
        }
        let after = "new ".repeat(MAX_DIFF_LINES + 1);
        let changes = word_changes("old", &after);
        assert_eq!(changes.edits().len(), 1);
        let mut text = Text::from("old");
        changes.apply(&mut text);
        assert_eq!(text, Text::from(after.as_str()));
    }

    fn diff(a: &str, b: &str) -> Vec<(Range<usize>, String)> {
        let cs = line_diff(&Text::from(a), &Text::from(b));
        let mut t = Text::from(a);
        cs.apply(&mut t);
        assert_eq!(t.rope().to_string(), b);
        cs.edits()
            .iter()
            .map(|e| (e.at.clone(), e.text.to_string()))
            .collect()
    }

    thread_local! {
        pub(super) static HISTOGRAMS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    #[test]
    fn a_changed_long_line_is_replaced_without_a_histogram_diff() {
        let line = "x".repeat(1 << 20);
        let (a, b) = (format!("{line}a\n"), format!("{line}b\n"));
        HISTOGRAMS.with(|n| n.set(0));
        assert_eq!(diff(&a, &b), [(0..a.len(), b.clone())]);
        let (a, b) = (format!("head\n{line}a"), format!("head\n{line}b"));
        assert_eq!(diff(&a, &b), [(5..a.len(), b[5..].to_owned())]);
        let (a, b) = (format!("{line}{line}"), format!("{line}\n{line}"));
        assert_eq!(
            diff(&a, &b),
            [(0..a.len(), b.clone())],
            "a long line split in two"
        );
        assert_eq!(diff(&b, &a), [(0..b.len(), a.clone())], "two long lines joined");
        assert_eq!(HISTOGRAMS.with(std::cell::Cell::get), 0);
        assert_eq!(diff("a\nb\n", "c\nd\ne\n").len(), 1, "more lines still diff");
        assert_eq!(HISTOGRAMS.with(std::cell::Cell::get), 1);
        let kept = [(0..0, "y\n".to_owned()), (2..2, "z\n".to_owned())];
        assert_eq!(diff("x\n", "y\nx\nz\n"), kept, "a line the other side has stays");
        assert_eq!(HISTOGRAMS.with(std::cell::Cell::get), 2);
    }

    #[test]
    fn hunks_replace_whole_lines() {
        for (old, new, range, insert) in [
            ("a\nb\nc\n", "a\nB\nc\n", 2..4, "B\n"),
            ("a\nc\n", "a\nb\nc\n", 2..2, "b\n"),
            ("a\nb\nc\n", "a\nc\n", 2..4, ""),
            ("a\nb", "a\nb\n", 2..3, "b\n"),
            ("ab\ncd\n", "ab\nxcd\n", 3..6, "xcd\n"),
            ("x\ny\n", "y\n", 0..2, ""),
            ("y\n", "x\ny\n", 0..0, "x\n"),
        ] {
            assert_eq!(diff(old, new), [(range, insert.to_owned())], "{old:?} to {new:?}");
        }
        assert!(diff("same\n", "same\n").is_empty());
        assert_eq!(diff("", "x\r\ny\n").len(), 1);
    }

    #[test]
    fn large_middles_are_cut_at_lines_both_sides_have_once() {
        let old: String = (0..40_000)
            .map(|i| {
                if i % 100 == 0 {
                    format!("unique {i}\n")
                } else {
                    String::from("same\n")
                }
            })
            .collect();
        let mut new = old.replace("unique 1200\n", "unique 1200\nadded\n");
        new = new.replace("unique 30000\n", "changed 30000\n");
        let edits = diff(&old, &new);
        assert_eq!(edits.len(), 2, "{edits:?}");
        assert_eq!(edits[0].1, "added\n");
    }

    #[test]
    fn long_lines_can_be_cancelled_during_each_chunk_scan() {
        let line = "x".repeat(1 << 20);
        let old = Text::from(line.as_str());
        for new in [
            old.clone(),
            Text::from(format!("!{line}").as_str()),
            Text::from("y".repeat(line.len()).as_str()),
        ] {
            let mut polls = 0;
            let result = bounded(&old, &new, &mut || {
                polls += 1;
                if polls == 20 { Err(()) } else { Ok(()) }
            });
            assert!(result.is_err());
        }
    }
}
