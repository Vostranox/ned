// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Only the prompt is editable. The buffer keeps the agent and directory across restarts.

use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;

use ned_base::{AnchorId, BufferId, Pos};
use ned_core::buffer::{BufferFlags, BufferKind, BufferSpec, kind};
use ned_core::decor;
use ned_core::edit::commit::commit_buffer;
use ned_core::edit::open_tx::{Caps, Origin};
use ned_core::keymap::describe::KeyNames;
use ned_core::project::root;
use ned_core::redisplay::view::FollowEnd;
use ned_core::view::ScrollPolicy;
use ned_core::view::side::style;
use ned_core::{CmdError, Cx, Editor};
use ned_display::Icon;
use ned_text::{
    Anchor, ChangeSet, DecorKind, Decoration, Gravity, SelectionSet, SpanKeys, SpanPatch, SpanProps, Sticky,
    Text,
};

use super::input;

/// Keep the final newline in place when replacing the status, so point at the prompt stays put.
const MARK: &str = "\n";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Thread {
    /// Resolve the adapter at each start so configuration changes take effect.
    pub(crate) kind: Arc<str>,
    pub(crate) cwd: PathBuf,
    pub(crate) project: Option<PathBuf>,
}

struct Parts {
    prompt: Anchor,
    /// Byte count of the separator, status and final mark.
    between: usize,
}

/// Create a thread buffer with the composer's keymap.
///
/// # Errors
///
/// [`CmdError`] when the composer's mode cannot be turned on.
pub(crate) fn create(cx: &mut Cx<'_>, thread: Thread) -> Result<BufferId, CmdError> {
    let ed = cx.editor();
    let place = thread.project.as_deref().unwrap_or(&thread.cwd);
    let base = format!("{}/{}", root::display_name(ed, place), thread.kind);
    let name = ed.buffers.available_session_name(&base);
    let b = ed.create_buffer(
        BufferSpec {
            flags: BufferFlags::NO_LINE_NUMBERS,
            ..BufferSpec::new(&name, BufferKind::Special).tool(kind::AGENT)
        }
        .in_dir(thread.cwd.clone()),
    );
    if let Some(buffer) = ed.buffers.get_mut(b) {
        buffer.ext.insert(thread);
        buffer.ext.insert(ScrollPolicy::Conservative);
        buffer.ext.insert(ned_core::kill::CopyText(super::markdown::copy));
    }
    ed.buffers.remember_session_name(b, name);
    write(cx, b, 0..0, MARK, Style::Mark);
    if let Some(buffer) = cx.editor().buffers.get_mut(b) {
        buffer.start_prompt_history();
        buffer.last_sels = Some(SelectionSet::new(MARK.len()));
        let prompt = buffer.derived().anchors.hold(MARK.len(), Gravity::Left);
        buffer.ext.insert(FollowEnd(prompt.id()));
        buffer.ext.insert(Parts {
            prompt,
            between: MARK.len(),
        });
    }
    let ed = cx.editor();
    let ns = decor::namespace(ed, "agents.prompt");
    if let Some(faces) = style::faces(ed)
        && let Some(buffer) = ed.buffers.get_mut(b)
    {
        // The second mark covers the empty last line after a typed newline.
        for start in [Gravity::Left, Gravity::Right] {
            let mut band = request_band(MARK.len()..MARK.len(), faces.current.1);
            band.gravity = (start, Gravity::Right);
            band.evaporate = false;
            buffer.derived().decor.add(ns, band);
        }
    }
    input::setup(cx, b)?;
    Ok(b)
}

pub(super) fn request_band(range: Range<Pos>, face: ned_base::FaceId) -> Decoration {
    let mut band = Decoration::highlight(range, face);
    band.kind = DecorKind::LineBand { face };
    band
}

pub(crate) fn thread(ed: &Editor, b: BufferId) -> Option<&Thread> {
    ed.buffers.get(b)?.ext.get::<Thread>()
}

