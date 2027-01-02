// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod common;
#[path = "common/edit.rs"]
mod edit;

use std::ops::Range;
use std::rc::Rc;

use common::TestCore;
use edit::{command, dispatch, invocation, setup};
use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, CancelToken, CommandId, ViewId};
use ned_core::command::{
    ArgResolver, ArgSpec, ArgValue, Args, CmdError, CmdFlags, CmdResult, CommandDef, DelSel, Handler,
    Invocation,
};
use ned_core::cx::AsyncCx;
use ned_core::registry::{OwnerClass, Registrar};
use ned_core::select::{self, SelCx};
use ned_core::value::{ScriptError, ScriptFn, ScriptTask, SourceLoc, Value};
use ned_text::{Assoc, ChangeSet, RegionState, SelSnapshot, Selection, SelectionSet};
use proptest::prelude::*;

#[derive(Clone, Copy, Debug)]
enum Body {
    Insert(usize),
    Backspace(usize),
    Forward(usize),
    Join,
    Move(isize),
    Twice,
    /// The mark goes at the start (0), end (1) or head (2).
    Mark(u8),
}

fn body() -> impl Strategy<Value = Body> {
    prop_oneof![
        3 => (1..3_usize).prop_map(Body::Insert),
        2 => (1..3_usize).prop_map(Body::Backspace),
        2 => (1..3_usize).prop_map(Body::Forward),
        1 => Just(Body::Join),
        1 => (-3..4_isize).prop_map(Body::Move),
        1 => Just(Body::Twice),
        1 => (0..3_u8).prop_map(Body::Mark),
    ]
}

/// The edits a body makes, one after the other in current coordinates, and where its head ends.
type Planned = (Vec<(Range<usize>, String)>, usize);

fn plan(body: Body, text: &str, head: usize) -> Result<Planned, ()> {
    match body {
        Body::Insert(n) => Ok((vec![(head..head, "x".repeat(n))], head + n)),
        Body::Backspace(n) if head >= n => Ok((vec![(head - n..head, String::new())], head - n)),
        Body::Forward(n) if head + n <= text.len() => Ok((vec![(head..head + n, String::new())], head)),
        Body::Backspace(_) | Body::Forward(_) => Err(()),
        Body::Join => {
            let start = text[..head].rfind('\n').map_or(0, |i| i + 1);
            if start == 0 {
                return Ok((Vec::new(), head));
            }
            Ok((vec![(start - 1..start, String::new())], head - 1))
        }
        Body::Move(by) => Ok((Vec::new(), head.saturating_add_signed(by).min(text.len()))),
        Body::Mark(_) => Ok((Vec::new(), head)),
        Body::Twice if head < text.len() => Ok((
            vec![(head..head, "y".to_owned()), (head + 1..head + 2, String::new())],
            head + 1,
        )),
        Body::Twice => Err(()),
    }
}

fn mark_of(body: Body, text: &str, head: usize) -> Option<usize> {
    match body {
        Body::Mark(0) => Some(0),
        Body::Mark(1) => Some(text.len()),
        Body::Mark(_) => Some(head),
        _ => None,
    }
}

fn composed(len: usize, edits: &[(Range<usize>, String)]) -> ChangeSet {
    edits.iter().fold(ChangeSet::empty(len), |acc, (range, insert)| {
        let mut b = ChangeSet::builder(acc.len_after());
        b.replace(range.clone(), insert);
        acc.compose(&b.build())
    })
}

/// No edit may reach past a previously visited head or its edits.
fn model(text: &str, sels: &[Selection], body: Body) -> (String, Vec<Selection>, usize) {
    let mut text = text.to_owned();
    let mut sels = sels.to_vec();
    let mut floor = text.len();
    let mut failed = 0;
    for i in (0..sels.len()).rev() {
        let planned = plan(body, &text, sels[i].head).ok().and_then(|(edits, head)| {
            let cs = composed(text.len(), &edits);
            let reach = cs.edits().last().map_or(0, |e| e.at.end);
            (reach <= floor).then_some((edits, cs, head))
        });
        let Some((edits, cs, head)) = planned else {
            failed += 1;
            floor = floor.min(sels[i].head);
            continue;
        };
        for (range, insert) in &edits {
            let mut b = ChangeSet::builder(text.len());
            b.replace(range.clone(), insert);
            let step = b.build();
            text.replace_range(range.clone(), insert);
            for (j, s) in sels.iter_mut().enumerate() {
                if j != i {
                    s.head = step.map(s.head, Assoc::Before);
                }
                s.mark = s.mark.map(|m| step.map(m, Assoc::Before));
            }
            floor = step.map(floor, Assoc::Before);
        }
        let lowest = cs.edits().first().map_or(usize::MAX, |e| e.at.start);
        sels[i].head = head;
        if let Some(mark) = mark_of(body, &text, head) {
            sels[i].mark = Some(mark);
        }
        floor = floor.min(head).min(lowest);
    }
    let normal = SelectionSet::from_snapshot(&SelSnapshot {
        sels: sels.into(),
        primary: 0,
        region: RegionState::Inactive,
        rect: false,
    });
    (text, normal.as_slice().to_vec(), failed)
}

