// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Route changes must bump the epoch so the UI never sends a key to a terminal on a stale route.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod common;

use std::sync::Arc;

use ned_base::{BufferId, CancelToken, FrameId, KeymapId, PromptId, StateId, ViewId};
use ned_core::AsyncCx;
use ned_core::buffer::{BufferKind, BufferSpec};
use ned_core::command::args::{ArgSpec, Initial};
use ned_core::command::dispatch::Dispatcher;
use ned_core::cx::Cx;
use ned_core::editor::Editor;
use ned_core::event::HookErrors;
use ned_core::keymap::map::Binding;
use ned_core::keymap::{Keep, Transient, TransientId, pop_transient, push_transient, resolve, transient};
use ned_core::mode::activate;
use ned_core::mode::def::ModeKind;
use ned_core::prompt::{self, Asker};
use ned_core::registry::{OwnerClass, Registrar};
use ned_core::runtime::{CoreLoop, PublishedViews, TaskScope};
use ned_core::view::{Axis, ops, tab};
use ned_display::{InputEvent, input_lane};
use proptest::prelude::*;
use smallvec::SmallVec;
use tokio::task::LocalSet;

use self::common::TestCore;

/// Comparing map IDs misses binding changes within an active map.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Route {
    frame: Option<FrameId>,
    view: Option<ViewId>,
    buffer: Option<BufferId>,
    state: Option<StateId>,
    prompts: Vec<Vec<PromptId>>,
    maps: SmallVec<[KeymapId; 4]>,
    transients: bool,
}

fn route(ed: &Editor) -> Route {
    let frame = ed.focused_frame();
    let view = frame.and_then(|f| ed.focused_view(f));
    let buffer = view.and_then(|v| ed.views.get(v)).map(|v| v.buffer);
    Route {
        frame,
        view,
        buffer,
        state: buffer.and_then(|b| ed.buffers.get(b)).map(|b| b.modal.state),
        prompts: ed.frames.iter().map(|(_, f)| f.echo.prompts.clone()).collect(),
        maps: view.map(|v| resolve::active_maps(ed, v)).unwrap_or_default(),
        transients: transient::transients_active(ed),
    }
}

#[derive(Clone, Copy, Debug)]
enum Op {
    Split(bool),
    Delete,
    Other,
    Show(usize),
    NewTab,
    SelectTab(usize),
    Enter(usize),
    Major(usize),
    Minor(bool),
    Push,
    Pop,
    Bind(usize),
    Focus(bool),
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        any::<bool>().prop_map(Op::Split),
        Just(Op::Delete),
        Just(Op::Other),
        (0..3_usize).prop_map(Op::Show),
        Just(Op::NewTab),
        (0..3_usize).prop_map(Op::SelectTab),
        (0..3_usize).prop_map(Op::Enter),
        (0..3_usize).prop_map(Op::Major),
        any::<bool>().prop_map(Op::Minor),
        Just(Op::Push),
        Just(Op::Pop),
        (0..3_usize).prop_map(Op::Bind),
        any::<bool>().prop_map(Op::Focus),
    ]
}

const STATES: [&str; 3] = ["normal", "insert", "special"];
const MAJORS: [&str; 3] = ["plain", "text", "code"];
const MAPS: [&str; 3] = ["global", "normal", "text"];
const MINOR: &str = "test-minor";

struct World {
    core: AsyncCx,
    buffers: [BufferId; 3],
    transients: Vec<TransientId>,
    keys: Dispatcher,
}

impl World {
    fn new(t: &TestCore) -> World {
        let buffers = t
            .core
            .update(|cx| {
                let ed = cx.editor();
                let unit = ed.units.open("routing");
                let mut reg = Registrar::new(ed, unit, OwnerClass::User);
                reg.mode(common::mode_def(MINOR, ModeKind::Minor { global: false }, None))
                    .expect("the minor mode");
                reg.bind(MINOR, "<f7>", Binding::command("undefined"))
                    .expect("bound");
                let mut make = |name: &str| ed_buffer(reg.editor(), name);
                [make("a"), make("b"), make("c")]
            })
            .expect("free");
        World {
            core: t.core.clone(),
            buffers,
            transients: Vec::new(),
            keys: Dispatcher::new(),
        }
    }