/// Returns the transcript end and prompt start, in that order.
pub(crate) fn parts(ed: &mut Editor, b: BufferId) -> Option<(Pos, Pos)> {
    ed.flush(b);
    boundaries(ed, b)
}

/// Callers must flush the buffer first.
pub(super) fn boundaries(ed: &Editor, b: BufferId) -> Option<(Pos, Pos)> {
    let buffer = ed.buffers.get(b)?;
    let parts = buffer.ext.get::<Parts>()?;
    let prompt = buffer.anchors().pos(parts.prompt.id())?;
    Some((prompt.checked_sub(parts.between)?, prompt))
}

pub(crate) fn prompt_start(ed: &mut Editor, b: BufferId) -> Option<Pos> {
    parts(ed, b).map(|(_, prompt)| prompt)
}

pub(super) fn prompt_anchor(ed: &Editor, b: BufferId) -> Option<AnchorId> {
    Some(ed.buffers.get(b)?.ext.get::<Parts>()?.prompt.id())
}

pub(crate) fn prompt(ed: &mut Editor, b: BufferId) -> Option<String> {
    ed.flush(b);
    saved_prompt(ed, b)
}

/// The editable text of the committed buffer, for a session capture.
pub(super) fn saved_prompt(ed: &Editor, b: BufferId) -> Option<String> {
    let (_, start) = boundaries(ed, b)?;
    let text = ed.buffers.get(b)?.text();
    Some(text.slice(start..text.len()).to_string())
}

pub(crate) fn transcript_tail(ed: &mut Editor, b: BufferId, lines: u32) -> Option<String> {
    let (end, _) = parts(ed, b)?;
    let text = ed.buffers.get(b)?.text();
    let first = text.line_of(end).saturating_sub(lines);
    let mut tail = text.slice(text.line_range(first).start..end).to_string();
    tail.truncate(tail.trim_end().len());
    Some(tail)
}

/// Prefer the selected window and skip hidden text, the status and the draft.
pub(crate) fn visible_transcript(ed: &mut Editor, b: BufferId) -> Option<String> {
    let (end, _) = parts(ed, b)?;
    let view = ned_core::view::ops::visible_windows(ed)
        .into_iter()
        .find(|v| ed.views.get(*v).is_some_and(|v| v.buffer == b))?;
    let ranges = ned_core::view::view::with_layout(ed, view, |layout, doc| layout.shown_bytes(doc))?;
    let text = ed.buffers.get(b)?.text();
    let mut out = String::new();
    for range in ranges {
        let to = range.end.min(end);
        if range.start < to {
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            for chunk in text.chunks(range.start..to) {
                out.push_str(chunk);
            }
        }
    }
    out.truncate(out.trim_end().len());
    Some(out)
}

#[derive(Clone, Copy)]
pub(super) enum Style {
    Mark,
    Plain,
    Quiet,
    User,
    Agent,
    Tool,
    Heading,
    Body,
}

pub(super) fn styles_for(ed: &Editor) -> impl Fn(Style) -> SpanPatch + Send + use<> {
    let shadow = ed.reg.faces.id("shadow");
    let section = ed.reg.keymaps.id(input::SECTION);
    let transcript = ed.reg.keymaps.id(input::TRANSCRIPT);
    let keys = SpanKeys::READ_ONLY | SpanKeys::FACE | SpanKeys::KEYMAP;
    move |style| SpanPatch {
        keys,
        props: SpanProps {
            read_only: Some(true),
            face: match style {
                Style::Quiet | Style::Heading => shadow,
                _ => None,
            },
            keymap: match style {
                Style::Tool | Style::Heading | Style::Body => section,
                _ => transcript,
            },
            sticky: Sticky {
                front: SpanKeys::READ_ONLY,
                rear_nonsticky: if matches!(style, Style::Mark) {
                    keys
                } else {
                    keys - SpanKeys::READ_ONLY
                },
            },
            ..SpanProps::default()
        },
    }
}

