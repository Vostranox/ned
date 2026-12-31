// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The jump oracle records `lisp/adh-jump.el` in batch Emacs (~/.emacs.d at c8f3f09).
//! `OVERRIDES` lists deliberate differences from the recording.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "the test thread prepares files and waits for the editor"
)]

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::ops::RangeInclusive;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_app::headless::Harness;
use ned_base::{BufferId, FrameId, Pos, ViewId};
use ned_core::buffer::BufferSpec;
use ned_core::command::dispatch::{ResolvedCall, run_nested, run_outermost};
use ned_core::command::{
    ArgValue, Args, CmdError, CmdResult, CommandDef, Handler, Invocation, InvokeOrigin, Prefix,
};
use ned_core::cx::{AsyncCx, Cx};
use ned_core::edit::commit::commit_buffer;
use ned_core::editor::Editor;
use ned_core::option::scope::OptScope;
use ned_core::option::store;
use ned_core::registry::{OwnerClass, Registrar};
use ned_core::value::Value;
use ned_core::view::config::{self, WindowConfig};
use ned_core::view::{Axis, Dedication, ViewRole, jumps, ops, tab};
use ned_display::{InputOrigin, KeySeq};
use ned_text::{Gravity, Selection, Text};
use serde_json::Value as Json;

const OVERRIDES: &[(RangeInclusive<u64>, &str)] = &[
    (
        32..=58,
        "consult-outline moves after editing. ned keeps its departure until the history is cleared",
    ),
    (
        69..=69,
        "ned clears both lists as soon as jump.history_length becomes zero. Emacs waits for the next push",
    ),
    (
        94..=94,
        "not a jump rule: the revived window's point is the one its configuration recorded (0); Emacs \
         gives the selected window its buffer's point (72, w1's)",
    ),
    (
        98..=98,
        "ned keeps the views of an inactive tab, so w1 comes back with its history (Emacs revives a \
         dead window)",
    ),
    (
        99..=99,
        "w1's history survived the tab switch, so `{` goes back to b.txt 54",
    ),
    (100..=100, "the navigation starts where step 99 went"),
];

const LISTED_STAND_INS: [&str; 9] = [
    "test.switch_to_buffer",
    "test.consult_buffer",
    "test.consult_line",
    "test.pivot_target",
    "test.consult_outline",
    "test.consult_project_buffer",
    "test.consult_imenu",
    "test.match_quit",
    "test.xref_other",
];

/// `None` represents a killed buffer.
type Place = Option<(String, usize)>;

/// A window's back and forward lists, newest first.
type Lists = (Vec<Place>, Vec<Place>);

#[derive(Clone, Debug, PartialEq)]
struct State {
    window: String,
    windows: Vec<String>,
    buffer: String,
    offset: usize,
    narrowed: bool,
    error: Option<String>,
    /// An empty history in Emacs compares equal to a missing history in ned.
    histories: BTreeMap<String, Lists>,
}

