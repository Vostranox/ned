// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Comment toggling and continuation. Prefer the fresh tree for Lua's `--[[`, which the
//! syntax table reads as a line comment. Fall back to the table for unclosed `/*`.

use std::ops::Range;
use std::sync::Arc;

use ned_base::{BufferId, Pos, ViewId};
use ned_core::command::{Args, CmdError, CmdFlags, CmdResult, CommandDef, Handler, Invocation};
use ned_core::cx::Cx;
use ned_core::editor::Editor;
use ned_core::option::{OptType, opt};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::select::ops::{active_region, region_lines};
use ned_core::select::{SelCx, run_each};
use ned_core::syntax::languages::languages;
use ned_core::syntax::state::{SyntaxState, indent_spec, with_syntax};
use ned_lang::syntax::newcomment::{CommentPlan, CommentSpec};
use ned_lang::syntax::{Class, CommentStyle, Flags, Overrides, PpssCache, Syntax, lang};
use ned_lang::{InjectionLayer, LanguageDef, Parsed, SyntaxTree};
use ned_text::{Selection, SelectionSet, Text};
use tree_sitter::Node;

use crate::indent::{indentation, sel_text, text_of};
use crate::insert::edit_error;

const NO_COMMENT_SYNTAX: &str = "No comment syntax is defined";

const COMMENT_COLUMN: u32 = 32;

/// JSONC uses C's comment delimiters. Expression kills still need the JSON
/// table so slashes and stars in paths stay part of the symbol.
fn comment_override(def: &LanguageDef) -> Option<&'static lang::LangSyntax> {
    match &*def.name {
        "json" => lang::builtin("c"),
        _ => None,
    }
}

/// Selections run bottom to top. Use the same parse and text for every embedded
/// lookup, even after a later line has changed in the open transaction.
struct Comments {
    parsed: Option<Parsed>,
    cache: PpssCache,
    tab: u32,
}

impl Comments {
    fn new(ed: &mut Editor, inv: &Invocation) -> Self {
        ed.flush(inv.buffer);
        let parsed = ed.buffers.get(inv.buffer).and_then(|buffer| {
            let state = buffer.ext.get::<SyntaxState>()?;
            let parsed = state.parsed()?;
            (state.is_fresh(buffer.version())
                && parsed.tree.text().stamp() == buffer.text().stamp()
                && !parsed.injections.is_empty()
                && state.def().syntax.comment.as_ref()?.delimiters() == ("<!--", "-->"))
                .then(|| parsed.clone())
        });
        Self {
            parsed,
            cache: PpssCache::new(),
            tab: indent_spec(ed, inv.buffer, inv.view).tab_width,
        }
    }

    fn with_rule<R>(
        &self,
        s: &mut SelCx<'_, '_>,
        lines: Range<u32>,
        plan: impl FnOnce(&Syntax<'_>, &CommentSpec, Option<Embedded<'_>>) -> R,
    ) -> Result<R, CmdError> {
        let b = s.buffer();
        let ed = s.cx().editor();
        let missing = || CmdError::user(NO_COMMENT_SYNTAX);
        let buffer = ed.buffers.get(b).ok_or_else(missing)?;
        let state = buffer.ext.get::<SyntaxState>().ok_or_else(missing)?;
        if let Some(rules) = comment_override(state.def()) {
            let spec = rules.comment.as_ref().ok_or_else(missing)?;
            let syntax = Syntax::new(buffer.text(), &rules.syntax, state.overrides(), &self.cache);
            return Ok(plan(&syntax, spec, None));
        }
        let host = state.def().syntax.comment.as_ref().ok_or_else(missing)?;
        if let Some(parsed) = &self.parsed
            && let Some((layer, bounds)) =
                comment_layer(parsed, crate::lines::span(parsed.tree.text(), &lines))
            && let Some(def) = languages(ed).get(layer.queries().language())
            && let rules = comment_override(&def).unwrap_or(&def.syntax)
            && let Some(spec) = &rules.comment
        {
            let overrides = Overrides::new();
            let syntax = Syntax::new(parsed.tree.text(), &rules.syntax, &overrides, &self.cache);
            // The cache resets when the left edge changes to a different block.
            let syntax = syntax.narrowed_with(bounds, &self.cache);
            let embedded = Embedded {
                host,
                def: &def,
                root: layer.tree().root(),
            };
            return Ok(plan(&syntax, spec, Some(embedded)));
        }
        Ok(plan(&state.syntax(buffer.text()), host, None))
    }

    fn toggle(&self, s: &mut SelCx<'_, '_>, first: u32, last: u32) -> CmdResult {
        let edits = self.with_rule(s, first..last + 1, |syntax, spec, layer| match layer {
            Some(layer) => layer.toggle(syntax, spec, first, last, self.tab),
            None => spec.comment_lines(syntax, first, last, self.tab),
        })?;
        apply(s, edits)
    }
}