fn selections(t: &TestCore, view: ViewId) -> Vec<Selection> {
    t.core
        .read(|r| r.editor().views[view].sels.as_slice().to_vec())
        .expect("free")
}

fn run(
    t: &TestCore,
    command: CommandId,
    view: ViewId,
    body: impl FnMut(&mut SelCx<'_, '_>) -> ned_core::command::CmdResult,
) -> (Result<(), CmdError>, Option<String>) {
    t.core
        .update(|cx| {
            let inv = invocation(cx, command, view, None);
            let result = select::run_each(cx, &inv, body);
            let b = inv.buffer;
            ned_core::edit::commit::commit_buffer(cx, b);
            (result, cx.editor().messages.last().map(|m| m.to_string()))
        })
        .expect("free")
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn the_executor_equals_each_body_alone(
        text in "[a-z\n]{1,40}",
        cursors in proptest::collection::vec((0.0..=1.0_f64, proptest::option::of(0.0..=1.0_f64)), 1..12),
        body in body(),
    ) {
        let len = text.len();
        let at = |f: f64| ((f * len as f64) as usize).min(len);
        let mut sels: Vec<Selection> = cursors
            .iter()
            .map(|&(head, mark)| Selection { head: at(head), mark: mark.map(at), goal: None })
            .collect();
        sels.sort_by_key(|s| s.head);
        sels.dedup_by_key(|s| s.head);
        let t = TestCore::new();
        let noop = command(&t, "test.each", CmdFlags::empty(), None);
        let (b, view) = setup(&t, &text, &sels, RegionState::Inactive);
        let (result, _) = run(&t, noop, view, |s| {
            let (head, b) = (s.selection().head, s.buffer());
            let current = s.cx().editor().buffers.get(b).expect("scratch").text().clone();
            let current = current.slice(0..current.len()).to_string();
            let (edits, new_head) = plan(body, &current, head).map_err(|()| CmdError::user("refused"))?;
            for (range, insert) in edits {
                s.replace(range, &insert).map_err(|e| CmdError::user(e.to_string()))?;
            }
            s.set_head(new_head);
            if let Some(mark) = mark_of(body, &current, new_head) {
                s.set_mark(Some(mark));
            }
            Ok(())
        });
        let (want_text, want, failed) = model(&text, &sels, body);
        prop_assert_eq!(t.text(b), want_text);
        prop_assert_eq!(selections(&t, view), want);
        prop_assert_eq!(result.is_err(), failed == sels.len());
    }
}

