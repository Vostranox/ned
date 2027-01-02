// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2027 Vostranox

//! Plan against the original buffer. A popup may finish after its command
//! returned, so insertion cannot depend on a current command invocation.

use std::ops::Range;

use ned_base::Pos;
use ned_core::{CmdError, CmdResult, Cx, Editor};
use ned_text::{Assoc, ChangeSet, RegionState, Selection};

use super::{CompletionProvider, CompletionRequest, symbol_before};

/// Identical input can also have matched by case folding or fuzzy matching.
pub fn matches_prefix(typed: &str, primary: &str, value: &str) -> bool {
    typed == primary || (!typed.is_empty() && value.starts_with(typed))
}

/// Current, non-overlapping symbol prefixes in selection order. An explicit
/// range (e.g. extra filter words) always belongs to the primary cursor.
/// With `None`, only the primary prefix matches. With `Some(value)`, other
/// prefixes of the candidate can also claim a word.
pub fn matching_symbols(
    ed: &Editor,
    req: &CompletionRequest,
    value: Option<&str>,
) -> Vec<(usize, Range<Pos>)> {
    if ed
        .buffers
        .get(req.buffer)
        .is_none_or(|b| b.version() != req.version)
    {
        return Vec::new();
    }

    matching(
        ed,
        req,
        &req.prefix,
        value,
        |pos| symbol_before(ed, req.buffer, pos),
        |pos, _| Some(pos),
    )
}

fn matching(
    ed: &Editor,
    req: &CompletionRequest,
    primary: &Range<Pos>,
    value: Option<&str>,
    mut bounds: impl FnMut(Pos) -> Option<Range<Pos>>,
    end: impl Fn(Pos, &str) -> Option<Pos>,
) -> Vec<(usize, Range<Pos>)> {
    let mut ranges = Vec::new();
    let Some(view) = ed.views.get(req.view).filter(|v| v.buffer == req.buffer) else {
        return ranges;
    };
    let Some(b) = ed.buffers.get(req.buffer) else {
        return ranges;
    };

    let point = view.sels.primary().head;
    if !(primary.start..=primary.end).contains(&point) {
        return ranges;
    }
    let text = b.text();

    // A provider can replace the whole word, including a suffix after point.
    let Some(typed) = text.get_slice(primary.start..point.saturating_sub(req.filter_len)) else {
        return ranges;
    };
    let typed = typed.to_cow();

    // Reserve the whole primary edit first. A later cursor can sit inside
    // its suffix, and a preceding cursor can already own part of its prefix.
    let Some(last) = end(primary.end, &typed) else {
        return ranges;
    };
    let primary = primary.start..last;

    // After a delayed acceptance the primary can still be at its mapped
    // destination, but a new secondary cursor never selected this completion.
    if b.version() != req.version || (view.sels.generation(), view.sels.writes()) != req.cursors {
        return vec![(view.sels.primary_index(), primary)];
    }

    let mut next = 0;
    let mut shorter = None;
    for (i, cursor) in view.sels.as_slice().iter().enumerate() {
        let range = if i == view.sels.primary_index() {
            shorter = None;
            primary.clone()
        } else {
            let Some(at) = req.filter_start(cursor.head) else {
                continue;
            };
            let Some(range) = bounds(at) else {
                continue;
            };

            // In c|o|Other, prefer co| when it matches the primary input.
            // Only a shorter match in this very field can be displaced.
            let overlap = range.start < next;
            if overlap && shorter != Some(range.start) {
                continue;
            }

            let Some(other) = text.get_slice(range.clone()) else {
                continue;
            };
            let other = other.to_cow();
            let matches = match value {
                Some(value) if !overlap => matches_prefix(&other, &typed, value),
                _ => other == typed,
            };
            if !matches {
                continue;
            }

            let Some(last) = end(cursor.head, &other) else {
                continue;
            };
            let range = range.start..last;
            if conflicts(&range, &primary) {
                continue;
            }

            if overlap {
                ranges.pop();
            }
            shorter = (other.len() < typed.len()).then_some(range.start);
            range
        };

        next = next_field(&range);
        ranges.push((i, range));
    }

    ranges
}

/// Even an empty prefix owns the start of its field. Two cursors in
/// `src/|mo|` must never insert the same filename twice.
pub(super) fn next_field(range: &Range<Pos>) -> Pos {
    range.end.max(range.start + 1)
}

pub(super) fn conflicts(a: &Range<Pos>, b: &Range<Pos>) -> bool {
    a.start < next_field(b) && b.start < next_field(a)
}

/// A full choice can fill a gap before an existing ending. A shared prefix
/// can only advance over the characters that are already there in order.
pub(super) fn reuse(typed: &str, tail: &str, value: &str, partial: bool) -> Option<usize> {
    if tail.is_empty() {
        return Some(0);
    }

    // A folded prefix need not occupy the same number of bytes in the candidate.
    let mut rest = value.chars();
    for c in typed.chars() {
        let next = rest.next()?;
        if c != next && !c.to_lowercase().eq(next.to_lowercase()) {
            return None;
        }
    }

    let extension = rest.as_str();
    if partial {
        tail.starts_with(extension).then_some(extension.len())
    } else {
        gap(extension, tail).map(|_| tail.len())
    }
}