fn oracle() -> Json {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/data/oracles/jump/cases.json");
    let text = fs::read_to_string(&path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn places(list: &Json) -> Vec<Place> {
    list.as_array()
        .expect("a list of places")
        .iter()
        .map(|p| {
            let buffer = p["buffer"].as_str()?;
            let offset = p["offset"].as_u64().and_then(|o| usize::try_from(o).ok())?;
            Some((buffer.to_owned(), offset))
        })
        .collect()
}

fn expected(step: &Json) -> State {
    let names = |v: &Json| -> Vec<String> {
        v.as_array()
            .expect("names")
            .iter()
            .map(|n| n.as_str().expect("a name").to_owned())
            .collect()
    };
    let histories = step["histories"]
        .as_array()
        .expect("histories")
        .iter()
        .filter(|h| h["live"].as_bool() == Some(true))
        .map(|h| {
            let name = h["window"].as_str().expect("a window").to_owned();
            (name, (places(&h["back"]), places(&h["forward"])))
        })
        .filter(|(_, (back, forward))| !back.is_empty() || !forward.is_empty())
        .collect();
    State {
        window: step["window"].as_str().expect("the window").to_owned(),
        windows: names(&step["windows"]),
        buffer: step["buffer"].as_str().expect("the buffer").to_owned(),
        offset: step["offset"]
            .as_u64()
            .and_then(|o| usize::try_from(o).ok())
            .expect("the offset"),
        narrowed: step["narrowed"].as_bool().expect("narrowed"),
        error: step["error"].as_str().map(str::to_owned),
        histories,
    }
}

fn set_head(ed: &mut Editor, view: ViewId, pos: Pos) {
    let Some(v) = ed.views.get_mut(view) else {
        return;
    };
    let i = v.sels.primary_index();
    let primary = *v.sels.primary();
    v.sels.set(
        i,
        Selection {
            head: pos,
            goal: None,
            ..primary
        },
    );
}

fn head(ed: &mut Editor, view: ViewId) -> Pos {
    let buffer = ed.views[view].buffer;
    ed.flush(buffer);
    ed.views[view].sels.primary().head
}

fn text_of(ed: &Editor, buffer: BufferId) -> String {
    let text = ed.buffers.get(buffer).expect("the buffer").text();
    text.slice(0..text.len()).to_string()
}

fn line_starts(ed: &Editor, buffer: BufferId) -> Vec<Pos> {
    let text = text_of(ed, buffer);
    std::iter::once(0)
        .chain(text.match_indices('\n').map(|(i, _)| i + 1))
        .collect()
}

fn next_line(ed: &Editor, buffer: BufferId, pos: Pos) -> Pos {
    let text = text_of(ed, buffer);
    text[pos..].find('\n').map_or(text.len(), |i| pos + i + 1)
}

fn buffer_named(ed: &Editor, name: &str) -> BufferId {
    ed.buffers
        .by_name(name)
        .unwrap_or_else(|| panic!("no buffer {name}"))
}

/// Commit each edit to advance the version without changing the final text.
fn touch(cx: &mut Cx<'_>, buffer: BufferId) -> CmdResult {
    let fail = |e: &dyn std::fmt::Display| CmdError::user(e.to_string());
    cx.edit(buffer)
        .map_err(|e| fail(&e))?
        .insert(0, "x")
        .map_err(|e| fail(&e))?;
    commit_buffer(cx, buffer);
    cx.edit(buffer)
        .map_err(|e| fail(&e))?
        .delete(0..1)
        .map_err(|e| fail(&e))?;
    commit_buffer(cx, buffer);
    Ok(())
}

fn target(cx: &mut Cx<'_>, args: &Args) -> Option<(BufferId, Pos)> {
    match (args.get(0), args.get(1)) {
        (Some(ArgValue::Buffer(b)), Some(ArgValue::Number(n))) => Some((*b, usize::try_from(*n).ok()?)),
        (Some(ArgValue::Buffer(b)), None) => {
            let pos = cx
                .editor()
                .buffers
                .get(*b)?
                .last_sels
                .as_ref()
                .map_or(0, |s| s.primary().head);
            Some((*b, pos))
        }
        _ => None,
    }
}

fn show(ed: &mut Editor, view: ViewId, buffer: BufferId) -> CmdResult {
    ops::show(ed, view, buffer).map(drop).map_err(CmdError::from)
}

fn switch_to_buffer(cx: &mut Cx<'_>, inv: &Invocation, args: &Args) -> CmdResult {
    let (buffer, _) = target(cx, args).ok_or_else(|| CmdError::user("which buffer?"))?;
    show(cx.editor(), inv.view, buffer)
}

fn goto_char(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let pos = usize::try_from(inv.prefix.numeric() - 1).unwrap_or(0);
    set_head(cx.editor(), inv.view, pos);
    Ok(())
}

/// `oracle-lisp-caller`: a listed command's body called as a function.
fn lisp_caller(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    let end = ed.buffers.get(inv.buffer).map_or(0, |b| b.text().len());
    set_head(ed, inv.view, end);
    Ok(())
}

/// `oracle-lisp-up`: `backward-up-list` called as a function, failing after its first step.
fn lisp_up(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    set_head(cx.editor(), inv.view, 0);
    Err(CmdError::user("At top level"))
}

fn pivot_target(cx: &mut Cx<'_>, inv: &Invocation, args: &Args) -> CmdResult {
    let (buffer, pos) = target(cx, args).ok_or_else(|| CmdError::user("where?"))?;
    show(cx.editor(), inv.view, buffer)?;
    set_head(cx.editor(), inv.view, pos);
    Ok(())
}

fn consult_outline(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    touch(cx, inv.buffer)?;
    let ed = cx.editor();
    let from = head(ed, inv.view);
    let two = next_line(ed, inv.buffer, next_line(ed, inv.buffer, from));
    set_head(ed, inv.view, two);
    Ok(())
}

fn consult_project_buffer(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    touch(cx, inv.buffer)?;
    let ed = cx.editor();
    let b = buffer_named(ed, "b.txt");
    show(ed, inv.view, b)
}

fn consult_imenu(cx: &mut Cx<'_>, inv: &Invocation, args: &Args) -> CmdResult {
    lisp_caller(cx, inv, args)?;
    Err(CmdError::user("Stand-in failure after moving"))
}

/// A failed structural motion leaves point where it started.
fn match_quit(_cx: &mut Cx<'_>, _inv: &Invocation, _args: &Args) -> CmdResult {
    Err(CmdError::Quit)
}

fn xref_other(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    let window = ops::other(ed, inv.frame, 1).ok_or_else(|| CmdError::user("no other window"))?;
    let a = buffer_named(ed, "a.el");
    show(ed, window, a)?;
    let at = text_of(ed, a).find("(defun beta");
    set_head(ed, window, at.ok_or_else(|| CmdError::user("no beta"))?);
    Ok(())
}

async fn nested(core: &AsyncCx, inv: &Invocation, name: &str, args: Option<Args>) -> CmdResult {
    let command = core
        .read(|r| r.editor().reg.commands.id(name))?
        .ok_or_else(|| CmdError::user("no command"))?;
    run_nested(core, inv, command, InvokeOrigin::Lua, args).await
}

/// Both nested commands and their caller belong to `jump.commands`.
fn consult_buffer(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let b = core.read(|r| buffer_named(r.editor(), "b.txt"))?;
        nested(
            &core,
            &inv,
            "test.switch_to_buffer",
            Some(Args([ArgValue::Buffer(b)].into_iter().collect())),
        )
        .await?;
        nested(&core, &inv, "move.buffer_end", None).await
    })
}