/// Only the host's script, style and fenced code bodies, never metadata, template
/// expressions or a language nested inside a comment.
fn comment_layer(parsed: &Parsed, span: Range<Pos>) -> Option<(&InjectionLayer, Range<Pos>)> {
    let (layer, bounds) = parsed
        .injections
        .overlapping(span.start..span.start + 1)
        .filter(|layer| layer.depth() == 1)
        .find_map(|layer| {
            let bounds = layer
                .ranges()
                .find(|r| r.contains(&span.start) && span.end <= r.end)?;
            Some((layer, bounds))
        })?;
    let body = parsed
        .tree
        .root()
        .named_descendant_for_byte_range(bounds.start, bounds.end)?;
    matches!(
        (body.kind(), body.parent()?.kind()),
        ("code_fence_content", "fenced_code_block")
            | ("raw_text", "script_element" | "style_element" | "element")
    )
    .then_some((layer, bounds))
}

struct Embedded<'a> {
    host: &'a CommentSpec,
    def: &'a LanguageDef,
    root: Node<'a>,
}

impl Embedded<'_> {
    /// A scan started at the line can mistake a literal opener for a comment.
    fn comment_edge(&self, range: &Range<Pos>, span: &Range<Pos>) -> bool {
        let Some(node) = self.root.named_descendant_for_byte_range(range.start, range.end) else {
            return false;
        };
        self.def.fontify.is_comment(node.kind())
            && node.start_byte() >= span.start
            && node.end_byte() <= span.end
            && (node.start_byte() == range.start || node.end_byte() == range.end)
    }

    fn toggle(
        &self,
        syntax: &Syntax<'_>,
        spec: &CommentSpec,
        first: u32,
        last: u32,
        tab: u32,
    ) -> CommentPlan {
        let text = syntax.text();
        // Include the newline that terminates a line comment, never the next cursor's text.
        let span = text.line_range(first).start..text.line_range(last + 1).start.min(syntax.end());
        let selected = syntax.narrowed(span.clone());
        // A host wrapper inserted before grammar preparation must still toggle off afterwards.
        let (open, close) = self.host.delimiters();
        if (first..=last).all(|line| {
            let content = text.slice(text.line_range(line)).to_cow();
            let line = content.trim_matches(BLANKS);
            line.is_empty() || line.strip_prefix(open).is_some_and(|rest| rest.ends_with(close))
        }) {
            return self.host.comment_lines(&selected, first, last, tab);
        }
        let fallback = || self.host.insert_lines(&selected, first, last, tab);
        if syntax.ppss(span.start).in_string_or_comment() {
            return fallback();
        }
        let plan = spec.comment_lines(&selected, first, last, tab);
        let (start, end) = spec.delimiters();
        if plan.uncomment {
            if !plan
                .edits
                .iter()
                .all(|edit| self.comment_edge(&edit.range, &span))
            {
                return fallback();
            }
        } else if !end.is_empty() {
            // Block delimiters inside a new wrapper can close it early, even inside a string.
            let content = text.slice(span).to_cow();
            if content.contains(start) || content.contains(end) {
                return fallback();
            }
        }
        plan
    }
}

