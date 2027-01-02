// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Tab stops count from the line start even when the region starts mid-line.

use std::ops::Range;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{CancelToken, Pos, Version};
use ned_core::command::{
    ArgSpec, ArgValue, Args, CmdError, CmdFlags, CmdResult, CommandDef, Handler, Initial, Invocation,
};
use ned_core::cx::AsyncCx;
use ned_core::edit::prepared::try_prepare_on_pool;
use ned_core::editor::Editor;
use ned_core::option::{TAB_WIDTH, opt};
use ned_core::prompt::{self, Asker};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::select::{ops, rect};
use ned_search::regex::{CaseMode, Context, Matcher, Pattern};
use ned_text::{ChangeSet, SelectionSet, Text};

use crate::insert::check_padding;
use crate::isearch::regex_syntax;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Way {
    Tabify,
    Untabify,
}

pub(crate) fn region_plan(
    ed: &mut Editor,
    inv: &Invocation,
) -> Result<(SelectionSet, Version, u32), CmdError> {
    let sels = ops::checked_rectangles(ed, inv)?.clone();
    let b = ed
        .buffers
        .get(inv.buffer)
        .ok_or_else(|| CmdError::user(ned_core::view::WINDOW_CLOSED))?;
    let tab = opt(ed, TAB_WIDTH, inv.buffer, inv.view).max(1);
    Ok((sels, b.version(), tab))
}

/// Yield disjoint ranges in order. Check cancellation even on rows too short to select.
pub(crate) fn regions_or_buffer<'a>(
    sels: &SelectionSet,
    text: &'a Text,
    tab: u32,
    cancel: &'a CancelToken,
) -> impl Iterator<Item = Range<Pos>> + 'a {
    let regions = sels.as_slice().iter().filter_map(|s| ops::active_region(sels, s));
    let rows = move |block| rect::pieces(text, block, tab).map(|piece| piece.range);
    let (ranges, block) = if sels.rect && sels.region.is_active() {
        let mut blocks = regions
            .map(|range| rect::Rect::of(text, range.start, range.end, tab))
            .filter(|r| r.left != r.right);
        if sels.len() == 1 {
            (Vec::new(), blocks.next())
        } else {
            // Disjoint pairs of corners can still cover the same columns on a shared row.
            let ranges = blocks
                .flat_map(rows)
                .take_while(|_| !cancel.is_cancelled())
                .filter(|row| !row.is_empty())
                .collect();
            (ranges, None)
        }
    } else {
        let mut ranges: Vec<_> = regions.collect();
        if ranges.is_empty() {
            ranges.push(0..text.len());
        }
        (ranges, None)
    };
    crate::delete::merged_ranges(ranges)
        .into_iter()
        .chain(block.into_iter().flat_map(rows))
        .take_while(move |_| !cancel.is_cancelled())
        .filter(|row| !row.is_empty())
}

fn advance(c: char, col: u32, tab: u32) -> u32 {
    match c {
        '\t' => col + (tab - col % tab),
        _ => col + 1,
    }
}

/// Match layout's display columns so wide characters count twice.
fn column_at(text: &Text, line_start: Pos, at: Pos, tab: u32) -> u32 {
    text.display_column_from(line_start, 0, at, tab, usize::MAX, |_, _| {})
}

fn conversion(
    text: &Text,
    ranges: impl IntoIterator<Item = Range<Pos>>,
    tab: u32,
    way: Way,
    cancel: &CancelToken,
) -> Result<ChangeSet, CmdError> {
    let mut changes = ChangeSet::builder(text.len());
    for range in ranges {
        let (first, last) = ops::region_lines(text, &range);
        for line in first..=last {
            cancel.check()?;
            let lr = text.line_range(line);
            let body = text.slice(lr.clone()).to_cow();
            match way {
                Way::Untabify => untabify_line(text, &body, lr.start, &range, tab, &mut changes),
                Way::Tabify => tabify_line(text, &body, lr.start, &range, tab, &mut changes),
            }
        }
    }
    cancel.check()?;
    Ok(changes.build())
}