/// Touching selections must stay on their own side of the insertion.
fn typed_over_regions(text: &str, sels: &[Selection]) -> (String, Vec<Selection>) {
    let mut text = text.to_owned();
    let mut sels = sels.to_vec();
    let edit = |text: &mut String, sels: &mut [Selection], i: usize, range: Range<usize>, insert: &str| {
        let mut b = ChangeSet::builder(text.len());
        b.replace(range.clone(), insert);
        let step = b.build();
        text.replace_range(range, insert);
        for (j, s) in sels.iter_mut().enumerate() {
            if j != i {
                let side = if j < i { Assoc::Before } else { Assoc::After };
                s.head = step.map(s.head, side);
                s.mark = s.mark.map(|m| step.map(m, side));
            }
        }
    };
    for i in (0..sels.len()).rev() {
        if let Some(region) = sels[i].range().filter(|r| !r.is_empty()) {
            edit(&mut text, &mut sels, i, region.clone(), "");
            sels[i].head = region.start;
            sels[i].mark = Some(region.start);
        }
        let head = sels[i].head;
        edit(&mut text, &mut sels, i, head..head, "x");
        sels[i].head = head + 1;
    }
    let normal = SelectionSet::from_snapshot(&SelSnapshot {
        sels: sels.into(),
        primary: 0,
        region: RegionState::Active,
        rect: false,
    });
    (text, normal.as_slice().to_vec())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn typing_over_regions_equals_each_body_alone(
        text in "[a-z\n]{1,40}",
        cuts in proptest::collection::vec(0.0..=1.0_f64, 2..24),
        stride in 1..=2_usize,
        backwards in proptest::collection::vec(any::<bool>(), 12),
    ) {
        let len = text.len();
        let mut points: Vec<usize> = cuts.iter().map(|f| ((f * len as f64) as usize).min(len)).collect();
        points.sort_unstable();
        points.dedup();
        // Consecutive pairs touch at a cut. Taking every other pair leaves gaps.
        let sels: Vec<Selection> = points
            .windows(2)
            .step_by(stride)
            .zip(backwards.iter().cycle())
            .map(|(w, &back)| {
                let (head, mark) = if back { (w[0], w[1]) } else { (w[1], w[0]) };
                Selection { head, mark: Some(mark), goal: None }
            })
            .collect();
        prop_assume!(!sels.is_empty());
        let t = TestCore::new();
        let replace = command(&t, "test.replace", CmdFlags::empty(), Some(DelSel::Replace));
        let (b, view) = setup(&t, &text, &sels, RegionState::Active);
        let normal = selections(&t, view);
        let (result, _) = run(&t, replace, view, |s| s.insert("x").map_err(|e| CmdError::user(e.to_string())));
        prop_assert!(result.is_ok());
        let (want_text, want) = typed_over_regions(&text, &normal);
        prop_assert_eq!(t.text(b), want_text);
        prop_assert_eq!(selections(&t, view), want);
    }
}

#[test]
fn a_failed_body_that_typed_into_the_deletion_before_it_undoes_cleanly() {
    let t = TestCore::new();
    let noop = command(&t, "test.each", CmdFlags::empty(), None);
    let sels: Vec<Selection> = [2, 3].into_iter().map(Selection::at).collect();
    let (b, view) = setup(&t, "abcdef", &sels, RegionState::Inactive);
    // The edits merge into one replacement. Rolling back the insertion must leave the deletion intact.
    let (result, echo) = run(&t, noop, view, |s| {
        let head = s.selection().head;
        if s.index() == 1 {
            return s
                .delete(head - 1..head)
                .map(drop)
                .map_err(|e| CmdError::user(e.to_string()));
        }
        s.insert("X").map_err(|e| CmdError::user(e.to_string()))?;
        Err(CmdError::user("boom"))
    });
    assert!(result.is_ok());
    assert_eq!(echo.as_deref(), Some("1 of 2 cursors failed: boom"));
    assert_eq!(t.text(b), "abdef");
    t.core
        .update(|cx| ned_core::edit::commit::undo(cx, view, 1, false))
        .expect("free")
        .expect("one step");
    assert_eq!(t.text(b), "abcdef", "the undo record is the deletion alone");
}

#[test]
fn an_edit_reaching_a_selection_visited_before_fails() {
    let t = TestCore::new();
    let noop = command(&t, "test.each", CmdFlags::empty(), None);
    let sels: Vec<Selection> = [2, 4].into_iter().map(Selection::at).collect();
    let (b, view) = setup(&t, "abcdefgh", &sels, RegionState::Inactive);
    let (result, echo) = run(&t, noop, view, |s| {
        let head = s.selection().head;
        s.delete(head..head + 3)
            .map(drop)
            .map_err(|e| CmdError::user(e.to_string()))
    });
    assert!(result.is_ok());
    assert_eq!(
        t.text(b),
        "abcdh",
        "the second cursor's kill stays, the first one's overlaps it"
    );
    assert_eq!(
        echo.as_deref(),
        Some("1 of 2 cursors failed: its edit overlaps another cursor's")
    );
}

#[test]
fn a_skipped_cursor_and_a_rolled_back_edit_leave_the_last_successful_edit_in_place() {
    let t = TestCore::new();
    let noop = command(&t, "test.each", CmdFlags::empty(), None);
    let sels = [0, 1, 2, 4].map(Selection::at);
    let (b, view) = setup(&t, "abcdefgh", &sels, RegionState::Inactive);
    let (result, echo) = run(&t, noop, view, |s| {
        assert_eq!(s.last_edit_index(), (s.index() != 3).then_some(3));
        if s.index() < 2 {
            return Ok(());
        }
        let head = s.selection().head;
        s.delete(head..head + 3)
            .map(drop)
            .map_err(|e| CmdError::user(e.to_string()))
    });
    assert!(result.is_ok());
    assert!(echo.is_some_and(|message| message.contains("1 of 4 cursors failed")));
    assert_eq!(t.text(b), "abcdh");
}

