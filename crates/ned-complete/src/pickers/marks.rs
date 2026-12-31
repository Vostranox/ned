// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::rc::Rc;

use futures_util::future::LocalBoxFuture;
use ned_base::{AnchorId, BufferId, Pos, ViewId};
use ned_core::command::{Args, CmdResult, Invocation};
use ned_core::list::index::{FileRef, LocPos, Target};
use ned_core::prompt::Asker;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{AsyncCx, CmdError, Editor};

use super::{command, visit};
use crate::session::{self, Choice, EmptyInput, PickerPosition, SessionSpec, SortOrder};
use crate::source::fixed::StaticSource;
use crate::source::{Candidate, Category};

fn row(ed: &Editor, buffer: BufferId, at: Pos, named: bool) -> Option<(String, Candidate)> {
    let b = ed.buffers.get(buffer)?;
    let text = b.text();
    let at = at.min(text.len());
    let line = text.line_of(at);
    let shown = text.slice(text.line_range(line)).to_cow();
    let shown = shown.trim_end_matches(['\n', '\r']);
    let row = if named {
        format!("{}:{}: {shown}", b.name(), line + 1)
    } else {
        format!("{}: {shown}", line + 1)
    };
    let key = format!("{buffer:?}:{line}");
    let target = Target::Location {
        file: FileRef::Buffer(buffer),
        at: LocPos::Byte(at),
        end: None,
    };
    Some((key, Candidate::new(row).with_target(target)))
}

fn rows(
    ed: &Editor,
    view: ViewId,
    marks: &[(BufferId, AnchorId)],
    named: bool,
) -> (Vec<Candidate>, PickerPosition) {
    let here = ed.views.get(view).map(|v| (v.buffer, v.sels.primary().head));
    let mut positions: Vec<_> = marks
        .iter()
        .filter_map(|&(buffer, anchor)| {
            let at = ed.buffers.get(buffer)?.anchors().pos(anchor)?;
            Some((buffer, at, anchor))
        })
        .collect();
    // The current position must not claim the line of an older mark at a different column.
    positions.sort_by_key(|&(buffer, at, _)| Some((buffer, at)) == here);
    let mut seen = std::collections::HashSet::new();
    let candidates = positions
        .iter()
        .filter_map(|&(buffer, at, _)| row(ed, buffer, at, named))
        .filter_map(|(key, candidate)| seen.insert(key).then_some(candidate))
        .collect();
    let position: PickerPosition = Rc::new(move |b, at| {
        let &(_, _, anchor) = positions.iter().find(|&&(id, old, _)| id == b.id && old == at)?;
        b.anchors().pos(anchor)
    });
    (candidates, position)
}

fn mark_list(label: &str, (candidates, position): (Vec<Candidate>, PickerPosition)) -> SessionSpec {
    SessionSpec {
        require_match: true,
        empty_input: EmptyInput::First,
        position: Some(position),
        sort: SortOrder::Store,
        ..SessionSpec::new(
            label,
            Rc::new(StaticSource::new("marks", Category::Location, candidates)),
        )
    }
}

async fn go(core: &AsyncCx, inv: &Invocation, marks: Vec<(BufferId, AnchorId)>, named: bool) -> CmdResult {
    let label = if named {
        "Go to global mark: "
    } else {
        "Go to mark: "
    };
    let view = inv.view;
    let candidates = core.read(|r| rows(r.editor(), view, &marks, named))?;
    if candidates.0.is_empty() {
        return Err(CmdError::user("No marks"));
    }
    let mut spec = mark_list(label, candidates);
    spec.refresh = Some(Rc::new(move |cx, _| {
        Ok(mark_list(label, rows(cx.reader().editor(), view, &marks, named)))
    }));
    match session::pick(core, Asker::of(inv), spec).await? {
        Choice::Candidate(Candidate {
            target: Some(target), ..
        }) => visit::jump(core, inv, &target).await,
        _ => Ok(()),
    }
}

fn pick(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (marks, _primary) = core.update(|cx| {
            let ed = cx.editor();
            ed.flush(inv.buffer);
            let mark = ed.views.get(inv.view).and_then(|v| v.sels.primary().mark);
            let b = ed.buffers.get_mut(inv.buffer).ok_or(CmdError::Cancelled)?;
            // Only the selection's mark has no anchor of its own.
            let primary = mark.map(|at| b.derived().anchors.hold(at, ned_text::Gravity::Left));
            let marks = primary.iter().map(ned_text::Anchor::id).chain(b.marks.iter());
            let marks: Vec<_> = marks.map(|a| (inv.buffer, a)).collect();
            Ok::<_, CmdError>((marks, primary))
        })??;
        go(&core, &inv, marks, false).await
    })
}

fn pick_global(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let marks = core.read(|r| {
            let ed = r.editor();
            let held = ned_core::space::filter(ed, inv.frame);
            ed.jumps
                .iter()
                .filter(|(b, _)| held.is_none_or(|set| set.contains(b)))
                .collect()
        })?;
        go(&core, &inv, marks, true).await
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    command(
        reg,
        "mark.pick",
        "Go to a mark in this buffer.\n\nOn empty input, \\<picker>\\[prompt.submit_input] visits the newest mark at another position.",
        pick,
    )?;
    command(
        reg,
        "mark.pick_global",
        "Go to a mark in any buffer.\n\nOn empty input, \\<picker>\\[prompt.submit_input] visits the newest other location.",
        pick_global,
    )
}