fn untabify_line(
    text: &Text,
    body: &str,
    start: Pos,
    range: &Range<Pos>,
    tab: u32,
    out: &mut ned_text::ChangeSetBuilder,
) {
    let (mut from, mut col) = (start, 0);
    for (i, _) in body.match_indices('\t') {
        let at = start + i;
        // The columns from the last tab on, so the line is walked once.
        let before = text.display_column_from(from, col, at, tab, usize::MAX, |_, _| {});
        let next = advance('\t', before, tab);
        if at >= range.start && at < range.end {
            let spaces = usize::try_from(next - before).unwrap_or(0);
            out.replace(at..at + 1, &" ".repeat(spaces));
        }
        (from, col) = (at + 1, next);
    }
}

/// Only runs matching `" [ \t]+"` that reach a tab stop qualify.
fn tabify_line(
    text: &Text,
    body: &str,
    start: Pos,
    range: &Range<Pos>,
    tab: u32,
    out: &mut ned_text::ChangeSetBuilder,
) {
    let b = body.as_bytes();
    let blank = |i: usize| matches!(b[i], b' ' | b'\t');
    let to = range.end.saturating_sub(start).min(b.len());
    let (mut from, mut col) = (start, 0);
    let mut i = range.start.saturating_sub(start);
    while i + 1 < to {
        if b[i] != b' ' || !blank(i + 1) {
            i += 1;
            continue;
        }
        let end = (i + 1..to).find(|&j| !blank(j)).unwrap_or(to);
        // The columns from the last run on, so the line is walked once.
        let first = text.display_column_from(from, col, start + i, tab, usize::MAX, |_, _| {});
        let last = body[i..end].chars().fold(first, |col, c| advance(c, col, tab));
        if first / tab != last / tab {
            let tabs = usize::try_from(last / tab - first / tab).unwrap_or(0);
            let spaces = usize::try_from(last % tab).unwrap_or(0);
            out.replace(
                start + i..start + end,
                &format!("{}{}", "\t".repeat(tabs), " ".repeat(spaces)),
            );
        }
        (from, col, i) = (start + end, last, end);
    }
}

async fn convert(core: AsyncCx, inv: Invocation, way: Way) -> CmdResult {
    let (sels, version, tab) = core.update(|cx| region_plan(cx.editor(), &inv))??;
    let build = move |text: &Text, cancel: &CancelToken| {
        let ranges = regions_or_buffer(&sels, text, tab, cancel);
        conversion(text, ranges, tab, way, cancel)
    };
    let prepared = try_prepare_on_pool(&core, inv.buffer, version, build, &inv.cancel).await?;
    if prepared.changes.is_empty() {
        return Ok(());
    }
    core.update(|cx| {
        crate::stale::check_view(cx.editor(), &inv)?;
        crate::stale::apply_user_change(cx, inv.buffer, prepared, || {
            CmdError::user("The buffer changed meanwhile; nothing was converted")
        })
    })?
}

fn tabify(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(convert(core, inv, Way::Tabify))
}

fn untabify(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(convert(core, inv, Way::Untabify))
}

/// Find preceding blanks separately to preserve alternatives and numbered backreferences.
fn alignment(
    text: &Text,
    region: &Range<Pos>,
    matcher: &Matcher,
    tab: u32,
    cancel: &CancelToken,
) -> Result<ChangeSet, CmdError> {
    let (first, last) = ops::region_lines(text, region);
    let mut found = Vec::new();
    for line in first..=last {
        cancel.check()?;
        let lr = text.line_range(line);
        let body = text.slice(lr.clone()).to_cow();
        let Some(hit) = matcher
            .find_at(body.as_bytes(), 0)
            .map_err(|e| CmdError::user(e.to_string()))?
        else {
            continue;
        };
        let blanks = body[..hit.start].trim_end_matches([' ', '\t']).len()..hit.start;
        let col = column_at(text, lr.start, lr.start + blanks.start, tab);
        found.push((lr.start + blanks.start..lr.start + blanks.end, col));
    }
    let widest = found.iter().map(|&(_, col)| col).max().unwrap_or(0);
    let spaces = |col: u32| ((widest - col) as usize).saturating_add(1);
    check_padding(found.iter().map(|&(_, col)| spaces(col)))?;
    let mut changes = ChangeSet::builder(text.len());
    for (range, col) in found {
        cancel.check()?;
        changes.replace(range, &" ".repeat(spaces(col)));
    }
    Ok(changes.build())
}

