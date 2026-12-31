// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `scripts/revert.el` records the Emacs oracle. Use `revert-buffer-with-fine-grain` for point and mark
//! because plain `revert-buffer` moves them differently in `between_changes` and `whole_rewrite`.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "the test reads the oracle and writes the cases' files outside the core"
)]

mod common;

use std::path::{Path, PathBuf};
use std::pin::pin;
use std::time::Duration;

use common::TestCore;
use futures_util::future::{Either, select};
use ned_base::CancelToken;
use ned_core::command::ArgValue;
use ned_core::edit::commit::undo;
use ned_core::files::revert::{RevertOpts, Reverted, revert};
use ned_core::files::visit;
use ned_core::prompt::buffer::{accept, innermost, input_start};
use ned_text::{Selection, SelectionSet};
use tokio::task::LocalSet;

#[derive(Debug, Default)]
struct Case {
    name: String,
    old: String,
    /// `None`: the file is deleted.
    new: Option<String>,
    point: usize,
    mark: usize,
    edit: Option<(usize, String)>,
    answer: Option<bool>,
    prompt: Option<String>,
    fine_point: usize,
    fine_mark: usize,
    text: String,
    modified: bool,
    error: Option<String>,
    undo_text: String,
}

/// The oracle escapes only backslashes, newlines and tabs.
fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some(other) => out.push(other),
            None => out.push('\\'),
        }
    }
    out
}

fn cases() -> Vec<Case> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/data/oracles/revert/cases.txt");
    let text = std::fs::read_to_string(&path).expect("the oracle");
    let mut cases = Vec::new();
    let mut case = Case::default();
    for line in text.lines().filter(|l| !l.starts_with('#')) {
        if line == "end" {
            cases.push(std::mem::take(&mut case));
            continue;
        }
        let (key, value) = line.split_once('\t').expect("key TAB value");
        let number = || value.parse::<usize>().expect("a position");
        match key {
            "case" => case.name = value.to_owned(),
            "old" => case.old = unescape(value),
            "new" => case.new = (value != "-").then(|| unescape(value)),
            "point" => case.point = number(),
            "mark" => case.mark = number(),
            "edit" => {
                let (at, text) = value.split_once('\t').expect("position TAB text");
                case.edit = Some((at.parse().expect("a position"), unescape(text)));
            }
            "answer" => case.answer = Some(value == "yes"),
            "prompt" => case.prompt = Some(unescape(value)),
            "fine_point" => case.fine_point = number(),
            "fine_mark" => case.fine_mark = number(),
            "text" => case.text = unescape(value),
            "modified" => case.modified = value == "t",
            "error" => case.error = Some(unescape(value)),
            "undo_text" => case.undo_text = unescape(value),
            _ => {}
        }
    }
    cases
}

#[derive(Debug, PartialEq, Eq)]
struct Outcome {
    prompt: Option<String>,
    error: Option<String>,
    text: String,
    modified: bool,
    point: usize,
    mark: usize,
    undo_text: String,
}

fn run(case: &Case, dir: &Path) -> Outcome {
    let t = TestCore::new();
    let local = LocalSet::new();
    let file: PathBuf = dir.join(format!("{}.txt", case.name));
    std::fs::write(&file, &case.old).expect("the old text");
    let view = t.window();
    let cancel = CancelToken::detached();
    let b = local
        .block_on(&t.rt, visit::find(&t.core, view, &file, &cancel))
        .expect("visited");
    t.core
        .update(|cx| {
            let ed = cx.editor();
            ed.flush(b);
            if let Some(v) = ed.views.get_mut(view) {
                let mut sels = SelectionSet::new(case.point);
                sels.set(
                    0,
                    Selection {
                        head: case.point,
                        mark: Some(case.mark),
                        goal: None,
                    },
                );
                v.sels = sels;
            }
        })
        .expect("free");
    if let Some((at, text)) = &case.edit {
        t.core
            .update(|cx| cx.edit(b).expect("writable").insert(*at, text).expect("inside"))
            .expect("free");
    }
    match &case.new {
        Some(new) => std::fs::write(&file, new).expect("the new text"),
        None => std::fs::remove_file(&file).expect("deleted"),
    }
    let shown = |text: &str| text.replace(&format!("{}/", ned_platform::path::shown(dir)), "$DIR/");
    let mut prompt = None;
    let reverted = local.block_on(&t.rt, async {
        let reverting = pin!(revert(&t.core, b, RevertOpts::default(), &cancel));
        let answering = pin!(async {
            loop {
                let open = t
                    .core
                    .read(|r| {
                        let ed = r.editor();
                        let id = innermost(ed, ed.focused_frame()?)?;
                        let p = ed.prompts.get(id)?;
                        let label_end = input_start(ed, p.view)?;
                        let text = ed.buffers.get(p.buffer)?.text().clone();
                        Some((id, text.slice(0..label_end).to_string()))
                    })
                    .expect("free");
                if let Some((id, label)) = open {
                    return (id, label);
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        });
        match select(reverting, answering).await {
            Either::Left((reverted, _)) => reverted,
            Either::Right(((id, label), reverting)) => {
                prompt = Some(shown(&label));
                let yes = case.answer.unwrap_or(false);
                t.core
                    .update(|cx| accept(cx, id, ArgValue::Bool(yes)))
                    .expect("free");
                reverting.await
            }
        }
    });
    let error = match reverted {
        Ok(Reverted::Reverted | Reverted::Declined) => None,
        Err(err) => Some(shown(&err.to_string())),
    };
    let (point, mark, modified) = t
        .core
        .read(|r| {
            let ed = r.editor();
            let sel = ed.views.get(view).map(|v| *v.sels.primary()).expect("the window");
            let modified = ed.buffers.get(b).is_some_and(|b| b.modified());
            (sel.head, sel.mark.unwrap_or(sel.head), modified)
        })
        .expect("free");
    let text = t.text(b);
    let _ = local.block_on(&t.rt, async { t.core.update(|cx| undo(cx, view, 1, false)) });
    Outcome {
        prompt,
        error,
        text,
        modified,
        point,
        mark,
        undo_text: t.text(b),
    }
}

#[test]
fn reverts_do_what_emacs_does() {
    let cases = cases();
    assert!(cases.len() >= 13, "the oracle holds its cases");
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("golden-revert-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a scratch directory");
    let mut failures = Vec::new();
    for case in &cases {
        let got = run(case, &dir);
        let want = Outcome {
            // The oracle records the question before `y-or-n-p` appends its answer choices.
            prompt: case
                .prompt
                .as_ref()
                .map(|question| format!("{question}(y or n) ")),
            error: case.error.clone(),
            text: case.text.clone(),
            modified: case.modified,
            point: case.fine_point,
            mark: case.fine_mark,
            undo_text: case.undo_text.clone(),
        };
        if got != want {
            failures.push(format!("{}:\n  ned   {got:?}\n  emacs {want:?}", case.name));
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {} cases differ:\n{}",
        failures.len(),
        cases.len(),
        failures.join("\n")
    );
}