/// Undo previews before accepting the target or quitting the picker.
fn consult_line(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let view = inv.view;
        let (start_buffer, start) = core.update(|cx| {
            let ed = cx.editor();
            (ed.views[view].buffer, head(ed, view))
        })?;
        core.update(|cx| {
            let ed = cx.editor();
            let b = buffer_named(ed, "b.txt");
            ed.show_buffer(view, b);
            let end = ed.buffers.get(b).map_or(0, |b| b.text().len());
            set_head(ed, view, end);
        })?;
        nested(&core, &inv, "move.buffer_start", None).await?;
        core.update(|cx| {
            let ed = cx.editor();
            ed.show_buffer(view, start_buffer);
            set_head(ed, view, start);
        })?;
        core.update(|cx| {
            let (buffer, pos) = target(cx, &args).ok_or(CmdError::Quit)?;
            show(cx.editor(), view, buffer)?;
            set_head(cx.editor(), view, pos);
            Ok(())
        })?
    })
}

/// Leave the wrapper out of `jump.commands` so only its nested command is listed.
fn wrapper(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        core.update(|cx| {
            let ed = cx.editor();
            let from = head(ed, inv.view);
            let to = next_line(ed, inv.buffer, from);
            set_head(ed, inv.view, to);
        })?;
        nested(&core, &inv, "move.buffer_start", None).await
    })
}