async fn align(core: AsyncCx, inv: Invocation) -> CmdResult {
    // The region from the mark, active or not.
    let (regions, version) = core
        .update(|cx| {
            let ed = cx.editor();
            ed.flush(inv.buffer);
            let v = ed.views.get(inv.view).filter(|v| v.buffer == inv.buffer)?;
            // Expand an empty mark to its line only when no cursor selected text.
            let has_text = ops::nonempty_region(&v.sels).is_some();
            let ranges: Vec<_> = v
                .sels
                .as_slice()
                .iter()
                .filter_map(|s| s.range())
                .filter(|r| !has_text || !r.is_empty())
                .collect();
            let version = ed.buffers.get(inv.buffer)?.version();
            (!ranges.is_empty()).then_some((ranges, version))
        })?
        .ok_or_else(|| CmdError::user(ops::NO_MARK))?;
    let spec = ArgSpec::Text {
        prompt: Arc::from("Align regexp: "),
        history: Some(Arc::from("align-regexp")),
        initial: Initial::Empty,
    };
    let typed = match prompt::ask(&core, Asker::of(&inv), &spec, None).await? {
        ArgValue::Text(text) => text,
        _ => return Err(CmdError::user("No regexp was read")),
    };
    let (matcher, tab) = core.update(|cx| {
        let ed = cx.editor();
        ed.flush(inv.buffer);
        crate::stale::check_view(ed, &inv)?;
        let syntax = regex_syntax(ed, inv.buffer, inv.view);
        let matcher = Pattern::compile(&typed, syntax, CaseMode::Smart, Context::Buffer)
            .and_then(|p| p.matcher())
            .map_err(|e| CmdError::user(e.to_string()))?;
        let tab = opt(ed, TAB_WIDTH, inv.buffer, inv.view).max(1);
        Ok::<_, CmdError>((matcher, tab))
    })??;
    let build = move |text: &Text, cancel: &CancelToken| {
        let spans = regions
            .iter()
            .map(|r| {
                let (first, last) = ops::region_lines(text, r);
                crate::lines::span(text, &(first..last + 1))
            })
            .collect();
        let mut changes = ChangeSet::builder(text.len());
        for group in crate::delete::merged_ranges(spans) {
            for edit in alignment(text, &group, &matcher, tab, cancel)?.edits() {
                changes.replace_shared(edit.at.clone(), &edit.text);
            }
        }
        Ok(changes.build())
    };
    let prepared = try_prepare_on_pool(&core, inv.buffer, version, build, &inv.cancel).await?;
    if prepared.changes.is_empty() {
        return Ok(());
    }
    core.update(|cx| {
        crate::stale::check_view(cx.editor(), &inv)?;
        crate::stale::apply_user_change(cx, inv.buffer, prepared, || {
            CmdError::user("The buffer changed meanwhile; nothing was aligned")
        })?;
        ops::deactivate(cx.editor(), inv.view);
        Ok::<_, CmdError>(())
    })?
}