pub(super) fn write(cx: &mut Cx<'_>, b: BufferId, at: Range<Pos>, text: &str, style: Style) -> bool {
    let mut changes = ChangeSet::builder(at.len());
    changes.replace(0..at.len(), text);
    rewrite(cx, b, at.start, &changes.build(), style)
}

/// Edits are relative to a message or part of one. Map the entire batch before setting
/// spans so that anchors, selections and the draft history see just one change.
pub(super) fn rewrite(cx: &mut Cx<'_>, b: BufferId, start: Pos, changes: &ChangeSet, style: Style) -> bool {
    let Some(last) = changes.edits().last() else {
        return true;
    };
    // Commit user edits separately so they cannot inherit the transcript's write permissions.
    commit_buffer(cx, b);
    let ed = cx.editor();
    let Some(buffer) = ed.buffers.get(b) else {
        return false;
    };
    let before = buffer.version();
    let prefix = boundaries(ed, b)
        .filter(|&(_, prompt)| start + last.at.end < prompt)
        .map(|(_, prompt)| prompt - changes.len_before() + changes.len_after());
    let old = buffer.text();
    let mut len = old.len();
    let mut shifts = smallvec::SmallVec::<[(_, _, _); 1]>::new();
    for edit in changes.edits().iter().rev() {
        let at = start + edit.at.start..start + edit.at.end;
        if old.get_slice(at.clone()).is_none() {
            return false;
        }
        len = len - at.len() + edit.text.len();
        if ned_core::edit::open_tx::check_size(len).is_err() {
            return false;
        }
        let end = old.line_of(at.end);
        let new = old.line_of(at.start) + edit.text.bytes().filter(|&c| c == b'\n').count() as u32;
        if end != new {
            // Rewrapping may leave part of the margin before the first unchanged word.
            let moves_line = (!at.is_empty() || end > 0 && edit.text.ends_with('\n'))
                && old
                    .chunks(old.line_range(end).start..at.end)
                    .all(|s| s.trim().is_empty());
            shifts.push((end, new, moves_line));
        }
    }
    let edges = selected_edges(ed, b, start, changes, old);
    let patch = styles_for(ed);
    let Ok(mut tx) = cx.edit_with(b, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO) else {
        return false;
    };
    for edit in changes.edits().iter().rev() {
        if tx
            .replace(start + edit.at.start..start + edit.at.end, &edit.text)
            .is_err()
        {
            return false;
        }
    }
    for i in 0..changes.edits().len() {
        let written = changes.post_range(i);
        if !written.is_empty() {
            let _ = tx.set_span(start + written.start..start + written.end, patch(style));
        }
    }
    if commit_buffer(cx, b).is_none() {
        return false;
    }
    let ed = cx.editor();
    if let Some(end) = prefix
        && let Some(buffer) = ed.buffers.get_mut(b)
    {
        ned_core::kill::prefix_changed(buffer, before, end);
    }
    for edge in edges {
        let sels = &mut ed.views[edge.view].sels;
        if let Some(mut sel) = sels.get(edge.index).copied() {
            let at = if edge.head {
                Some(&mut sel.head)
            } else {
                sel.mark.as_mut()
            };
            if let Some(at) = at
                && *at == edge.gap.start
            {
                *at = edge.gap.end;
                sels.set(edge.index, sel);
            }
        }
    }
    for (end, new, moves_line) in shifts {
        adjust_windows(ed, b, end, new, moves_line);
    }
    true
}

struct SelectedEdge {
    view: ned_base::ViewId,
    index: usize,
    head: bool,
    gap: Range<Pos>,
}

fn selected_edges(
    ed: &Editor,
    b: BufferId,
    start: Pos,
    changes: &ChangeSet,
    old: &Text,
) -> Vec<SelectedEdge> {
    let mut edges = Vec::new();
    for (view, v) in ed.views.iter().filter(|(_, v)| v.buffer == b) {
        for (index, s) in v.sels.as_slice().iter().enumerate() {
            let first = s
                .range()
                .filter(|r| v.sels.region.is_active() && !r.is_empty())
                .map(|r| r.start);
            for (head, at) in [(true, Some(s.head)), (false, s.mark)] {
                if let Some(at) = at
                    && let Some(gap) = selected_gap(old, start, changes, at, first == Some(at))
                {
                    edges.push(SelectedEdge {
                        view,
                        index,
                        head,
                        gap,
                    });
                }
            }
        }
    }
    edges
}