/// Apply edits backwards so the remaining byte ranges stay valid.
fn apply(s: &mut SelCx<'_, '_>, plan: CommentPlan) -> CmdResult {
    for edit in plan.edits.into_iter().rev() {
        s.replace(edit.range, &edit.text).map_err(edit_error)?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum CommentAction {
    Toggle,
    Advance(u32),
    EndOfLine,
}

struct CommentGroup {
    start: usize,
    first: u32,
    last: u32,
    toggle: bool,
}

/// Choose whether to add or remove markers once for every set of overlapping
/// lines. Clipping a mixed selection to its already commented prefix would
/// uncomment code. Keep each cursor's destination from the original text.
fn comment_groups(
    cx: &mut Cx<'_>,
    inv: &Invocation,
    mut target: impl FnMut(&Text, &SelectionSet, &Selection) -> Option<((u32, u32), CommentAction)>,
) -> CmdResult {
    let ed = cx.editor();
    let comments = Comments::new(ed, inv);
    let text = ed.buffers.get(inv.buffer).ok_or(CmdError::Cancelled)?.text();
    let sels = &ed.views.get(inv.view).ok_or(CmdError::Cancelled)?.sels;
    let mut actions = Vec::with_capacity(sels.len());
    let mut groups: Vec<CommentGroup> = Vec::new();
    for (i, sel) in sels.as_slice().iter().enumerate() {
        let Some(((first, last), action)) = target(text, sels, sel) else {
            actions.push(None);
            continue;
        };
        actions.push(Some(action));
        let mut group = CommentGroup {
            start: i,
            first,
            last,
            toggle: !matches!(action, CommentAction::EndOfLine),
        };
        // A backward count can reach across several earlier selections.
        while let Some(previous) = groups.pop_if(|g| g.last >= group.first) {
            group.start = previous.start;
            group.first = group.first.min(previous.first);
            group.last = group.last.max(previous.last);
            group.toggle |= previous.toggle;
        }
        groups.push(group);
    }
    let mut start = actions.len();
    let mut result = Ok(None);
    run_each(cx, inv, |s| {
        let i = s.index();
        let action = actions[i].ok_or_else(|| CmdError::user("Nothing to comment"))?;
        if i < start {
            let group = groups.pop().ok_or(CmdError::Cancelled)?;
            start = group.start;
            result = if group.toggle {
                comments.toggle(s, group.first, group.last).map(|()| None)
            } else {
                end_of_line_comment(s, group.first, &comments).map(|()| Some(s.selection().head))
            };
        }
        if let Some(head) = result.clone()? {
            s.set_head(head);
        } else if let CommentAction::Advance(next) = action {
            let text = sel_text(s);
            s.set_head(indentation(&text, next).end);
        }
        Ok(())
    })
}

fn toggle_line_comment(cx: &mut Cx<'_>, inv: &Invocation, _: &Args) -> CmdResult {
    comment_groups(cx, inv, |text, sels, sel| {
        let lines = crate::lines::block(text, sel, sels.region.is_active());
        Some(((lines.start, lines.end - 1), CommentAction::Toggle))
    })
}

/// Whether `edit.comment_line` last ran with a negative count and no active region.
/// On an immediate repeat, this flag in `Editor::ext` negates a nonnegative count.
#[derive(Debug, Default)]
struct CommentedBackward(bool);

/// Return the inclusive range and target line. A backward count stops at the second
/// line and does nothing there. On the first line it toggles that line itself.
fn comment_line_range(text: &Text, line: u32, count: i64) -> Option<((u32, u32), u32)> {
    let last_line = text.line_count().saturating_sub(1);
    if count >= 0 {
        let reach = u32::try_from(count.saturating_sub(1).max(0)).unwrap_or(u32::MAX);
        let last = line.saturating_add(reach).min(last_line);
        return Some(((line, last), (last + 1).min(last_line)));
    }
    let above = u32::try_from(count.unsigned_abs()).unwrap_or(u32::MAX);
    let target = line.saturating_sub(above.saturating_add(1));
    let next = (target + 1).min(last_line);
    if line == 0 {
        return Some(((0, 0), next));
    }
    let first = target + 1;
    (first < line).then_some(((first, line - 1), next))
}

fn comment_line(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let mut count = inv.prefix.numeric();
    if count >= 0 && inv.last == Some(inv.command) && backward_last(cx.editor()) {
        count = -count;
    }
    let mut region = false;
    let outcome = comment_groups(cx, inv, |text, sels, sel| {
        let (lines, next) = if let Some(range) = active_region(sels, sel) {
            region = true;
            let lines = region_lines(text, &range);
            (lines, (lines.1 + 1).min(text.line_count().saturating_sub(1)))
        } else {
            comment_line_range(text, text.line_of(sel.head), count)?
        };
        Some((lines, CommentAction::Advance(next)))
    });
    cx.editor().ext.get_or_default::<CommentedBackward>().0 = !region && count < 0;
    outcome
}

fn backward_last(ed: &Editor) -> bool {
    ed.ext.get::<CommentedBackward>().is_some_and(|b| b.0)
}

fn comment_dwim(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    comment_groups(cx, inv, |text, sels, sel| {
        if let Some(region) = active_region(sels, sel) {
            let region = trimmed(text, &region)?;
            Some((region_lines(text, &region), CommentAction::Toggle))
        } else {
            let line = text.line_of(sel.head);
            Some(((line, line), CommentAction::EndOfLine))
        }
    })
}

/// Leave a line alone if the region touches only its indentation.
fn trimmed(text: &Text, region: &Range<Pos>) -> Option<Range<Pos>> {
    let solid = |line: u32| {
        let range = text.line_range(line);
        let (from, to) = (range.start.max(region.start), range.end.min(region.end));
        let blank = from >= to
            || text
                .slice(from..to)
                .to_cow()
                .trim_matches([' ', '\t', '\r', '\n'])
                .is_empty();
        (!blank).then_some(from..to)
    };
    let lines = text.line_of(region.start)..=text.line_of(region.end);
    let start = lines.clone().find_map(solid)?.start;
    let end = lines.rev().find_map(solid)?.end;
    Some(start..end)
}

fn end_of_line_comment(s: &mut SelCx<'_, '_>, line: u32, comments: &Comments) -> CmdResult {
    let tab = comments.tab;
    let b = s.buffer();
    let text = text_of(s.cx().editor(), b);
    let range = text.line_range(line);
    let (existing, start, end) = comments.with_rule(s, line..line + 1, |syntax, spec, _| {
        (
            comment_on_line(syntax, range.start, range.end),
            spec.insert_start(),
            spec.insert_end(),
        )
    })?;
    if let Some(at) = existing {
        s.set_head(at);
        return Ok(());
    }
    let blank = indentation(&text, line).end == range.end;
    let code_end = range.start
        + text
            .slice(range.clone())
            .to_string()
            .trim_end_matches([' ', '\t'])
            .len();
    let (at, padding) = if blank {
        (range.end, String::new())
    } else {
        let column = text
            .to_line_col(code_end, ned_base::ColumnUnit::Display { tab })
            .1;
        let pad = if column < COMMENT_COLUMN {
            COMMENT_COLUMN - column
        } else {
            1
        };
        (code_end, " ".repeat(pad as usize))
    };
    if !blank && code_end < range.end {
        s.delete(code_end..range.end).map_err(edit_error)?;
    }
    let inserted = format!("{padding}{start}{end}");
    s.replace(at..at, &inserted).map_err(edit_error)?;
    s.set_head(at + padding.len() + start.len());
    Ok(())
}

pub(crate) fn may_start_comment(syntax: &Syntax<'_>, at: Pos) -> bool {
    let entry = syntax.entry(at);
    entry.class() == Class::CommentStart || entry.has(Flags::COMMENT_START_FIRST)
}

/// Ignore block comments continued from earlier lines. Limit parse-state lookups
/// to possible starters, including the first half of a two-character marker.
fn comment_on_line(syntax: &Syntax<'_>, start: Pos, end: Pos) -> Option<Pos> {
    let mut at = start;
    while at < end {
        if may_start_comment(syntax, at) {
            let first = syntax.next(at);
            let second = syntax.next(first).min(end);
            for probe in [first, second] {
                if let Some(begin) = comment_begun_at(syntax, probe, start) {
                    return Some(after_starter(syntax, begin, end));
                }
            }
        }
        at = syntax.next(at);
    }
    None
}

fn comment_begun_at(syntax: &Syntax<'_>, pos: Pos, start: Pos) -> Option<Pos> {
    let state = syntax.ppss(pos);
    state.comment?;
    state.comment_or_string_start.filter(|begin| *begin >= start)
}

fn after_starter(syntax: &Syntax<'_>, begin: Pos, end: Pos) -> Pos {
    let mut after = syntax.next(begin);
    while after < end && matches!(syntax.class(after), Class::CommentStart | Class::Punct) {
        after = syntax.next(after);
    }
    while after < end && syntax.char_at(after) == Some(' ') {
        after = syntax.next(after);
    }
    after
}

ned_core::declare_options! {
    /// Which comments `\[edit.electric_newline]` continues on the next line.
    /// `block` continues block comments (` * ` under a `/*`'s star, then the prefix of the
    /// previous line). `all` also continues line comments (`//`, `#`, `--`, Rust's `///` and `//!`)
    /// when the comment starts its line. `off` disables continuation. On the comment's last line, if
    /// only the prefix remains, `\[edit.electric_newline]` removes it instead. `edit.newline_no_comment`
    /// breaks the line without continuing the comment.
    pub COMMENT_CONTINUE: Arc<str> = "editing.comment_continue", default Arc::from(CONTINUE_BLOCK),
        scopes GLOBAL | MODE | BUFFER, flags SAFE, type continue_values(), example Arc::from(CONTINUE_ALL);
}

pub const CONTINUE_BLOCK: &str = "block";

pub const CONTINUE_ALL: &str = "all";

pub const CONTINUE_OFF: &str = "off";

fn continue_values() -> OptType {
    OptType::Enum(Arc::from(
        [CONTINUE_BLOCK, CONTINUE_ALL, CONTINUE_OFF].map(Arc::from),
    ))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Continue {
    Off,
    Block,
    All,
}

impl Continue {
    /// Return `Off` to skip waiting for a fresh tree when no cursor could be in a comment.
    pub(crate) fn at_cursors(ed: &mut Editor, buffer: BufferId, view: ViewId) -> Self {
        let which = match &*opt(ed, COMMENT_CONTINUE, buffer, view) {
            CONTINUE_ALL => Self::All,
            CONTINUE_OFF => return Self::Off,
            _ => Self::Block,
        };
        if may_be_in_comment(ed, buffer, view) {
            which
        } else {
            Self::Off
        }
    }
}

/// Even a stale tree can catch later lines of a Lua block that the table reads as code.
fn may_be_in_comment(ed: &mut Editor, buffer: BufferId, view: ViewId) -> bool {
    ed.flush(buffer);
    let Some(sels) = ed.views.get(view).map(|v| v.sels.clone()) else {
        return false;
    };
    with_syntax(ed, buffer, |syntax, state| {
        let last = state.and_then(|state| Some((state.tree()?, state.pending())));
        sels.as_slice().iter().any(|sel| {
            syntax.ppss(sel.head).comment.is_some()
                || last.is_some_and(|(tree, pending)| {
                    let at = pending.iter().rev().fold(sel.head, |p, map| map.backward(p));
                    matches!(tree_comment(tree.root(), tree.text(), at), TreeSays::Block(_))
                })
        })
    })
    .unwrap_or(false)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Continuation {
    /// `closer` is the prefix for a separate line holding the closing marker.
    Break { prefix: String, closer: Option<String> },
    /// Remove the empty prefix from byte `keep` onward without breaking the line.
    End { keep: usize },
}

struct Found {
    start: Pos,
    block: bool,
    end: Option<Pos>,
    /// The start of its closer, when the tree has the closer as a node (Lua's `]]`).
    closer: Option<Pos>,
}

enum TreeSays {
    Block(Found),
    /// It is in a string, or after a block comment's closer: nothing continues.
    Not,
    /// It is elsewhere, or in a line comment: the syntax table says.
    Other,
}

/// Compute for all cursors before the first edit invalidates the tree.
pub(crate) fn continuation(
    syntax: &Syntax<'_>,
    root: Option<Node<'_>>,
    head: Pos,
    which: Continue,
) -> Option<Continuation> {
    if which == Continue::Off {
        return None;
    }
    let text = syntax.text();
    let found = match root.map(|root| tree_comment(root, text, head)) {
        Some(TreeSays::Block(found)) => found,
        Some(TreeSays::Not) => return None,
        Some(TreeSays::Other) | None => table_comment(syntax, head)?,
    };
    if found.block && inside_closer(syntax, &found, head) {
        return None;
    }
    let line_no = text.line_of(head);
    let range = text.line_range(line_no);
    let line = text.slice(range.clone()).to_string();
    let next_line = || text.slice(text.line_range(line_no + 1)).to_string();
    let at = head - range.start;
    let indent = line.len() - line.trim_start_matches(BLANKS).len();
    if !found.block {
        // A script's interpreter line (`#!`) is no comment to continue.
        if which != Continue::All || found.start == 0 && line.starts_with("#!") {
            return None;
        }
        return line_comment(
            &line,
            at,
            found.start.checked_sub(range.start)?,
            indent,
            next_line,
        );
    }
    let (prefix, star) = match found.start.checked_sub(range.start) {
        Some(start) => opener_prefix(&line, at, start)?,
        None => {
            let (prefix, star) = inner_prefix(&line, at, indent)?;
            if star.is_some() && line[prefix.len()..].trim_end_matches(BLANKS).is_empty() {
                // A bare prefix between paragraphs (` *` above ` * @param`) still continues.
                return Some(if star_run(next_line().trim_start_matches(BLANKS)) > 0 {
                    Continuation::Break {
                        prefix: spaced(prefix),
                        closer: None,
                    }
                } else {
                    Continuation::End { keep: indent }
                });
            }
            (prefix, star)
        }
    };
    let rest = &line[at..];
    let closer = rest.trim_matches(BLANKS);
    let closer_end = head + rest.trim_end_matches(BLANKS).len();
    let closes = !closer.is_empty()
        && !closer.contains(|c: char| c.is_whitespace() || c.is_alphanumeric())
        && match found.end {
            Some(end) => end == closer_end,
            None => syntax.ppss(closer_end).comment.is_none(),
        };
    if closes && line[..at].trim_matches(BLANKS).is_empty() {
        // A closer already on its own line needs a normal newline, without a comment prefix.
        return None;
    }
    let closer = closes.then(|| prefix[..star.unwrap_or(prefix.len())].to_owned());
    Some(Continuation::Break { prefix, closer })
}

/// The tree may identify the closer (`]|]`). Otherwise check for a split pair (`*|/`).
fn inside_closer(syntax: &Syntax<'_>, found: &Found, head: Pos) -> bool {
    match (found.closer, found.end) {
        (Some(closer), Some(end)) => closer < head && head < end,
        _ => {
            head > 0
                && syntax
                    .entry(syntax.prev(head))
                    .flags()
                    .contains(Flags::COMMENT_END_FIRST)
                && syntax.entry(head).flags().contains(Flags::COMMENT_END_SECOND)
        }
    }
}

fn spaced(mut prefix: String) -> String {
    if !prefix.ends_with(BLANKS) {
        prefix.push(' ');
    }
    prefix
}

const BLANKS: [char; 2] = [' ', '\t'];

fn tree_comment(root: Node<'_>, text: &Text, head: Pos) -> TreeSays {
    let Some(leaf) = head
        .checked_sub(1)
        .and_then(|before| root.descendant_for_byte_range(before, head))
    else {
        return TreeSays::Other;
    };
    // The outermost of the comment nodes around the leaf (Rust's `doc_comment` is in a `line_comment`).
    let mut comment = None;
    let mut node = Some(leaf);
    while let Some(n) = node {
        if n.kind().contains("comment") {
            comment = Some(n);
        } else if comment.is_some() {
            break;
        } else if n.kind().contains("string") {
            return TreeSays::Not;
        }
        node = n.parent();
    }
    let Some(comment) = comment else {
        return TreeSays::Other;
    };
    let start = comment.start_byte();
    // A line comment's node may hold the line break that ends it.
    let mut end = comment.end_byte();
    let last_line = text.line_of(end);
    if end > start && last_line > 0 && text.line_range(last_line).start == end {
        end = text.line_range(last_line - 1).end;
    }
    let closer = comment
        .child_by_field_name("end")
        .map(|closer| closer.start_byte());
    let block =
        comment.kind().contains("block") || closer.is_some() || text.line_of(start) != text.line_of(end);
    match (block, head < end) {
        (true, true) => TreeSays::Block(Found {
            start,
            block,
            end: Some(end),
            closer,
        }),
        (true, false) => TreeSays::Not,
        (false, _) => TreeSays::Other,
    }
}

pub(crate) fn line_comment_start(syntax: &Syntax<'_>, head: Pos) -> Option<Pos> {
    table_comment(syntax, head).filter(|c| !c.block).map(|c| c.start)
}

fn table_comment(syntax: &Syntax<'_>, head: Pos) -> Option<Found> {
    let state = syntax.ppss(head);
    let comment = state.comment?;
    let newline = syntax.def().table.get('\n');
    let line = newline.class() == Class::CommentEnd
        && CommentStyle::of(newline.flags(), Flags::NONE) == comment.style;
    Some(Found {
        start: state.comment_or_string_start?,
        block: !line,
        end: None,
        closer: None,
    })
}

/// A bare prefix continues only if the next line has the same indentation and marker.
fn line_comment(
    line: &str,
    at: usize,
    start: usize,
    indent: usize,
    next_line: impl FnOnce() -> String,
) -> Option<Continuation> {
    if start != indent {
        return None;
    }
    let marker = marker_len(&line[start..]);
    let marker_end = start + marker;
    if marker == 0 || at < marker_end {
        return None;
    }
    let after = &line[marker_end..];
    let blanks = after.len() - after.trim_start_matches(BLANKS).len();
    let prefix = line[..marker_end + blanks].to_owned();
    if after.trim_end_matches(BLANKS).is_empty() {
        let next = next_line();
        let goes_on =
            next.get(..marker_end) == Some(&line[..marker_end]) && marker_len(&next[start..]) == marker;
        return Some(if goes_on {
            Continuation::Break {
                prefix: spaced(prefix),
                closer: None,
            }
        } else {
            Continuation::End { keep: start }
        });
    }
    Some(Continuation::Break { prefix, closer: None })
}

/// Count the `!` in `//!` so continuation lines keep the Rust doc marker.
fn marker_len(rest: &str) -> usize {
    let Some(first) = rest.chars().next() else {
        return 0;
    };
    let mut marker = rest.len() - rest.trim_start_matches(first).len();
    if marker >= 2 && rest[marker..].starts_with('!') {
        marker += 1;
    }
    marker
}

/// Align the star under the opener's first star, including for `/**`.
fn opener_prefix(line: &str, at: usize, start: usize) -> Option<(String, Option<usize>)> {
    if at <= start {
        return None;
    }
    // Stop at the cursor so `/*|*/` contributes only the opener.
    let mut opener = line[start..at]
        .chars()
        .take_while(|c| !c.is_alphanumeric() && !c.is_whitespace());
    let mut lead = String::new();
    for part in line[..start].split_inclusive('\t') {
        let visible = part.trim_end_matches('\t');
        let cells = unicode_segmentation::UnicodeSegmentation::graphemes(visible, true)
            .map(|g| usize::from(ned_text::cluster_cells(g)))
            .sum();
        lead.push_str(&" ".repeat(cells));
        if part.ends_with('\t') {
            lead.push('\t');
        }
    }
    Some(if opener.any(|c| c == '*') {
        let star = lead.len() + 1;
        (format!("{lead} * "), Some(star))
    } else {
        (lead, None)
    })
}

fn inner_prefix(line: &str, at: usize, indent: usize) -> Option<(String, Option<usize>)> {
    let stars = star_run(&line[indent..]);
    if stars == 0 {
        return (at >= indent).then(|| (line[..indent].to_owned(), None));
    }
    let star_end = indent + stars;
    if at < star_end {
        return None;
    }
    let after = &line[star_end..];
    let blanks = after.len() - after.trim_start_matches(BLANKS).len();
    Some((line[..star_end + blanks].to_owned(), Some(indent)))
}

/// The stars `rest` of a block comment's line starts with, `0` for none or the closer's (`*/`).
fn star_run(rest: &str) -> usize {
    let stars = rest.len() - rest.trim_start_matches('*').len();
    if rest[stars..].starts_with('/') { 0 } else { stars }
}

/// Returns the replacement range, text and cursor offset within that text.
pub(crate) fn plan_edit(
    text: &Text,
    head: Pos,
    plan: &Continuation,
    eol: &str,
) -> (Range<Pos>, String, usize) {
    let line = text.line_range(text.line_of(head));
    match plan {
        Continuation::End { keep } => (line.start + keep..line.end, String::new(), 0),
        Continuation::Break { prefix, closer } => {
            let rest = text.slice(head..line.end).to_string();
            let blanks = rest.len() - rest.trim_start_matches(BLANKS).len();
            let mut inserted = format!("{eol}{prefix}");
            let cursor = inserted.len();
            // Another cursor may already have moved the closer to its own line.
            if let Some(closer) = closer
                && blanks < rest.len()
            {
                inserted.push_str(eol);
                inserted.push_str(closer);
            }
            (head..head + blanks, inserted, cursor)
        }
    }
}

/// Keep selection order, including `None` for regions that the line break replaces.
pub(crate) fn continuations(
    ed: &mut Editor,
    buffer: BufferId,
    view: ViewId,
    which: Continue,
) -> Vec<Option<Continuation>> {
    let (Some(sels), Some(version)) = (
        ed.views.get(view).map(|v| v.sels.clone()),
        ed.buffers.get(buffer).map(|b| b.version()),
    ) else {
        return Vec::new();
    };
    with_syntax(ed, buffer, |syntax, state| {
        let root = state
            .filter(|state| state.is_fresh(version))
            .and_then(SyntaxState::tree)
            .map(SyntaxTree::root);
        sels.as_slice()
            .iter()
            .map(|sel| {
                active_region(&sels, sel)
                    .is_none()
                    .then(|| continuation(syntax, root, sel.head, which))
                    .flatten()
            })
            .collect()
    })
    .unwrap_or_default()
}

/// Return the number of leading indentation bytes copied from the original
/// line, and whether this break actually moved a closer to a second line.
pub(crate) fn continue_comment(
    s: &mut SelCx<'_, '_>,
    plan: &Continuation,
    eol: &str,
) -> Result<Option<(usize, bool)>, CmdError> {
    let text = sel_text(s);
    let (range, inserted, cursor) = plan_edit(&text, s.selection().head, plan, eol);
    let at = range.start;
    let copied = matches!(plan, Continuation::Break { .. }).then(|| {
        (
            indentation(&text, text.line_of(at)).len(),
            cursor < inserted.len(),
        )
    });
    drop(text);
    s.replace(range, &inserted).map_err(edit_error)?;
    s.set_head(at + cursor);
    Ok(copied)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    reg.command(
        CommandDef::anywhere(
            "edit.toggle_line_comment",
            "Comment or uncomment the current or selected lines, keeping each cursor on its line. \
             Toggle shared lines only once.",
            Handler::Sync(toggle_line_comment),
        )
        .with_flags(CmdFlags::REQUIRES_WRITABLE | CmdFlags::KEEP_SELECTION)
        .on_text(),
    )?;
    reg.command(
        CommandDef::anywhere(
            "edit.comment_line",
            "Comment or uncomment each selection's lines or N lines from each other cursor, then advance \
             when possible. A negative count works backward at cursors without a selection. \
             Toggle shared lines only once.",
            Handler::Sync(comment_line),
        )
        .with_flags(CmdFlags::REQUIRES_WRITABLE)
        .on_text(),
    )?;
    reg.command(
        CommandDef::anywhere(
            "edit.comment_dwim",
            "Comment or uncomment selected lines once. On other lines, move each cursor to the existing \
             comment or add one.",
            Handler::Sync(comment_dwim),
        )
        .with_flags(CmdFlags::REQUIRES_WRITABLE)
        .on_text(),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use ned_lang::syntax::lang::builtin;
    use ned_text::Text;

    use super::*;

    fn parse(lang: &str, source: &str) -> tree_sitter::Tree {
        let language = ned_lang::grammar::builtin::language(lang).expect("the grammar");
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&language).expect("a grammar of this version");
        parser.parse(source, None).expect("a tree")
    }

    // The C grammar supplies the same /* */ and // nodes without a downloaded grammar.
    fn toggle_in_pack(name: &str, source: &str, line: u32) -> String {
        let files = ned_lang::pack::builtin()
            .iter()
            .find(|p| p.name() == name)
            .unwrap()
            .files();
        let def = ned_lang::Pack::parse(ned_base::LanguageId(0), &files)
            .unwrap()
            .def;
        let text = Text::from(source);
        let (overrides, cache) = (Overrides::new(), PpssCache::new());
        let syntax = Syntax::new(&text, &def.syntax.syntax, &overrides, &cache);
        let tree = parse("c", source);
        let layer = Embedded {
            host: builtin("markdown").unwrap().comment.as_ref().unwrap(),
            def: &def,
            root: tree.root_node(),
        };
        let plan = layer.toggle(&syntax, def.syntax.comment.as_ref().unwrap(), line, line, 4);
        let mut after = source.to_owned();
        for edit in plan.edits.into_iter().rev() {
            after.replace_range(edit.range, &edit.text);
        }
        after
    }

    #[test]
    fn literal_opener_cannot_remove_a_later_closer() {
        let source = "const text = `\n/* literal\n`;\n/* keep */\n";
        let after = toggle_in_pack("javascript", source, 1);
        assert_eq!(after, "const text = `\n<!-- /* literal -->\n`;\n/* keep */\n");
        assert_eq!(toggle_in_pack("javascript", &after, 1), source);
    }

    #[test]
    fn css_toggles_without_nesting_block_comments() {
        for (source, expected) in [
            ("color: red;", "/* color: red; */"),
            (
                "/* fallback */ color: red;",
                "<!-- /* fallback */ color: red; -->",
            ),
        ] {
            let after = toggle_in_pack("css", source, 0);
            assert_eq!(after, expected);
            assert_eq!(toggle_in_pack("css", &after, 0), source);
        }
    }

    fn continued(lang: &str, source: &str, which: Continue) -> Option<String> {
        let head = source.find('|').expect("a cursor");
        let plain = source.replacen('|', "", 1);
        let text = Text::from(plain.as_str());
        let (overrides, cache) = (Overrides::new(), PpssCache::new());
        let def = builtin(lang).expect("the language's syntax");
        let syntax = Syntax::new(&text, &def.syntax, &overrides, &cache);
        let tree = parse(lang, &plain);
        let plan = continuation(&syntax, Some(tree.root_node()), head, which)?;
        let (range, inserted, cursor) = plan_edit(&text, head, &plan, "\n");
        let mut after = plain;
        after.replace_range(range.clone(), &inserted);
        after.insert(range.start + cursor, '|');
        Some(after)
    }

    #[test]
    fn comments_continue() {
        use Continue::{All, Block, Off};

        for (lang, mode, source, expected) in [
            (
                "c",
                Block,
                "/*|\nint main() {}\n",
                Some("/*\n * |\nint main() {}\n"),
            ),
            (
                "c",
                Block,
                "int x; /* a|\n */\n",
                Some("int x; /* a\n        * |\n */\n"),
            ),
            ("c", Block, "\t/* a|\n */\n", Some("\t/* a\n\t * |\n */\n")),
            ("c", Block, "/|*\n", None),
            (
                "c",
                Block,
                "/*\n * one| two\n */\n",
                Some("/*\n * one\n * |two\n */\n"),
            ),
            ("c", Block, "    /*|*/\n", Some("    /*\n     * |\n     */\n")),
            ("c", All, "/* a */|\n", None),
            ("c", All, "char *s = \"/* no|\";\n", None),
            ("lua", All, "s = [[\n-- no|\n]]\n", None),
            ("c", Block, "/*\n * a\n * |\n", Some("/*\n * a\n |\n")),
            (
                "c",
                Block,
                "/**\n * Summary.\n *|\n * @param x foo\n */\n",
                Some("/**\n * Summary.\n *\n * |\n * @param x foo\n */\n"),
            ),
            (
                "rust",
                All,
                "/// Summary.\n///|\n/// More.\nfn f() {}\n",
                Some("/// Summary.\n///\n/// |\n/// More.\nfn f() {}\n"),
            ),
            ("c", Block, "/*\n * a\n *|/\n", None),
            ("lua", Block, "--[[ a ]|]\n", None),
            ("c", Block, "// a|\n", None),
            ("c", All, "// a| b\n", Some("// a\n// |b\n")),
            ("c", All, "int x; // a|\n", None),
            ("python", All, "# a|\n", Some("# a\n# |\n")),
            ("bash", All, "  ## a|\n", Some("  ## a\n  ## |\n")),
            ("bash", All, "#!/bin/sh|\n", None),
            ("lua", Block, "--[[\nfoo|\n]]\n", Some("--[[\nfoo\n|\n]]\n")),
            ("lua", Block, "--[[|]]\n", Some("--[[\n|\n]]\n")),
            ("c", Off, "/*|\n", None),
        ] {
            assert_eq!(
                continued(lang, source, mode).as_deref(),
                expected,
                "{lang} {mode:?} {source:?}"
            );
        }
    }
}