struct Replay {
    h: Harness,
    names: Vec<(String, ViewId)>,
    config: Option<WindowConfig>,
    split: Option<ViewId>,
    previous_tab: Option<usize>,
}

impl Replay {
    fn new(texts: &Json) -> Replay {
        let mut h = common::harness();
        let texts: Vec<(String, String)> = texts
            .as_array()
            .expect("texts")
            .iter()
            .map(|t| {
                let name = t["buffer"].as_str().expect("a name").to_owned();
                (name, t["text"].as_str().expect("a text").to_owned())
            })
            .collect();
        h.update(move |cx| {
            let ed = cx.editor();
            for (name, text) in &texts {
                ed.create_buffer(BufferSpec::scratch(name).with_text(Text::from(text.as_str())));
            }
            let unit = ed.units.open("test");
            let mut reg = Registrar::new(ed, unit, OwnerClass::User);
            let stand_ins = [
                ("test.switch_to_buffer", Handler::Sync(switch_to_buffer)),
                ("test.goto_char", Handler::Sync(goto_char)),
                ("test.lisp_caller", Handler::Sync(lisp_caller)),
                ("test.lisp_up", Handler::Sync(lisp_up)),
                ("test.pivot_target", Handler::Sync(pivot_target)),
                ("test.consult_outline", Handler::Sync(consult_outline)),
                (
                    "test.consult_project_buffer",
                    Handler::Sync(consult_project_buffer),
                ),
                ("test.consult_imenu", Handler::Sync(consult_imenu)),
                ("test.match_quit", Handler::Sync(match_quit)),
                ("test.xref_other", Handler::Sync(xref_other)),
                ("test.consult_buffer", Handler::Async(consult_buffer)),
                ("test.consult_line", Handler::Async(consult_line)),
                ("test.wrapper", Handler::Async(wrapper)),
            ];
            for (name, handler) in stand_ins {
                reg.command(CommandDef::anywhere(name, "An oracle stand-in.", handler))
                    .expect("the stand-in registers");
            }
        });
        let mut replay = Replay {
            h,
            names: Vec::new(),
            config: None,
            split: None,
            previous_tab: None,
        };
        let mut commands: Vec<Value> = replay.option_names("jump.commands");
        commands.extend(LISTED_STAND_INS.iter().map(|name| Value::Str(Arc::from(*name))));
        replay.set_option("jump.commands", Value::List(Rc::from(commands)));
        replay
    }

    fn option_names(&mut self, name: &str) -> Vec<Value> {
        self.h.update(|cx| {
            let ed = cx.editor();
            let id = ed.reg.options.id(name).expect("the option");
            match store::value(ed, id, None, None) {
                Value::List(items) => items.to_vec(),
                other => panic!("{name} is {other:?}"),
            }
        })
    }

    fn set_option(&mut self, name: &str, value: Value) {
        let id = self
            .h
            .core()
            .read(|r| r.editor().reg.options.id(name))
            .expect("free")
            .expect("the option");
        let set = self
            .h
            .run("set", move |core| async move {
                store::set(&core, id, OptScope::Global, value).await
            })
            .expect("the set finished");
        set.expect("the value is valid");
    }

    fn frame(&self) -> FrameId {
        self.h
            .core()
            .read(|r| r.editor().focused_frame())
            .expect("free")
            .expect("a frame")
    }

    fn selected(&self) -> ViewId {
        let frame = self.frame();
        self.h
            .core()
            .read(|r| ops::selected(r.editor(), frame))
            .expect("free")
            .expect("a selected window")
    }