/// Keep a selection with its first character when a wrap inserts a margin.
/// Other positions stay before streamed insertions, but follow a tab when
/// wrapped code expands it into spaces or a wider window restores it.
fn selected_gap(old: &Text, start: Pos, changes: &ChangeSet, at: Pos, first: bool) -> Option<Range<Pos>> {
    let p = at.checked_sub(start)?;
    if p >= changes.len_before() {
        return None;
    }
    let edits = changes.edits();
    let i = edits.partition_point(|e| e.at.end < p);
    let edit = edits.get(i).filter(|e| e.at.end == p && !e.text.is_empty())?;
    if !first {
        if edit.at.is_empty() || !edit.text.trim().is_empty() {
            return None;
        }
        let before = old.slice(start + edit.at.start..at).to_cow();
        if !before.trim().is_empty() || !(before.contains('\t') || edit.text.contains('\t')) {
            return None;
        }
    }
    let gap = changes.post_range(i);
    Some(start + gap.start..start + gap.end)
}

pub(super) fn adjust_windows(ed: &mut Editor, b: BufferId, old_end: u32, new_end: u32, moves_line: bool) {
    let Some(buffer) = ed.buffers.get(b) else { return };
    if old_end != new_end {
        for (_, view) in ed.views.iter_mut().filter(|(_, v)| v.buffer == b) {
            if view.sels.primary().head == buffer.text().len() {
                continue;
            }
            let mut top = view.layout.top();
            if top.block > old_end || moves_line && top.block == old_end {
                top.block = top.block - old_end + new_end;
                view.layout.adjust_top(top);
            }
        }
    }
}

pub(crate) fn set_status(cx: &mut Cx<'_>, b: BufferId, status: &str) {
    let Some((end, prompt)) = parts(cx.editor(), b) else {
        return;
    };
    let mut old = end..prompt - MARK.len();
    let text = if status.is_empty() {
        String::new()
    } else {
        format!("\n{}", status.trim_end_matches('\n'))
    };
    let ed = cx.editor();
    let Some(buffer) = ed.buffers.get(b) else { return };
    let previous = buffer.text().slice(old.clone()).to_cow();
    if previous == text {
        return;
    }
    let options = ed.reg.keymaps.id(super::permission::OPTIONS);
    let had_choices = buffer
        .spans()
        .at(old.end)
        .is_some_and(|span| span.keymap == options);
    let form = crate::hub::session_in(ed, b)
        .and_then(|id| super::elicitation::open(ed, id))
        .and_then(|q| {
            let question = q.text.strip_suffix(MARK)?;
            let prefix = text.strip_suffix(question)?;
            Some((prefix, question, end + prefix.len() + q.rows.first()?.start))
        });
    // A queued follow-up or an attachment changes the lines above the form.
    // Leave the question and the cursor on its selected answer in every window.
    let mut replacement = text.as_str();
    if had_choices
        && let Some((prefix, question, _)) = form
        && previous.ends_with(question)
    {
        old.end -= question.len();
        replacement = prefix;
    }
    let choices = form.map(|(_, _, at)| at);
    let style = if choices.is_some() {
        Style::Plain
    } else {
        Style::Quiet
    };
    if !write(cx, b, old, replacement, style) {
        return;
    }
    if choices.is_some() || had_choices {
        // End-of-line on the last option is the permanent newline before the
        // draft. Include it in the keymap and restore it when the form goes away.
        let mark = end + text.len();
        let mut patch = styles_for(cx.editor())(Style::Mark);
        patch.keys = SpanKeys::KEYMAP;
        if choices.is_some() {
            patch.props.keymap = options;
        }
        if let Ok(mut tx) = cx.edit_with(b, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO) {
            let _ = tx.set_span(choices.unwrap_or(mark)..mark + MARK.len(), patch);
        }
        commit_buffer(cx, b);
    }
    let ed = cx.editor();
    let spinner = crate::notify::faces(ed).map(|f| f.spinner);
    let ns = decor::namespace(ed, "agents.wait");
    if let Some(buffer) = ed.buffers.get_mut(b)
        && let Some(parts) = buffer.ext.get_mut::<Parts>()
    {
        parts.between = text.len() + MARK.len();
        let marks = spinner
            .filter(|_| status.starts_with(Icon::SPINNER.glyph))
            .map(|face| {
                let start = end + 1;
                Decoration::highlight(start..start + Icon::SPINNER.glyph.len(), face)
            });
        buffer
            .derived()
            .decor
            .replace(ns, None, marks.into_iter().collect());
    }
}