    fn update<R>(&self, f: impl FnOnce(&mut Cx<'_>) -> R) -> R {
        self.core.update(f).expect("the editor is free")
    }

    fn route(&self) -> (Route, u64) {
        self.core
            .read(|r| (route(r.editor()), r.editor().route().load()))
            .expect("free")
    }

    fn apply(&mut self, op: Op) {
        match op {
            Op::Focus(focused) => {
                let frame = self
                    .update(|cx| cx.editor().frames.keys().next())
                    .expect("a frame");
                self.keys.input(&self.core, InputEvent::Focus { frame, focused });
            }
            Op::Push => {
                let id = self.update(|cx| {
                    let keymap = cx.editor().reg.keymaps.id("global").expect("global");
                    push_transient(
                        cx,
                        Transient {
                            keymap,
                            keep: Keep::WhileInMap,
                            timeout: None,
                            on_exit: None,
                            echo: None,
                        },
                    )
                });
                self.transients.push(id);
            }
            Op::Pop => {
                if let Some(id) = self.transients.pop() {
                    self.update(|cx| pop_transient(cx, id));
                }
            }
            op => {
                let buffers = self.buffers;
                self.update(|cx| apply(cx, op, &buffers));
            }
        }
    }
}

fn ed_buffer(ed: &mut Editor, name: &str) -> BufferId {
    ed.create_buffer(BufferSpec::new(name, BufferKind::Scratch))
}

fn apply(cx: &mut Cx<'_>, op: Op, buffers: &[BufferId; 3]) {
    let ed = cx.editor();
    let Some(frame) = ed.focused_frame() else {
        return;
    };
    let Some(view) = ops::selected(ed, frame) else {
        return;
    };
    let buffer = ed.views.get(view).map(|v| v.buffer).expect("a window's buffer");
    match op {
        Op::Split(side) => {
            let axis = if side { Axis::Horizontal } else { Axis::Vertical };
            let _ = ops::split(cx, view, axis, true, None);
        }
        Op::Delete => {
            let _ = ops::delete(cx.editor(), view);
        }
        Op::Other => {
            ops::other(cx.editor(), frame, 1);
        }
        Op::Show(i) => {
            let _ = ops::show(cx.editor(), view, buffers[i]);
        }
        Op::NewTab => {
            let _ = tab::new_tab(cx.editor(), frame, None, buffer);
        }
        Op::SelectTab(i) => {
            let _ = tab::select_tab(cx.editor(), frame, i);
        }
        Op::Enter(i) => {
            let state = cx.editor().reg.states.id(STATES[i]).expect("a built-in state");
            let _ = ned_core::modal::enter(cx, buffer, state);
        }
        Op::Major(i) => {
            let mode = ned_core::mode::named(cx.editor(), MAJORS[i]).expect("a built-in mode");
            let _ = activate::set_major(cx, buffer, mode);
        }
        Op::Minor(on) => {
            let mode = ned_core::mode::named(cx.editor(), MINOR).expect("the minor mode");
            let _ = activate::set_minor(cx, buffer, mode, on, HookErrors::Report);
        }
        Op::Bind(i) => {
            let ed = cx.editor();
            let unit = ed.units.open("binding");
            let _ = Registrar::new(ed, unit, OwnerClass::User).bind(
                MAPS[i],
                "<f6>",
                Binding::command("undefined"),
            );
        }
        Op::Focus(_) | Op::Push | Op::Pop => {}
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn every_change_of_a_keys_route_bumps_the_route_epoch(ops in proptest::collection::vec(op(), 1..40)) {
        let t = TestCore::new();
        let mut world = World::new(&t);
        // Mode hooks and the dispatcher start tasks: the operations run on the core's `LocalSet`.
        let moved = LocalSet::new().block_on(&t.rt, async move {
            for op in ops {
                let (before, epoch) = world.route();
                world.apply(op);
                let (after, bumped) = world.route();
                if before != after && bumped == epoch {
                    return Some(format!("{op:?} moved the route without routing_changed: {before:?} -> {after:?}"));
                }
            }
            None
        });
        prop_assert!(moved.is_none(), "{}", moved.unwrap_or_default());
    }
}

#[test]
fn prompts_open_and_close_through_routing_changed() {
    let TestCore { core, rt, lane } = TestCore::new();
    let (_ui, input) = input_lane();
    let local = LocalSet::new();
    local.spawn_local(CoreLoop::new(core.clone(), input, lane, PublishedViews::default()).run());
    local.block_on(&rt, async {
        let observe = || {
            core.read(|r| (route(r.editor()), r.editor().route().load()))
                .expect("free")
        };
        let (closed, before) = observe();
        let asker = core
            .read(|r| Asker::focused(r.editor(), CancelToken::detached()))
            .expect("free")
            .expect("a frame to ask in");
        let asking = core.clone();
        core.spawn(TaskScope::Detached, "ask", async move {
            let spec = ArgSpec::Text {
                prompt: Arc::from("Name: "),
                history: None,
                initial: Initial::Empty,
            };
            let _ = prompt::ask(&asking, asker, &spec, None).await;
        });
        settle().await;
        let (open, opened) = observe();
        assert_ne!(open, closed, "the prompt takes the keys");
        assert!(opened > before, "opening it bumped the route epoch");
        assert!(open.prompts.iter().flatten().next().is_some(), "an open prompt");
        let closed_one = core.update(prompt::buffer::abort_innermost).expect("free");
        assert!(closed_one);
        settle().await;
        let (after, closed_epoch) = observe();
        assert_eq!(after.prompts, closed.prompts, "no prompt is left");
        assert!(closed_epoch > opened, "closing it bumped the route epoch");
    });
}

async fn settle() {
    for _ in 0..1_000 {
        tokio::task::yield_now().await;
    }
}