    fn view(&self, name: &str) -> ViewId {
        self.names
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| *v)
            .unwrap_or_else(|| panic!("no window {name}"))
    }

    fn run(&mut self, name: &str, prefix: Option<i64>, args: Option<Args>) -> Option<String> {
        let (frame, view) = (self.frame(), self.selected());
        self.run_in(name, prefix, args, frame, view)
    }

    fn run_in(
        &mut self,
        name: &str,
        prefix: Option<i64>,
        args: Option<Args>,
        frame: FrameId,
        view: ViewId,
    ) -> Option<String> {
        let command = self
            .h
            .core()
            .read(|r| r.editor().reg.commands.id(name))
            .expect("free")
            .unwrap_or_else(|| panic!("no command {name}"));
        let call = ResolvedCall {
            command,
            keys: KeySeq::Keys(Default::default()),
            origin: InvokeOrigin::Key,
            input: InputOrigin::Interactive,
            args,
            prefix: Some(prefix.map_or(Prefix::None, Prefix::Number)),
            shift_translated: false,
            frame,
            view,
            press: None,
        };
        let outcome = self
            .h
            .run(name, move |core| async move { run_outermost(&core, call).await })
            .unwrap_or_else(|| panic!("{name} did not finish"));
        self.h.settle();
        // The oracle records cancellation as `Quit`.
        outcome.err().map(|e| match e {
            CmdError::Quit => "Quit".to_owned(),
            e => e.to_string(),
        })
    }

    fn at(&self, buffer: &str, offset: Option<usize>) -> Args {
        let b = common::buffer_id(&self.h, buffer);
        let mut args = vec![ArgValue::Buffer(b)];
        if let Some(offset) = offset {
            args.push(ArgValue::Number(i64::try_from(offset).expect("an offset")));
        }
        Args(args.into_iter().collect())
    }

    fn keys(&mut self, keys: &[&str]) -> Option<String> {
        for k in keys {
            if let Some(text) = k.strip_prefix("text:") {
                self.h.type_text(text);
            } else {
                self.h.keys(k);
            }
            self.h.settle();
        }
        self.h
            .echo()
            .filter(|e| e == "Cancelled")
            .map(|_| "Quit".to_owned())
    }

    fn perform(&mut self, step: &Json, want: &State) -> Option<String> {
        let what = step["do"].as_str().expect("what the step does");
        let prefix = step["prefix"].as_i64();
        let command = |name: &str| Some(name.to_owned());
        let ned = match what {
            "goto-line" => command("goto.line"),
            "forward-sexp" => command("move.expression_forward"),
            "forward-char" => command("move.right"),
            "forward-line" => command("move.down"),
            "beginning-of-buffer" => command("move.buffer_start"),
            "end-of-buffer" => command("move.buffer_end"),
            "forward-paragraph" => command("move.paragraph_forward"),
            "backward-up-list" => command("move.group_out"),
            "adh-jump-backward" => command("jump.back"),
            "adh-jump-forward" => command("jump.forward"),
            "adh-jump-clear" => command("jump.clear"),
            "goto-char" => command("test.goto_char"),
            "oracle-lisp-caller" => command("test.lisp_caller"),
            "oracle-lisp-up" => command("test.lisp_up"),
            "oracle-wrapper" => command("test.wrapper"),
            "consult-buffer" => command("test.consult_buffer"),
            "consult-outline" => command("test.consult_outline"),
            "consult-project-buffer" => command("test.consult_project_buffer"),
            "consult-imenu" => command("test.consult_imenu"),
            "adh-match-jump" => command("test.match_quit"),
            "xref-find-definitions-other-window" => command("test.xref_other"),
            _ => None,
        };
        if let Some(name) = ned {
            return self.run(&name, prefix, None);
        }
        match what {
            "show a.el in w1 (not recorded: no key)" => {
                let view = self.selected();
                self.h.update(move |cx| {
                    let ed = cx.editor();
                    let a = buffer_named(ed, "a.el");
                    ed.show_buffer(view, a);
                });
                None
            }
            "switch-to-buffer" => {
                let args = self.at(&want.buffer, None);
                self.run("test.switch_to_buffer", None, Some(args))
            }
            "consult-line" => {
                let args = match want.error.as_deref() {
                    Some("Quit") => Args::default(),
                    _ => self.at(&want.buffer, Some(want.offset)),
                };
                self.run("test.consult_line", None, Some(args))
            }
            w if w.starts_with("adh--minibuffer-pivot-call: b.txt at offset 10") => {
                let args = self.at("b.txt", Some(10));
                self.run("test.pivot_target", None, Some(args))
            }
            "end-of-buffer in the minibuffer window" => {
                let frame = self.frame();
                let prompt = self.h.update(|cx| {
                    let ed = cx.editor();
                    let scratch = ed.create_buffer(BufferSpec::scratch("mini").with_text(Text::from("abc")));
                    ed.create_view(scratch, ViewRole::Prompt, 0)
                });
                let error = self.run_in("move.buffer_end", None, None, frame, prompt);
                self.h.update(move |cx| {
                    let ed = cx.editor();
                    let buffer = ed.views.remove(prompt).map(|v| v.buffer);
                    if let Some(b) = buffer {
                        ed.kill_buffer(b);
                    }
                });
                error
            }
            "isearch needle, RET" => self.keys(&["C-s", "text:needle", "RET"]),
            "isearch paragraph, C-g" => self.keys(&["C-s", "text:paragraph", "C-g"]),
            "isearch First, M-e to Third, RET" => self.keys(&[
                "C-s",
                "text:First",
                "M-e",
                "DEL DEL DEL DEL DEL",
                "text:Third",
                "RET",
                "RET",
            ]),
            "kill-buffer c.txt" => {
                self.h.update(|cx| {
                    let ed = cx.editor();
                    let c = buffer_named(ed, "c.txt");
                    ed.kill_buffer(c);
                });
                None
            }
            "delete lines 3-5 of b.txt" => {
                self.h.update(|cx| {
                    let ed = cx.editor();
                    let b = buffer_named(ed, "b.txt");
                    let starts = line_starts(ed, b);
                    cx.edit(b)
                        .expect("b.txt edits")
                        .delete(starts[2]..starts[5])
                        .expect("deleted");
                    commit_buffer(cx, b);
                });
                None
            }
            w if w.starts_with("setq adh-jump-history-length ") => {
                let n: i64 = w
                    .rsplit(' ')
                    .next()
                    .and_then(|n| n.parse().ok())
                    .expect("a length");
                self.set_option("jump.history_length", Value::Int(n));
                None
            }
            "narrow a.el to lines 5-7" => {
                let view = self.selected();
                self.h.update(move |cx| {
                    let ed = cx.editor();
                    let a = buffer_named(ed, "a.el");
                    let starts = line_starts(ed, a);
                    ed.flush(a);
                    let buffer = ed.buffers.get_mut(a).expect("a.el");
                    let start = buffer.derived().anchors.create(starts[4], Gravity::Left);
                    let end = buffer.derived().anchors.create(starts[7], Gravity::Right);
                    ed.views[view].clip = Some((start, end));
                    set_head(ed, view, starts[4]);
                });
                None
            }
            "dedicate w1 to b.txt" | "undedicate w1" => {
                let view = self.view("w1");
                let dedicated = if what.starts_with("dedicate") {
                    Dedication::Strong
                } else {
                    Dedication::None
                };
                self.h
                    .update(move |cx| cx.editor().views[view].dedicated = dedicated);
                None
            }
            "split-window-below" => {
                let view = self.selected();
                let new = self
                    .h
                    .update(move |cx| ops::split(cx, view, Axis::Vertical, true, None).expect("a split"));
                self.split = Some(new);
                None
            }
            "select the new window" => {
                let new = self.split.expect("a split before");
                self.h
                    .update(move |cx| ops::select(cx.editor(), new).expect("selected"));
                None
            }
            "select w1" => {
                let w1 = self.view("w1");
                self.h
                    .update(move |cx| ops::select(cx.editor(), w1).expect("selected"));
                None
            }
            "delete-window" => {
                let view = self.selected();
                self.h
                    .update(move |cx| ops::delete(cx.editor(), view).expect("deleted"));
                None
            }
            "save the window configuration, delete the selected window" => {
                let (frame, view) = (self.frame(), self.selected());
                let config = self.h.update(move |cx| {
                    let ed = cx.editor();
                    let config = ed.frames[frame]
                        .tab()
                        .map(|t| WindowConfig::of_tab(ed, t))
                        .expect("a tab");
                    ops::delete(ed, view).expect("deleted");
                    config
                });
                self.config = Some(config);
                None
            }
            "set-window-configuration (as tab-bar-history-back does)" => {
                let frame = self.frame();
                let config = self.config.take().expect("a saved configuration");
                self.h
                    .update(move |cx| assert!(config::restore_current(cx.editor(), frame, &config)));
                None
            }
            "delete-other-windows" => {
                let view = self.selected();
                self.h
                    .update(move |cx| ops::delete_others(cx.editor(), view).expect("deleted"));
                None
            }
            "tab-bar-new-tab" => {
                let (frame, view) = (self.frame(), self.selected());
                let previous = self.h.update(move |cx| {
                    let ed = cx.editor();
                    let previous = ed.frames[frame].current;
                    let buffer = ed.views[view].buffer;
                    let at = head(ed, view);
                    tab::new_tab(ed, frame, None, buffer).expect("a tab");
                    // Emacs' new tab shows the window's buffer at its point.
                    let new = ops::selected(ed, frame).expect("its window");
                    set_head(ed, new, at);
                    previous
                });
                self.previous_tab = Some(previous);
                None
            }
            "tab-bar-switch-to-prev-tab" => {
                let frame = self.frame();
                let previous = self.previous_tab.take().expect("a tab before");
                self.h
                    .update(move |cx| tab::select_tab(cx.editor(), frame, previous).expect("switched"));
                None
            }
            other => panic!("the replay does not know step `{other}`"),
        }
    }

    /// Match Emacs' `window-list` order, starting at the selected window.
    fn windows(&self) -> Vec<ViewId> {
        let frame = self.frame();
        let selected = self.selected();
        let mut all = self
            .h
            .core()
            .read(|r| {
                r.editor().frames[frame]
                    .tab()
                    .map(|t| t.windows())
                    .unwrap_or_default()
            })
            .expect("free");
        let at = all.iter().position(|v| *v == selected).unwrap_or(0);
        all.rotate_left(at);
        all
    }

    /// Revived windows may reuse a name only once its old view has gone.
    fn name_windows(&mut self, oracle: &[String]) {
        let windows = self.windows();
        let live: Vec<ViewId> = self
            .h
            .core()
            .read(|r| r.editor().views.keys().collect())
            .expect("free");
        self.names.retain(|(_, v)| live.contains(v));
        for (i, view) in windows.iter().enumerate() {
            if self.names.iter().any(|(_, v)| v == view) {
                continue;
            }
            let name = oracle.get(i).cloned().unwrap_or_else(|| format!("ned{i}"));
            if let Some((_, old)) = self.names.iter().find(|(n, _)| *n == name) {
                panic!("{name} still names {old:?}, cannot assign it to {view:?}");
            }
            self.names.push((name, *view));
        }
    }

    fn name_of(&self, view: ViewId) -> String {
        self.names
            .iter()
            .find(|(_, v)| *v == view)
            .map_or_else(|| "?".to_owned(), |(n, _)| n.clone())
    }

    fn state(&mut self, error: Option<String>) -> State {
        let windows = self.windows();
        let selected = self.selected();
        let names: Vec<(ViewId, String)> = windows.iter().map(|v| (*v, self.name_of(*v))).collect();
        let window_names = names.iter().map(|(_, n)| n.clone()).collect();
        let (buffer, offset, narrowed, lists) = self.h.update(move |cx| {
            let ed = cx.editor();
            let name_of_buffer = |ed: &Editor, b: BufferId| ed.buffers.get(b).map(|b| b.name().to_string());
            let buffer = ed.views[selected].buffer;
            let offset = head(ed, selected);
            let narrowed = ed.views[selected].clip.is_some();
            let mut lists = BTreeMap::new();
            for (view, name) in &names {
                let (back, forward) = jumps::lists(ed, *view);
                let convert = |places: Vec<jumps::Place>| -> Vec<Place> {
                    places
                        .into_iter()
                        .map(|p| p.and_then(|(b, pos)| Some((name_of_buffer(ed, b)?, pos))))
                        .collect()
                };
                let (back, forward) = (convert(back), convert(forward));
                if !back.is_empty() || !forward.is_empty() {
                    lists.insert(name.clone(), (back, forward));
                }
            }
            (
                name_of_buffer(ed, buffer).unwrap_or_default(),
                offset,
                narrowed,
                lists,
            )
        });
        State {
            window: self.name_of(selected),
            windows: window_names,
            buffer,
            offset,
            narrowed,
            error,
            histories: lists,
        }
    }
}

