// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::ops::RangeInclusive;
use std::sync::Arc;

use ned_base::{BufferId, ItemKey, Pos};

use super::align::{self, Reader, RowAlign};
use super::behavior_of;
use super::grammar::{self, goto_item, navigable};
use super::header::{Count, Noun};
use super::index::{FileRef, Item, ListBehavior, Target};
use crate::command::StaticPlace;
use crate::command::args::Args;
use crate::command::def::{CmdError, CmdResult, CommandDef, Handler};
use crate::command::invocation::Invocation;
use crate::cx::Cx;
use crate::editor::Editor;
use crate::registry::{RegisterError, Registrar};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListFile {
    pub name: Arc<str>,
    pub first: ItemKey,
    pub start: Pos,
    /// Where its last row's line ends, its line break left out.
    pub end: Pos,
    pub matches: usize,
}

impl ListFile {
    pub fn count(&self) -> String {
        Count::new(self.matches, Noun::MATCH).to_string()
    }
}

fn file_of<'i>(behavior: Option<&dyn ListBehavior>, item: &'i Item) -> Option<&'i FileRef> {
    match &item.target {
        Some(Target::Location { file, .. }) if navigable(behavior, item) => Some(file),
        _ => None,
    }
}

pub fn has_files(ed: &Editor, b: BufferId) -> bool {
    let Some(buffer) = ed.buffers.get(b).filter(|buffer| align::draws(buffer)) else {
        return false;
    };
    let behavior = behavior_of(ed, b);
    buffer
        .items
        .iter()
        .any(|(_, _, item)| file_of(behavior.as_deref(), item).is_some())
}

/// Separate runs of the same file count separately, matching the displayed headers.
pub fn files(ed: &Editor, b: BufferId) -> Vec<ListFile> {
    let Some(buffer) = ed.buffers.get(b) else {
        return Vec::new();
    };
    let Some(shape) = buffer.ext.get::<RowAlign>().map(RowAlign::shape) else {
        return Vec::new();
    };
    let reader = Reader::new(buffer, shape);
    let text = buffer.text();
    let behavior = behavior_of(ed, b);
    let mut files: Vec<(&FileRef, ListFile)> = Vec::new();
    for (key, range, item) in buffer.items.iter() {
        let Some(file) = file_of(behavior.as_deref(), item) else {
            continue;
        };
        let line = text.line_of(range.start);
        let end = text.line_range(line).end;
        match files.last_mut() {
            Some((last, listed)) if *last == file => {
                listed.matches += 1;
                listed.end = end;
            }
            _ => {
                let name = match (reader.row(line).as_ref().and_then(align::Row::file), file) {
                    (Some(name), _) => Arc::from(name),
                    (None, FileRef::Path(path)) => {
                        Arc::from(path.strip_prefix(&buffer.dir).unwrap_or(path).to_string_lossy())
                    }
                    (None, FileRef::Buffer(source)) => ed
                        .buffers
                        .get(*source)
                        .map_or_else(|| Arc::from("?"), |s| Arc::clone(s.name())),
                };
                let listed = ListFile {
                    name,
                    first: key,
                    start: range.start,
                    end,
                    matches: 1,
                };
                files.push((file, listed));
            }
        }
    }
    files.into_iter().map(|(_, listed)| listed).collect()
}

/// Moving back skips the current file inside its span, but lands on it from the following header or footer.
fn step(spans: &[RangeInclusive<Pos>], head: Pos, forward: bool) -> Option<usize> {
    let here = spans.iter().rposition(|span| *span.start() <= head);
    if forward {
        let next = here.map_or(0, |i| i + 1);
        (next < spans.len()).then_some(next)
    } else {
        let here = here?;
        if spans[here].contains(&head) {
            here.checked_sub(1)
        } else {
            Some(here)
        }
    }
}

fn file_motion(cx: &mut Cx<'_>, inv: &Invocation, forward: bool) -> CmdResult {
    let (b, head) = grammar::point(cx, inv).ok_or_else(|| CmdError::user("No list here"))?;
    let files = files(cx.editor(), b);
    let spans: Vec<RangeInclusive<Pos>> = files.iter().map(|f| f.start..=f.end).collect();
    let i = step(&spans, head, forward).ok_or_else(|| {
        CmdError::user(if forward {
            "No next file"
        } else {
            "No previous file"
        })
    })?;
    goto_item(cx, inv.view, b, files[i].first);
    Ok(())
}

fn next_file(cx: &mut Cx<'_>, inv: &Invocation, _: &Args) -> CmdResult {
    file_motion(cx, inv, true)
}

fn previous_file(cx: &mut Cx<'_>, inv: &Invocation, _: &Args) -> CmdResult {
    file_motion(cx, inv, false)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.command(CommandDef::at(
        StaticPlace::Modes(&["results"]),
        "list.next_file",
        "In a grep or occur result list (`grep.project`, `search.lines`): move to the first row of the next \
         file of the result list.",
        Handler::Sync(next_file),
    ))?;
    reg.command(CommandDef::at(
        StaticPlace::Modes(&["results"]),
        "list.previous_file",
        "In a grep or occur result list (`grep.project`, `search.lines`): move to the first row of the \
         previous file of the result list.",
        Handler::Sync(previous_file),
    ))?;
    Ok(())
}