fn align_regexp(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(align(core, inv))
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.command(
        CommandDef::anywhere(
            "edit.tabify",
            "Replace blanks that cross tab stops with tabs in the active regions, or in the whole buffer if none are active.",
            Handler::Async(tabify),
        )
        .with_flags(CmdFlags::REQUIRES_WRITABLE)
        .on_text(),
    )?;
    reg.command(
        CommandDef::anywhere(
            "edit.untabify",
            "Expand tabs to spaces in the active regions, or in the whole buffer if none are active.",
            Handler::Async(untabify),
        )
        .with_flags(CmdFlags::REQUIRES_WRITABLE)
        .on_text(),
    )?;
    reg.command(
        CommandDef::anywhere(
            "edit.align_regexp",
            "Align the first regexp match on each marked line. Inactive marks count. Empty marks count only when no mark spans text.",
            Handler::Async(align_regexp),
        )
        .with_flags(CmdFlags::REQUIRES_WRITABLE)
        .on_text(),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ned_search::regex::Syntax;

    fn converted(text: &str, range: Range<Pos>, way: Way) -> String {
        let mut t = Text::from(text);
        let changes = conversion(&t, std::iter::once(range), 4, way, &CancelToken::never()).unwrap();
        changes.apply(&mut t);
        t.slice(0..t.len()).to_string()
    }

    #[test]
    fn a_rectangle_excludes_later_tabs_even_when_it_has_no_width() {
        let text = Text::from("aa\tX\nbb\tY\ncc\tZ");
        let mut sels = SelectionSet::new(11);
        sels.update(|_, s| s.mark = Some(0));
        sels.set_region(ned_text::RegionState::Active);
        sels.set_rect(true);
        let cancel = CancelToken::detached();
        assert!(regions_or_buffer(&sels, &text, 4, &cancel).eq([0..1, 5..6, 10..11]));
        {
            let mut rows = regions_or_buffer(&sels, &text, 4, &cancel);
            assert_eq!(rows.next(), Some(0..1));
            cancel.cancel();
            assert_eq!(rows.next(), None);
        }
        sels.update(|_, s| s.head = 10);
        assert_eq!(
            regions_or_buffer(&sels, &text, 4, &CancelToken::never()).next(),
            None
        );
    }

    #[test]
    fn tab_stops_follow_the_line_even_inside_a_region() {
        use Way::{Tabify, Untabify};

        let tabs = "\tab\tc\n  \td\n";
        let runs = "      ab  c\n  x\n\ty\nabc  d\n  \ty\nab cd  e   f\n\t  z\n a\n\t \t q\n日 本  x\n";
        for (way, text, range, expected) in [
            (Untabify, tabs, 0..tabs.len(), "    ab  c\n    d\n"),
            (
                Tabify,
                runs,
                0..runs.len(),
                "\t  ab  c\n  x\n\ty\nabc\t d\n\ty\nab cd  e   f\n\t  z\n a\n\t\t q\n日 本  x\n",
            ),
            (Untabify, "\ta\n\tb\n\tc\n", 3..6, "\ta\n    b\n\tc\n"),
            (Tabify, "    a\n    b\n", 6..11, "    a\n\tb\n"),
            (
                Tabify,
                "    a\n    b   c\n    d\n",
                7..13,
                "    a\n \tb   c\n    d\n",
            ),
            (Untabify, "日\tx\n", 0..6, "日  x\n"),
            (Untabify, "a日\tb\tc\n", 0..9, "a日 b   c\n"),
        ] {
            let got = converted(text, range.clone(), way);
            assert_eq!(got, expected, "{way:?} {text:?} {range:?}");
        }
    }

    #[test]
    fn alignment_stops_before_building_excessive_padding() {
        let source = format!("{}{}=", "=\n".repeat(8192), "x".repeat(8192));
        let text = Text::from(source.as_str());
        let matcher = Pattern::compile("=", Syntax::Python, CaseMode::Smart, Context::Buffer)
            .unwrap()
            .matcher()
            .unwrap();
        let cancel = CancelToken::detached();
        let align = || alignment(&text, &(0..text.len()), &matcher, 4, &cancel);
        assert!(matches!(align(), Err(CmdError::User(_))));
        cancel.cancel();
        assert!(matches!(align(), Err(CmdError::Cancelled)));
    }

    #[test]
    fn a_match_error_on_a_later_line_stops_the_whole_alignment() {
        // The first line matches. The second exhausts the backtracking limit.
        let source = format!("lhs=ok\n{}b\n", "a".repeat(40));
        let text = Text::from(source.as_str());
        let matcher = Pattern::compile(
            r"=|^((?:aa|a)+)\1$",
            Syntax::Python,
            CaseMode::Smart,
            Context::Buffer,
        )
        .unwrap()
        .matcher()
        .unwrap();
        let result = alignment(&text, &(0..text.len()), &matcher, 4, &CancelToken::never());
        assert!(matches!(result, Err(CmdError::User(_))));
    }

    #[test]
    fn alignment_preserves_alternatives_and_group_numbers() {
        for (syntax, source) in [(Syntax::Python, r"x|(y)\1"), (Syntax::Emacs, r"x\|\(y\)\1")] {
            let mut text = Text::from("a x\nlong yy\n");
            let matcher = Pattern::compile(source, syntax, CaseMode::Smart, Context::Buffer)
                .unwrap()
                .matcher()
                .unwrap();
            alignment(&text, &(0..text.len()), &matcher, 4, &CancelToken::never())
                .unwrap()
                .apply(&mut text);
            assert_eq!(text.slice(0..text.len()).to_string(), "a    x\nlong yy\n");
        }
    }
}
