// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::path::PathBuf;

use ned_base::{BufferId, Pos};
use ned_core::buffer::{BufferFlags, BufferKind, BufferSpec};
use ned_core::command::Args;
use ned_core::edit::open_tx::{Caps, Origin};
use ned_core::section::section_at;
use ned_core::value::Value;
use ned_core::{CmdError, CmdResult, Cx, Editor, Invocation};
use ned_text::{HistoryPolicy, Selection, Text};

use super::jump::point_of;
use crate::sections::{self, Change, SectionData, What};

/// Shared with ned-edit's help pages.
const HELP_BUFFER: &str = "Help";

const HELP_KIND: &str = "help";

pub(super) fn value_text(value: &Value) -> String {
    match value {
        Value::Nil => "nil".to_owned(),
        Value::Bool(b) => if *b { "t" } else { "nil" }.to_owned(),
        Value::Int(n) => n.to_string(),
        Value::Num(n) => n.to_string(),
        Value::Str(s) => s.to_string(),
        Value::List(items) => {
            let items: Vec<String> = items.iter().map(value_text).collect();
            format!("({})", items.join(" "))
        }
        Value::Map(_) | Value::Handle(_) | Value::Script(_) => "#<object>".to_owned(),
    }
}

fn change_name(change: Change) -> &'static str {
    match change {
        Change::Untracked => "untracked",
        Change::Unstaged => "unstaged",
        Change::Staged => "staged",
    }
}

fn stands_for(what: &What) -> String {
    match what {
        What::List(change) => format!("the list of {} changes", change_name(*change)),
        What::Untracked(path) => format!("the untracked file {path}"),
        What::File { change, .. } => format!("a file of the {} changes", change_name(*change)),
        What::Hunk { change, .. } => format!("a hunk of the {} changes", change_name(*change)),
        What::Stash(name) => format!("the stash {name}"),
        What::Commit(rev) => format!("the commit {rev}"),
        What::Error => "git's last error".to_owned(),
    }
}

fn describe(ed: &Editor, b: BufferId, at: Pos) -> Option<String> {
    let buffer = ed.buffers.get(b)?;
    let (key, section) = section_at(ed, b, at)?;
    let range = buffer.items.range(key)?;
    let text = buffer.text();
    let (first, last) = (
        text.line_of(range.start) + 1,
        text.line_of(range.end.saturating_sub(1)) + 1,
    );
    let value = value_text(&section.value);
    let mut out = format!(
        "#<git-{}-section {value} [{}-{}]>\n\n",
        section.ty, range.start, range.end
    );
    out.push_str(&format!("  type:     {}\n", section.ty));
    out.push_str(&format!("  value:    {value}\n"));
    out.push_str(&format!("  lines:    {first}-{last}\n"));
    out.push_str(&format!("  children: {}\n", section.children.len()));
    out.push_str(&format!(
        "  hidden:   {}\n",
        if section.hidden { "yes" } else { "no" }
    ));
    if let Some(what) = buffer
        .items
        .get(key)
        .and_then(|item| SectionData::of(ed, b, item))
    {
        out.push_str(&format!("  stands for: {}\n", stands_for(&what.what)));
    }
    Some(out)
}

fn help_buffer(cx: &mut Cx<'_>, dir: PathBuf, text: &str) -> Result<BufferId, CmdError> {
    let Some(help) = cx.editor().singleton(HELP_KIND) else {
        let spec = BufferSpec {
            history: HistoryPolicy::None,
            ..BufferSpec::new(HELP_BUFFER, BufferKind::Special)
                .tool(HELP_KIND)
                .in_dir(dir)
                .with_text(Text::from(text))
                .with_flags(BufferFlags::READ_ONLY)
        };
        return Ok(cx.editor().create_singleton(spec));
    };
    cx.editor().flush(help);
    let len = cx.editor().buffers.get(help).map_or(0, |b| b.text().len());
    {
        let mut tx = cx
            .edit_with(help, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
            .map_err(|e| CmdError::user(e.to_string()))?;
        tx.delete(0..len).map_err(|e| CmdError::user(e.to_string()))?;
        tx.insert(0, text).map_err(|e| CmdError::user(e.to_string()))?;
    }
    cx.editor().flush(help);
    Ok(help)
}

pub(super) fn describe_section(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    let (b, at) = point_of(ed, inv).ok_or_else(|| CmdError::user("No buffer"))?;
    let text = describe(ed, b, at).ok_or_else(|| CmdError::user("No section at point"))?;
    let dir = ed
        .buffers
        .get(b)
        .map(|buffer| buffer.dir.clone())
        .unwrap_or_default();
    let help = help_buffer(cx, dir, &text)?;
    let view = sections::show_other(cx, help, false)?;
    if let Some(view) = cx.editor().views.get_mut(view) {
        let primary = view.sels.primary_index();
        view.sels.set(primary, Selection::at(0));
    }
    Ok(())
}