/// The missing piece can start at another cursor in the same word, as in
/// `c|o|ter`. Preview only that piece, in the same place acceptance puts it.
pub(super) fn gap(extension: &str, tail: &str) -> Option<Range<usize>> {
    let shared: usize = extension
        .chars()
        .zip(tail.chars())
        .take_while(|(a, b)| a == b)
        .map(|(c, _)| c.len_utf8())
        .sum();
    let missing = extension[shared..].strip_suffix(&tail[shared..])?;
    Some(shared..shared + missing.len())
}

/// A candidate plus enough bytes to recognize a following character.
pub(super) fn following(text: &ned_text::Text, pos: Pos, bytes: usize) -> Option<std::borrow::Cow<'_, str>> {
    let limit = text.floor_char_boundary(pos + bytes + 4);
    Some(text.get_slice(pos..limit)?.to_cow())
}

/// Reuse the rest of a word when it completes the selected name, including
/// names followed by argument lists. Preserve unrelated compound endings.
pub fn word_suffix(typed: &str, after: &str, value: &str, partial: bool) -> Option<usize> {
    if !after.starts_with(super::is_symbol_char) {
        return Some(0);
    }

    let symbol = |s: &str| s.find(|c| !super::is_symbol_char(c)).unwrap_or(s.len());
    let tail = &after[..symbol(after)];
    let name = &value[..symbol(value)];
    reuse(typed, tail, name, partial).or((!partial).then_some(0))
}

impl CompletionRequest {
    /// End of a prefix replacement after expanding the candidate for this cursor.
    pub fn word_end(&self, text: &ned_text::Text, range: &Range<Pos>, value: &str) -> Pos {
        let Some(after) = following(text, range.end, value.len()) else {
            return range.end;
        };
        let Some(typed) = text.get_slice(range.start..range.end.saturating_sub(self.filter_len)) else {
            return range.end;
        };

        range.end + word_suffix(&typed.to_cow(), &after, value, false).unwrap_or(0)
    }
}

pub(super) fn plain(
    cx: &mut Cx<'_>,
    req: &CompletionRequest,
    value: &str,
    provider: &(impl CompletionProvider + ?Sized),
    partial: bool,
) -> CmdResult {
    let ed = cx.editor();
    let range = req.current_prefix(ed)?;
    let text = ed.buffers.get(req.buffer).ok_or(CmdError::Cancelled)?.text();

    let ranges = matching(
        ed,
        req,
        &range,
        Some(value),
        |pos| provider.secondary_bounds(ed, req, pos),
        |pos, typed| {
            let after = following(text, pos, value.len())?;
            let reused = provider.suffix(typed, &after, value, partial && !req.whole_path)?;
            after.get(..reused).map(|_| pos + reused)
        },
    );
    if ranges.is_empty() {
        return if partial {
            Ok(())
        } else {
            Err(CmdError::user("The rest of the name does not match"))
        };
    }

    apply(cx, req, ranges.into_iter().map(|(i, range)| (i, range, value, 0))).map(drop)
}

/// Apply one edit and place each cursor just before any trailing delimiter.
/// Touching edits may merge, so remember their individual ends as we go.
pub(crate) fn apply<'a>(
    cx: &mut Cx<'_>,
    req: &CompletionRequest,
    replacements: impl Iterator<Item = (usize, Range<Pos>, &'a str, usize)>,
) -> Result<Vec<usize>, CmdError> {
    let ed = cx.editor();
    let view = ed
        .views
        .get(req.view)
        .filter(|v| v.buffer == req.buffer)
        .ok_or(CmdError::Cancelled)?;
    let index = view.sels.primary_index();
    let mut cursors = view.sels.as_slice().to_vec();

    let mut edits = ChangeSet::builder(
        ed.buffers
            .get(req.buffer)
            .ok_or(CmdError::Cancelled)?
            .text()
            .len(),
    );
    let mut targets = Vec::new();
    let (mut removed, mut added) = (0, 0);

    let mut replacements: Vec<_> = replacements
        .map(|(i, range, text, back)| (Some(i), range, text, back))
        .collect();
    if replacements.is_empty() {
        return Err(CmdError::Cancelled);
    }

    if !req.filters.is_empty() {
        let unused = req.unused_filters(replacements.iter().map(|(_, range, _, _)| range));

        // A delayed reply can still clean up the verified filter after the
        // cursor moved or disappeared. Never move a new cursor to its old slot.
        replacements.extend(unused.into_iter().map(|range| {
            let index = cursors.binary_search_by_key(&range.end, |s| s.head).ok();
            (index, range, "", 0)
        }));
        replacements.sort_by_key(|(_, range, _, _)| range.start);
    }

    for (i, range, replacement, back) in replacements {
        added += replacement.len();
        if added > ned_core::edit::MAX_REPEATED {
            return Err(CmdError::user("The completion would be too large"));
        }
        if let Some(i) = i {
            targets.push((i, range.start - removed + added - back));
        }
        removed += range.len();
        edits.replace(range, replacement);
    }

    let edits = edits.build();
    for cursor in &mut cursors {
        cursor.head = edits.map(cursor.head, Assoc::After);
        cursor.mark = cursor.mark.map(|mark| edits.map(mark, Assoc::Before));
    }
    for (i, head) in targets {
        cursors[i] = Selection::at(head);
    }

    cx.edit(req.buffer)
        .and_then(|mut tx| tx.apply_user_changes(&edits))
        .map_err(|err| CmdError::user(err.to_string()))?;

    let ed = cx.editor();
    ed.flush(req.buffer);
    Ok(ed.views[req.view]
        .sels
        .assign(&cursors, index, RegionState::Inactive, false))
}
