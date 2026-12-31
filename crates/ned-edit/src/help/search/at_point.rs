// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Show help for the name at point, falling back to diagnostics.

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, ViewId};
use ned_core::AsyncCx;
use ned_core::command::{Args, CmdError, CmdResult, Invocation};
use ned_core::diagnostics::DiagSnapshot;
use ned_core::diagnostics::map::current;
use ned_core::editor::Editor;
use ned_core::help::{HelpKind, HelpTarget};
use ned_core::keymap::Key;
use ned_core::keymap::map::{self, Predicate};
use ned_core::keymap::resolve::{self, KeyCtx, LookupOpts, Outcome, Via};
use ned_core::registry::{RegisterError, Registrar};
use ned_display::parse_keys;

use super::{lua_api, page};

/// Limit bytes scanned on a line. A minified file can have megabyte-long lines.
const REACH: usize = 256;

/// Bound the backward scan for a bare TOML key's table header, in lines.
const TABLE_REACH: u32 = 2000;

/// The `actions:symbol` map offers `help.at_point` only when this predicate finds help at point.
pub(crate) const LOCAL_HELP: &str = "help.local_help";

/// The final flag tells whether the slice includes the line start, needed to pair quotes.
fn around_point(ed: &Editor, view: ViewId) -> Option<(String, usize, BufferId, u32, bool)> {
    let v = ed.views.get(view)?;
    let text = ed.buffers.get(v.buffer)?.text();
    let head = text.floor_char_boundary(v.sels.primary().head.min(text.len()));
    let line_no = text.line_of(head);
    let line = text.line_range(line_no);
    let head = head.min(line.end);
    let from = text.floor_char_boundary(head.saturating_sub(REACH).max(line.start));
    let to = text.floor_char_boundary((head + REACH).min(line.end));
    Some((
        text.slice(from..to).to_cow().into_owned(),
        head - from,
        v.buffer,
        line_no,
        from == line.start,
    ))
}

fn run_at(line: &str, at: usize, part: impl Fn(char) -> bool) -> &str {
    let start = line[..at]
        .char_indices()
        .rev()
        .find(|(_, c)| !part(*c))
        .map_or(0, |(i, c)| i + c.len_utf8());
    let end = line[at..].find(|c: char| !part(c)).map_or(line.len(), |i| at + i);
    &line[start..end]
}

fn quoted_at(line: &str, at: usize) -> Option<&str> {
    let quotes: Vec<usize> = line
        .match_indices('"')
        .map(|(i, _)| i)
        .filter(|&i| {
            line[..i]
                .bytes()
                .rev()
                .take_while(|&c| c == b'\\')
                .count()
                .is_multiple_of(2)
        })
        .collect();
    quotes
        .as_chunks::<2>()
        .0
        .iter()
        .find(|&&[open, close]| open < at && at <= close)
        .map(|&[open, close]| &line[open + 1..close])
}

const MODIFIERS: [&str; 6] = ["C-", "M-", "s-", "S-", "H-", "A-"];

fn keyish(text: &str) -> bool {
    text.split(' ')
        .any(|key| key.starts_with('<') || (key.len() > 2 && MODIFIERS.iter().any(|m| key.starts_with(m))))
}

fn bound_in(ed: &Editor, view: ViewId, keys: &[Key]) -> bool {
    let lookup = resolve::lookup_in(ed, view, keys, LookupOpts::default());
    let by_key = lookup.source.is_some_and(|source| source.found.via == Via::Key);
    by_key && matches!(lookup.outcome, Outcome::Command(_) | Outcome::Prefix)
}

/// Plain words also parse as keys. Require an explicit binding for a quoted word like `hello`.
fn names_keys(ed: &Editor, view: ViewId, text: &str, quoted: bool) -> bool {
    let Ok(keys) = parse_keys(text) else {
        return false;
    };
    let spaced = text.contains(' ') && keys.keys().len() > 1;
    keyish(text) || (quoted && (spaced || bound_in(ed, view, keys.keys())))
}

