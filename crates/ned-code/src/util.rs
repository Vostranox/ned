// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::ffi::{OsStr, OsString};
use std::ops::Range;
use std::rc::Rc;

use ned_base::{BufferId, Pos, UnitId};
use ned_core::edit::{Caps, Origin};
use ned_core::event::{EventKind, Scope, Subscription};
use ned_core::files::encoding::{convert_line_breaks, has_cr, has_lone_lf};
use ned_core::{Callback, CmdError, CmdResult, Cx, Editor, Value};
use ned_lsp::PositionEncoding;
use ned_lsp::lsp_types::{OneOf, TextEdit};
use ned_text::{ChangeSet, Eol, Text};

/// Limit the search to this many bytes on either side of point.
const SYMBOL_REACH: usize = 256;

/// Distinguish entries selected by a prompt that returns only the label.
pub(crate) fn unique_labels(rows: &mut [(u64, String)]) {
    let mut used = std::collections::HashSet::new();
    let mut duplicates = std::collections::HashSet::new();
    for (_, label) in rows.iter() {
        if !used.insert(label.clone()) {
            duplicates.insert(label.clone());
        }
    }
    for (id, label) in rows {
        if duplicates.contains(label) {
            while !used.insert(label.clone()) {
                label.push_str(&format!(" [{id}]"));
            }
        }
    }
}

pub(crate) type Hook = fn(&mut Cx<'_>, &[Value]) -> Result<Value, CmdError>;

pub(crate) fn subscription(
    owner: UnitId,
    scope: Scope,
    kind: EventKind,
    callback: impl Fn(&mut Cx<'_>, &[Value]) -> Result<Value, CmdError> + 'static,
) -> Subscription {
    Subscription {
        id: Default::default(),
        kind,
        priority: 0,
        scope,
        once: false,
        is_async: false,
        callback: Callback::Rust(Rc::new(callback)),
        owner,
    }
}

pub(crate) fn event_buffer(args: &[Value]) -> Option<BufferId> {
    args.first().and_then(Value::as_buffer)
}

/// In LSP, an options object enables a provider just as `true` does.
pub(crate) fn provider_enabled<T>(provider: Option<&OneOf<bool, T>>) -> bool {
    provider.is_some_and(|p| !matches!(p, OneOf::Left(false)))
}

pub(crate) fn trust_command(program: &OsStr, args: &[OsString]) -> String {
    std::iter::once(program)
        .chain(args.iter().map(OsString::as_os_str))
        .map(OsStr::to_string_lossy)
        .collect::<Vec<_>>()
        .join(" ")
}

pub(crate) fn check_exit(finished: &ned_proc::Finished, shown: &str) -> CmdResult {
    if !finished.exit.success() {
        let stderr = String::from_utf8_lossy(&finished.stderr);
        let first = stderr
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("it failed");
        return Err(CmdError::user(format!("{shown}: {first}")));
    }
    Ok(())
}

/// Replaces a provider buffer's text without an undo step and flushes the change.
pub(crate) fn replace_provider_text(cx: &mut Cx<'_>, buf: BufferId, text: &str) -> CmdResult {
    let ed = cx.editor();
    ed.flush(buf);
    let len = ed.buffers.get(buf).map_or(0, |b| b.text().len());
    cx.edit_with(buf, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
        .and_then(|mut tx| tx.replace(0..len, text))
        .map_err(|e| CmdError::user(e.to_string()))?;
    cx.editor().flush(buf);
    Ok(())
}

/// Merged zero-based ranges from the windows' last frames.
pub(crate) fn visible_lines(ed: &Editor, b: BufferId) -> Vec<Range<u32>> {
    let mut lines: Vec<Range<u32>> = ed
        .views
        .iter()
        .filter(|(_, v)| v.buffer == b)
        .filter_map(|(_, v)| v.visible.as_ref())
        .map(|visible| visible.first_line..visible.last_line + 1)
        .collect();
    merge_lines(&mut lines);
    lines
}

pub(crate) fn merge_lines(lines: &mut Vec<Range<u32>>) {
    lines.sort_by_key(|r| r.start);
    lines.dedup_by(|later, earlier| {
        let overlaps = later.start <= earlier.end;
        if overlaps {
            earlier.end = earlier.end.max(later.end);
        }
        overlaps
    });
}

/// Both inputs must be merged and sorted.
pub(crate) fn lines_covered(had: &[Range<u32>], wanted: &[Range<u32>]) -> bool {
    wanted
        .iter()
        .all(|w| had.iter().any(|h| h.start <= w.start && w.end <= h.end))
}

pub(crate) fn symbol_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// The byte range of matching characters around `col`, including a run ending there.
pub(crate) fn run_at(line: &str, col: usize, matches: impl Fn(char) -> bool) -> Range<usize> {
    let start = line[..col]
        .char_indices()
        .rev()
        .take_while(|(_, c)| matches(*c))
        .last()
        .map_or(col, |(i, _)| i);
    let end = line[col..]
        .char_indices()
        .find(|(_, c)| !matches(*c))
        .map_or(line.len(), |(i, _)| col + i);
    start..end
}

/// A position between CR and LF counts as the end of the line.
pub(crate) fn symbol_bounds(text: &Text, at: Pos) -> Option<Range<Pos>> {
    let at = text.floor_char_boundary(at.min(text.len()));
    let line = text.line_range(text.line_of(at));
    let at = at.min(line.end);
    let from = text.floor_char_boundary(at.saturating_sub(SYMBOL_REACH).max(line.start));
    let to = text.floor_char_boundary((at + SYMBOL_REACH).min(line.end));
    let window = text.slice(from..to).to_cow();
    let Range { start, end } = run_at(&window, at - from, symbol_char);
    (start < end).then(|| from + start..from + end)
}

/// Check direction before converting positions, since byte_range clamps the end.
pub(crate) fn has_reversed_range(edits: &[TextEdit]) -> bool {
    edits.iter().any(|e| e.range.end < e.range.start)
}

pub(crate) fn apply_edits(
    text: &mut Text,
    encoding: PositionEncoding,
    edits: &[TextEdit],
) -> Result<ChangeSet, CmdError> {
    if has_reversed_range(edits) {
        return Err(CmdError::user(
            "The server sent an edit that ends before it starts",
        ));
    }
    let mut ranged = Vec::with_capacity(edits.len());
    for edit in edits {
        ranged.push((encoding.byte_range(text, edit.range), edit.new_text.as_str()));
    }
    ranged.sort_by_key(|(r, _)| (r.start, r.end));
    let whole = matches!(ranged.as_slice(), [(r, _)] if r.start == 0 && r.end == text.len());
    let mut builder = ChangeSet::builder(text.len());
    let mut end = 0;
    for (range, new) in ranged {
        if range.start < end {
            return Err(CmdError::user("The server sent overlapping edits"));
        }
        end = range.end;
        builder.replace(range, new);
    }
    let mut change = builder.build();
    if change.is_empty() {
        return Ok(change);
    }
    // A CR can pair with an unchanged LF. Keep intentional whole-file and uniform conversions.
    let keep_lf = !whole
        && text.rope().len_lines() > 1
        && change.edits().iter().any(|e| e.text.contains('\r'))
        && !has_cr(text);
    change.apply(text);
    if keep_lf && has_lone_lf(text) {
        let lf = convert_line_breaks(text, Eol::CrLf, Eol::Lf);
        lf.apply(text);
        change = change.compose(&lf);
    }
    Ok(change)
}