fn overridden(n: u64, got: &State, oracle: &State) -> Option<String> {
    if n == 69 {
        let want = State {
            histories: BTreeMap::new(),
            ..oracle.clone()
        };
        return (*got != want).then(|| format!("step 69 (overridden): ned shows {got:?}, expected {want:?}"));
    }
    let mut want = oracle.clone();
    let b = |offset: usize| Some(("b.txt".to_owned(), offset));
    let a0 = Some(("a.el".to_owned(), 0));
    match n {
        32..=58 => {
            let (back, _) = want
                .histories
                .get_mut("w1")
                .expect("the history before jump.clear");
            // Step 31 left a.el at 20. All later jumps go ahead of these two entries.
            let previous = Some(("a.el".to_owned(), 20));
            let i = back.iter().rposition(|p| *p == previous).expect("step 31");
            back.insert(i, b(10));
        }
        94 => want.offset = 0,
        98 | 100 => {
            want.histories.insert("w1".into(), (vec![b(54), a0], vec![]));
        }
        99 => {
            want.offset = 54;
            want.error = None;
            want.histories.insert("w1".into(), (vec![a0], vec![b(72)]));
        }
        _ => panic!("no expectation for override {n}"),
    }
    (*got != want).then(|| format!("step {n} (overridden): ned shows {got:?}, expected {want:?}"))
}

#[test]
fn ned_records_and_walks_the_jump_history_as_the_users_emacs_does() {
    let oracle = oracle();
    assert_eq!(oracle["config_revision"], "c8f3f09");
    assert_eq!(
        oracle["history_length"], 100,
        "the default of jump.history_length"
    );
    let steps = oracle["steps"].as_array().expect("steps");
    assert_eq!(steps.len(), 101);
    let mut replay = Replay::new(&oracle["texts"]);
    let mut failures = Vec::new();
    for step in steps {
        let n = step["n"].as_u64().expect("a step number");
        let want = expected(step);
        let error = replay.perform(step, &want);
        replay.name_windows(&want.windows);
        let got = replay.state(error);
        if OVERRIDES.iter().any(|(steps, _)| steps.contains(&n)) {
            failures.extend(overridden(n, &got, &want));
            continue;
        }
        if got != want {
            failures.push(format!(
                "step {n} `{}`:\n  emacs {want:?}\n  ned   {got:?}",
                step["do"].as_str().unwrap_or_default()
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "{} of 101 steps differ:\n{}",
        failures.len(),
        failures.join("\n")
    );
}