fn named(ed: &Editor, view: ViewId, word: &str, quoted: bool) -> Option<HelpTarget> {
    let word = word.trim_matches('.');
    if word.is_empty() {
        return None;
    }
    let registered = |name: &str| {
        let reg = &ed.reg;
        reg.commands.id(name).is_some()
            || reg.options.id(name).is_some()
            || reg.faces.id(name).is_some()
            || reg.modes.id(name).is_some()
            || lua_api::function(name).is_some()
    };
    let everything = |name: &str| HelpTarget::new(HelpKind::Symbol, name);
    if registered(word) {
        return Some(everything(word));
    }
    for prefix in ["ned.opt.", "ned.cmd.", "ned.option."] {
        if let Some(name) = word.strip_prefix(prefix).filter(|name| registered(name)) {
            return Some(everything(name));
        }
    }
    names_keys(ed, view, word, quoted).then(|| HelpTarget::new(HelpKind::Key, word))
}

fn toml_table(ed: &Editor, buffer: BufferId, line_no: u32) -> Option<String> {
    let text = ed.buffers.get(buffer)?.text();
    (line_no.saturating_sub(TABLE_REACH)..line_no)
        .rev()
        .find_map(|n| {
            let line = text.slice(text.line_range(n)).to_cow().into_owned();
            let header = line
                .trim()
                .strip_prefix('[')?
                .strip_suffix(']')?
                .trim_matches(['[', ']']);
            Some(header.trim().trim_matches('"').to_owned())
        })
}

pub(crate) fn name_at(ed: &Editor, view: ViewId) -> Option<HelpTarget> {
    let (line, at, buffer, line_no, from_start) = around_point(ed, view)?;
    if from_start && let Some(found) = quoted_at(&line, at).and_then(|q| named(ed, view, q, true)) {
        return Some(found);
    }
    let word = run_at(&line, at, |c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.'));
    if let Some(found) = named(ed, view, word, false) {
        return Some(found);
    }
    let toml = ed
        .buffers
        .get(buffer)
        .is_some_and(|b| b.name().ends_with(".toml"));
    if toml && !word.is_empty() {
        let table = toml_table(ed, buffer, line_no)?;
        return named(ed, view, &format!("{table}.{word}"), false);
    }
    None
}

fn local_help(diagnostics: &DiagSnapshot, buffer: BufferId, at: usize) -> Option<String> {
    let lines: Vec<String> = diagnostics
        .of(buffer)
        .iter()
        .filter(|d| d.range.contains(&at) || (d.range.is_empty() && d.range.start == at))
        .map(|d| format!("{} [{}]", d.message, d.source))
        .collect();
    (!lines.is_empty()).then(|| lines.join("\n"))
}

fn diagnostics_at(ed: &Editor, diagnostics: &DiagSnapshot, view: ViewId) -> Option<String> {
    let v = ed.views.get(view)?;
    local_help(diagnostics, v.buffer, v.sels.primary().head)
}

fn has_local_help(key: &KeyCtx<'_>) -> bool {
    let ed = key.editor();
    key.view().is_some_and(|view| {
        name_at(ed, view).is_some() || diagnostics_at(ed, &ed.diagnostics.snapshot(), view).is_some()
    })
}

pub(crate) fn at_point(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let view = inv.view;
        if let Some(target) = core.read(|r| name_at(r.editor(), view))? {
            return page::show_target(&core, view, target).await;
        }
        core.update(|cx| {
            let ed = cx.editor();
            let diagnostics = current(ed);
            let help =
                diagnostics_at(ed, &diagnostics, view).ok_or_else(|| CmdError::user("No help at point"))?;
            ed.message(help);
            Ok(())
        })?
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    map::define_predicate(reg, LOCAL_HELP, Predicate::Key(has_local_help))
}