pub(crate) fn note(cx: &mut Cx<'_>, b: BufferId, text: &str) {
    let Some((end, _)) = parts(cx.editor(), b) else {
        return;
    };
    let line: String = text
        .lines()
        .flat_map(|line| [shown(line), "\n".to_owned()])
        .collect();
    write(cx, b, end..end, &line, Style::Plain);
}

/// Only ned's own text may contain key substitutions.
pub(crate) fn hint(cx: &mut Cx<'_>, b: BufferId, text: &str) {
    let line = KeyNames::new(cx.editor(), b).substitute(text).into_owned();
    note(cx, b, &line);
}

/// Escape control characters so agent text cannot hide or redirect what the user sees.
pub(crate) fn shown(text: &str) -> String {
    escaped(text, false)
}

/// A trailing newline alone doesn't warrant an ellipsis.
pub(super) fn first_line(text: &str) -> String {
    let Some((first, rest)) = text.split_once('\n') else {
        return shown(text);
    };
    let mut label = shown(first.strip_suffix('\r').unwrap_or(first));
    if !rest.is_empty() {
        label.push_str(" …");
    }
    label
}

/// Keep line breaks and tabs in Markdown and command output, including across chunk boundaries.
pub(crate) fn multiline(text: &str) -> String {
    escaped(text, true)
}

fn escaped(text: &str, multiline: bool) -> String {
    let mut shown = String::with_capacity(text.len());
    for (at, c) in text.char_indices() {
        if multiline && c == '\r' && text.as_bytes().get(at + 1) == Some(&b'\n') {
            continue;
        }
        if multiline && matches!(c, '\n' | '\t') {
            shown.push(c);
        } else if ned_core::link::hidden_control(c) {
            shown.extend(c.escape_unicode());
        } else {
            shown.push(c);
        }
    }
    shown
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_characters_are_written_out() {
        assert_eq!(shown("a\u{1b}[2Jb\nc é"), "a\\u{1b}[2Jb\\u{a}c é");
        assert_eq!(multiline("\t\u{1b}[2J\r\n\u{202e}x"), "\t\\u{1b}[2J\n\\u{202e}x");
    }

    #[test]
    fn streamed_text_stays_outside_an_existing_selection() {
        use ned_app::headless::Harness;
        use ned_text::{RegionState, Selection, diff::word_changes};

        let mut h = Harness::new(Default::default()).expect("editor");
        h.update(|cx| {
            let ed = cx.editor();
            let frame = ed.focused_frame().expect("frame");
            let view = ed.focused_view(frame).expect("window");
            let b = ed.create_buffer(BufferSpec::scratch("answer").with_text(Text::from("alpha\n")));
            ed.show_buffer(view, b);
            let sels = &mut ed.views[view].sels;
            sels.set(
                0,
                Selection {
                    head: 5,
                    mark: Some(0),
                    goal: None,
                },
            );
            sels.set_region(RegionState::Active);
            let changes = word_changes("alpha\n", "alpha\tbeta\n");
            assert!(rewrite(cx, b, 0, &changes, Style::Plain));
            assert_eq!(cx.editor().views[view].sels.primary().range(), Some(0..5));
        });
    }
}