struct InsertScript;

impl ScriptFn for InsertScript {
    fn call(&self, core: &AsyncCx, args: Vec<Value>) -> Result<Value, ScriptError> {
        let text = args.first().and_then(Value::as_str).unwrap_or("").to_owned();
        let index = core
            .update(|cx| {
                select::with_script_selection(cx, |s| {
                    s.insert(&text).expect("writable");
                    s.index()
                })
                .expect("a body runs")
            })
            .map_err(|r| ScriptError::Reentrant {
                origin: SourceLoc::of(r.at),
            })?;
        if index > 0 {
            return Ok(Value::Nil);
        }
        Err(ScriptError::Raised {
            kind: ned_base::ErrorKind::User,
            message: "first".into(),
            traceback: None,
        })
    }

    fn start(&self, _core: &AsyncCx, _args: Vec<Value>, _cancel: CancelToken) -> ScriptTask {
        unreachable!("each bodies are called, never started")
    }

    fn origin(&self) -> SourceLoc {
        SourceLoc::of(std::panic::Location::caller())
    }
}

fn script_each(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let script: Rc<dyn ScriptFn> = Rc::new(InsertScript);
        let args = vec![Value::Str("-".into())];
        select::run_each_script(&core, &inv, script, args).await
    })
}

#[test]
fn script_bodies_run_between_updates_and_fail_alone_in_one_transaction() {
    let t = TestCore::new();
    let each = t
        .core
        .update(|cx| {
            let ed = cx.editor();
            let unit = ed.units.open("test");
            Registrar::new(ed, unit, OwnerClass::User)
                .command(CommandDef::anywhere(
                    "test.script_each",
                    "Run a script body at every cursor.",
                    Handler::Async(script_each),
                ))
                .expect("registers")
        })
        .expect("free");
    let sels: Vec<Selection> = [0, 2, 4].into_iter().map(Selection::at).collect();
    let (b, view) = setup(&t, "abcd", &sels, RegionState::Inactive);
    dispatch(&t, each, view);
    assert_eq!(
        t.text(b),
        "ab-cd-",
        "the failing body's insertion is undone, the others stay"
    );
    let heads: Vec<usize> = selections(&t, view).iter().map(|s| s.head).collect();
    assert_eq!(heads, [0, 3, 6]);
    let echo = t
        .core
        .read(|r| r.editor().messages.last().map(|m| m.to_string()))
        .expect("free");
    assert!(
        echo.as_deref()
            .is_some_and(|m| m.starts_with("1 of 3 cursors failed")),
        "{echo:?}"
    );
    assert!(
        t.core.update(select::script_selection).expect("free").is_none(),
        "the run is over"
    );
    t.core
        .update(|cx| ned_core::edit::commit::undo(cx, view, 1, false))
        .expect("free")
        .expect("one step");
    assert_eq!(t.text(b), "abcd", "the whole run is one undo node");
}

struct EditsWhileAsking(BufferId);

impl ArgResolver for EditsWhileAsking {
    fn resolve(
        &self,
        core: AsyncCx,
        _inv: Invocation,
        _spec: ArgSpec,
    ) -> LocalBoxFuture<'static, Result<ArgValue, CmdError>> {
        let b = self.0;
        Box::pin(async move {
            core.update(|cx| {
                cx.edit(b).expect("writable").insert(0, "edited").expect("inside");
            })?;
            Ok(ArgValue::Bool(true))
        })
    }
}

#[test]
fn cursors_confirmed_while_the_buffer_changed_are_refused() {
    let t = TestCore::new();
    let noop = command(&t, "test.each", CmdFlags::empty(), None);
    let (b, view) = setup(&t, "0123456789", &[Selection::at(0)], RegionState::Inactive);
    t.core
        .update(|cx| cx.editor().reg.hooks.dispatch.args = Some(Rc::new(EditsWhileAsking(b))))
        .expect("free");
    let inv = t
        .core
        .update(|cx| invocation(cx, noop, view, None))
        .expect("free");
    let many: Vec<Selection> = (0..select::MANY_SELECTIONS).map(|_| Selection::at(10)).collect();
    let added = tokio::task::LocalSet::new().block_on(&t.rt, select::add_selections(&t.core, &inv, many));
    assert_eq!(
        added.expect_err("refused").to_string(),
        "The buffer changed while confirming the cursors"
    );
    assert_eq!(selections(&t, view).len(), 1, "no cursor was added");
}
