// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod common;

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use ned_base::{CommandId, KeymapId};
use ned_core::AsyncCx;
use ned_core::buffer::BufferFlags;
use ned_core::command::args::Args;
use ned_core::command::dispatch::{Dispatcher, ResolvedCall, dispatch};
use ned_core::command::{CmdFlags, CmdResult, CommandDef, Handler, Invocation, InvokeOrigin, Prefix};
use ned_core::cx::Cx;
use ned_core::editor::Editor;
use ned_core::keymap::map::{self as maps};
use ned_core::keymap::repeat;
use ned_core::keymap::transient::is_active;
use ned_core::keymap::{
    Binding, CommandCall, GroupDef, Keep, KeyCtx, KeyScript, Predicate, Repeat, Transient, push_transient,
};
use ned_core::registry::{OwnerClass, Registrar};
use ned_core::runtime::{CoreLoop, PublishedViews, ServiceLane};
use ned_core::value::{Callback, ScriptError, SourceLoc, Value};
use ned_display::{InputEvent, InputOrigin, InputSender, UiMsg, input_lane, parse_keys};
use tokio::runtime::Runtime;
use tokio::task::LocalSet;

/// What the test commands saw: the command, its prefix argument and the command before it.
#[derive(Default)]
struct Log(Vec<(String, Prefix, Option<String>)>);

fn record(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    let name = |id: CommandId| ed.reg.commands.get(id).map(|d| d.name.to_string());
    let entry = (
        name(inv.command).unwrap_or_default(),
        inv.prefix,
        inv.last.and_then(name),
    );
    ed.ext.get_or_default::<Log>().0.push(entry);
    Ok(())
}

/// Direct dispatch needs a `LocalSet` so commands can spawn tasks, even though they never run.
struct Core {
    core: AsyncCx,
    rt: Runtime,
    lane: ServiceLane,
    dispatcher: RefCell<Dispatcher>,
    seq: Cell<u64>,
    local: LocalSet,
}

impl Core {
    fn new() -> Core {
        let common::TestCore { core, rt, lane } = common::TestCore::new();
        Core {
            core,
            rt,
            lane,
            dispatcher: RefCell::new(Dispatcher::new()),
            seq: Cell::new(0),
            local: LocalSet::new(),
        }
    }

    fn setup<R>(&self, f: impl FnOnce(&mut Registrar<'_>) -> R) -> R {
        self.core
            .update(|cx| {
                let ed = cx.editor();
                let unit = ed.units.open("test");
                f(&mut Registrar::new(ed, unit, OwnerClass::User))
            })
            .expect("free")
    }

    fn commands(&self, names: &[&str]) {
        self.setup(|reg| {
            for name in names {
                reg.command(CommandDef::anywhere(
                    name,
                    "A test command.",
                    Handler::Sync(record),
                ))
                .expect("a command");
            }
        });
    }

    fn bind(&self, map: &str, keys: &str, name: &str) {
        self.setup(|reg| maps::bind(reg, map, keys, Binding::command(name)).expect("a binding"));
    }

    fn keymap(&self, name: &str) -> KeymapId {
        self.setup(|reg| reg.keymap(name))
    }

    fn keys(&self, spec: &str) {
        for ev in common::key_events(&self.seq, spec) {
            self.input(ev);
        }
    }

    fn input(&self, ev: InputEvent) {
        let _local = self.local.enter();
        self.dispatcher.borrow_mut().input(&self.core, ev);
    }

    fn writing_command(&self, name: &str) {
        self.setup(|reg| {
            let def = CommandDef::anywhere(name, "A test command that writes.", Handler::Sync(record))
                .with_flags(CmdFlags::REQUIRES_WRITABLE);
            reg.command(def).expect("a command");
        });
    }

    fn read_only(&self) {
        self.core
            .update(|cx| {
                let ed = cx.editor();
                let frame = ed.focused_frame().expect("a frame");
                let view = ed.focused_view(frame).expect("a window");
                let buffer = ed.views[view].buffer;
                ed.buffers.get_mut(buffer).expect("a buffer").flags |= BufferFlags::READ_ONLY;
            })
            .expect("free");
    }

    fn with_loop(self, f: impl AsyncFnOnce(&Looped)) {
        let Core { core, rt, lane, .. } = self;
        let (ui, input) = input_lane();
        let local = LocalSet::new();
        local.spawn_local(CoreLoop::new(core.clone(), input, lane, PublishedViews::default()).run());
        let looped = Looped {
            core,
            ui,
            seq: Cell::new(0),
        };
        local.block_on(&rt, f(&looped));
    }
}

struct Looped {
    core: AsyncCx,
    ui: InputSender,
    seq: Cell<u64>,
}

impl Looped {
    async fn keys(&self, spec: &str) {
        for ev in common::key_events(&self.seq, spec) {
            self.ui.send(UiMsg::Input(ev));
        }
        settle().await;
    }
}

async fn settle() {
    for _ in 0..200 {
        tokio::task::yield_now().await;
    }
}

fn read<R>(core: &AsyncCx, f: impl FnOnce(&Editor) -> R) -> R {
    core.read(|r| f(r.editor())).expect("free")
}

fn ran(core: &AsyncCx) -> Vec<(String, Prefix, Option<String>)> {
    core.update(|cx| std::mem::take(&mut cx.editor().ext.get_or_default::<Log>().0))
        .expect("free")
}

fn names(core: &AsyncCx) -> Vec<String> {
    ran(core).into_iter().map(|(name, _, _)| name).collect()
}

fn echo(core: &AsyncCx) -> Option<String> {
    read(core, |ed| {
        let frame = ed.focused_frame()?;
        ed.frames.get(frame)?.echo.message.as_deref().map(str::to_owned)
    })
}

fn counted(keymap: KeymapId, exits: &Rc<Cell<u32>>) -> Transient {
    let exits = Rc::clone(exits);
    Transient {
        keymap,
        keep: Keep::WhileInMap,
        timeout: None,
        on_exit: Some(Callback::Rust(Rc::new(move |_, _| {
            exits.set(exits.get() + 1);
            Ok(Value::Nil)
        }))),
        echo: None,
    }
}

#[test]
fn the_prefix_argument_reaches_the_next_command() {
    let t = Core::new();
    t.commands(&["t.a", "t.three"]);
    t.bind("global", "a", "t.a");
    t.bind("global", "3", "t.three");
    let prefixes = |spec: &str| {
        t.keys(spec);
        ran(&t.core)
            .into_iter()
            .map(|(name, prefix, _)| (name, prefix))
            .collect::<Vec<_>>()
    };
    let a = |p| vec![("t.a".to_owned(), p)];
    assert_eq!(prefixes("a"), a(Prefix::None));
    assert_eq!(prefixes("C-u a"), a(Prefix::Universal(1)));
    assert_eq!(prefixes("C-u C-u C-u C-u a"), a(Prefix::Universal(4)), "×4");
    assert_eq!(prefixes("C-u 1 2 a"), a(Prefix::Number(12)));
    assert_eq!(prefixes("C-u - 5 a"), a(Prefix::Number(-5)));
    assert_eq!(
        prefixes("C-u - 9 9 9 9 9 9 9 9 9 9 9 9 9 9 9 9 9 9 9 9 a"),
        a(Prefix::Number(i64::MIN)),
        "a count past i64 saturates, and the command runs"
    );
    assert_eq!(prefixes("C-u - a"), a(Prefix::Minus));
    assert_eq!(prefixes("M-5 a"), a(Prefix::Number(5)));
    assert_eq!(prefixes("M-5 M-3 a"), a(Prefix::Number(53)));
    assert_eq!(prefixes("M-- 7 a"), a(Prefix::Number(-7)));
    assert_eq!(prefixes("C-M-2 0 a"), a(Prefix::Number(20)));
    assert_eq!(prefixes("M-- C-u a"), a(Prefix::Number(-4)), "- C-u is (-4)");
    assert_eq!(
        prefixes("M-- C-u 5 a"),
        a(Prefix::Number(5)),
        "a digit replaces (-4)"
    );
    assert_eq!(
        prefixes("M-- C-u - a"),
        a(Prefix::Minus),
        "and - makes a lone minus"
    );
    assert_eq!(
        prefixes("C-u 5 C-u 3"),
        vec![("t.three".to_owned(), Prefix::Number(5))],
        "C-u after digits ends them: 3 is a key again"
    );
    assert_eq!(
        prefixes("C-u 1 -"),
        vec![],
        "- after digits falls through: unbound here"
    );
    assert_eq!(prefixes("a"), a(Prefix::None), "every argument was taken");
}

#[test]
fn an_argument_waits_for_its_key_sequence_while_other_commands_run() {
    let t = Core::new();
    t.commands(&["t.a", "t.timer"]);
    t.bind("global", "a", "t.a");
    t.keys("C-u");
    let (frame, view, timer) = read(&t.core, |ed| {
        let frame = ed.focused_frame().expect("a frame");
        let view = ed.focused_view(frame).expect("a window");
        (frame, view, ed.reg.commands.id("t.timer").expect("defined"))
    });
    dispatch(
        &t.core,
        ResolvedCall {
            command: timer,
            keys: ned_display::KeySeq::Keys(Default::default()),
            origin: InvokeOrigin::Lua,
            input: InputOrigin::Interactive,
            args: None,
            prefix: None,
            shift_translated: false,
            frame,
            view,
            press: None,
        },
    );
    t.keys("a");
    let ran = ran(&t.core);
    assert_eq!(ran[0].1, Prefix::None, "a script's command does not take it");
    assert_eq!(ran[1].1, Prefix::Universal(1), "the next key's command does");
}

#[test]
fn an_overdue_transient_expires_before_the_next_key_even_if_its_timer_has_not_run() {
    let t = Core::new();
    t.commands(&["t.next", "t.plain"]);
    let menu = t.keymap("menu");
    t.bind("menu", "n", "t.next");
    t.bind("global", "n", "t.plain");
    let exits = Rc::new(Cell::new(0));
    t.core
        .update(|cx| {
            let transient = Transient {
                timeout: Some(Duration::from_millis(50)),
                echo: Some("Next".into()),
                ..counted(menu, &exits)
            };
            push_transient(cx, transient)
        })
        .expect("free");
    // Dispatch directly, without giving the loop a turn to run timers.
    for ms in [30, 30, 51] {
        common::advance(&t.core, Duration::from_millis(ms));
        t.keys("n");
    }
    assert_eq!(names(&t.core), ["t.next", "t.next", "t.plain"]);
    assert_eq!(exits.get(), 1);
    assert_eq!(echo(&t.core), None);
}

#[test]
fn unfinished_keys_belong_to_the_window_that_started_them() {
    use ned_core::view::{Axis, ops};

    let t = Core::new();
    t.commands(&["t.all", "t.plain"]);
    t.bind("global", "C-x h", "t.all");
    t.bind("global", "h", "t.plain");
    let other = t
        .core
        .update(|cx| {
            let ed = cx.editor();
            let first = ed.focused_frame().expect("a frame");
            let view = ed.focused_view(first).expect("a window");
            let other = ed.create_frame(ed.views[view].buffer, (640, 480), 1.0);
            ned_core::server::focus_frame(ed, first);
            other
        })
        .expect("free");
    t.keys("C-x");
    assert!(t.dispatcher.borrow().prefix_pending());
    t.input(InputEvent::Focus {
        frame: other,
        focused: true,
    });
    assert!(!t.dispatcher.borrow().prefix_pending());
    t.keys("h");
    assert_eq!(names(&t.core), ["t.plain"]);

    t.keys("C-x");
    t.core
        .update(|cx| {
            let view = cx.editor().focused_view(other).expect("a window");
            let next = ops::split(cx, view, Axis::Vertical, true, None).expect("split");
            ops::select(cx.editor(), next).expect("select");
        })
        .expect("free");
    t.keys("h");
    assert_eq!(names(&t.core), ["t.plain"]);
}

#[test]
fn a_group_keeps_going_through_each_of_its_keys_with_their_commands_group() {
    let t = Core::new();
    t.commands(&["t.next", "t.previous", "t.stage", "t.show", "t.yank"]);
    let show = Binding::Command(CommandCall {
        name: Arc::from("t.show"),
        args: None,
        prefix: None,
        repeat: Some(Repeat::Off),
    });
    let key = |s: &str| parse_keys(s).expect("a key").keys()[0];
    let motions = vec![
        (key("]"), Binding::command("t.next")),
        (key("["), Binding::command("t.previous")),
    ];
    let mut rows = motions.clone();
    rows.extend([(key("S"), Binding::command("t.stage")), (key("*"), show)]);
    let def = GroupDef {
        rows,
        timeout: None,
        origin: None,
    };
    t.setup(|reg| repeat::declare(reg, def).expect("a group"));
    t.bind("global", "C-x v ]", "t.next");
    t.bind("global", "C-x v S", "t.stage");
    t.bind("global", "S", "t.yank");
    t.keys("C-x v ] [ S ]");
    assert_eq!(names(&t.core), ["t.next", "t.previous", "t.stage", "t.next"]);
    t.keys("* ]");
    assert_eq!(names(&t.core), ["t.show"], "`*` ends the repeat (Emacs' `:exit`)");
    // The first motion after staging switches repeat groups, so `S` falls back to `t.yank`.
    let motions = GroupDef {
        rows: motions,
        timeout: None,
        origin: None,
    };
    t.setup(|reg| repeat::declare(reg, motions).expect("a group"));
    t.keys("C-x v S ]");
    assert_eq!(names(&t.core), ["t.stage", "t.next"]);
    t.keys("[ S");
    assert_eq!(names(&t.core), ["t.previous", "t.yank"], "`S , S` stages once");
}

struct Answer {
    answer: Result<bool, ScriptError>,
    asked: Cell<u32>,
}

impl KeyScript for Answer {
    fn holds(&self, _core: &AsyncCx, ctx: &KeyCtx<'_>) -> Result<bool, ScriptError> {
        self.asked.set(self.asked.get() + 1);
        assert_eq!(ctx.keys().len(), 1, "it sees the key it is asked for");
        self.answer.clone()
    }

    fn origin(&self) -> SourceLoc {
        SourceLoc {
            file: Arc::from("test.lua"),
            line: 1,
        }
    }
}

#[test]
fn a_c_g_inside_a_predicate_aborts_the_key_and_false_or_an_error_falls_through() {
    let t = Core::new();
    t.commands(&["t.guarded", "t.lower"]);
    t.bind("global", "a", "t.lower");
    let cases = [
        (Ok(true), vec!["t.guarded"]),
        (Ok(false), vec!["t.lower"]),
        (
            Err(ScriptError::Raised {
                kind: ned_base::ErrorKind::InvalidArgument,
                message: Arc::from("boom"),
                traceback: None,
            }),
            vec!["t.lower"],
        ),
        (Err(ScriptError::Interrupted("C-g".into())), vec![]),
    ];
    for (answer, ran) in cases {
        let script = Rc::new(Answer {
            answer,
            asked: Cell::new(0),
        });
        let guarded = Binding::when(
            Binding::command("t.guarded"),
            Predicate::Script(Rc::clone(&script) as Rc<dyn KeyScript>),
        );
        t.setup(|reg| maps::bind(reg, "plain", "a", guarded).expect("a binding"));
        t.keys("a");
        assert_eq!(names(&t.core), ran);
        assert_eq!(script.asked.get(), 1);
    }
}

#[test]
fn a_refused_command_still_ends_the_transients_its_key_ended() {
    let t = Core::new();
    t.commands(&["t.next"]);
    t.writing_command("t.write");
    let menu = t.keymap("menu");
    t.bind("menu", "n", "t.next");
    t.bind("global", "x", "t.write");
    t.read_only();
    let exits = Rc::new(Cell::new(0));
    let id = t
        .core
        .update(|cx| push_transient(cx, counted(menu, &exits)))
        .expect("free");
    t.with_loop(async |l| {
        l.keys("n").await;
        assert_eq!(names(&l.core), ["t.next"]);
        let before = read(&l.core, |ed| ed.route().load());
        l.keys("x").await;
        assert!(names(&l.core).is_empty(), "the buffer is read-only");
        assert!(!read(&l.core, |ed| is_active(ed, id)));
        assert_eq!(exits.get(), 1, "on_exit ran before the next key");
        assert!(read(&l.core, |ed| ed.route().load()) > before, "routing changed");
        l.keys("n").await;
        assert!(names(&l.core).is_empty(), "the menu is gone");
        assert_eq!(exits.get(), 1, "once");
    });
}

#[test]
fn an_interrupt_aborts_only_a_prefix_without_a_matching_binding() {
    let t = Core::new();
    t.commands(&["t.quit", "t.bound", "t.a"]);
    t.bind("global", "C-g", "t.quit");
    t.bind("global", "C-c a", "t.a");
    t.bind("global", "C-c C-g", "t.bound");
    t.bind("global", "C-x 4 b", "t.a");
    t.keys("C-c C-g");
    assert_eq!(names(&t.core), ["t.bound"], "the prefix binding wins");
    t.keys("C-x 4 C-g");
    assert!(
        names(&t.core).is_empty(),
        "an unbound continuation never runs the idle binding"
    );
    t.keys("C-g");
    assert_eq!(names(&t.core), ["t.quit"], "an idle C-g resolves as any key");
    t.keys("C-c a");
    assert_eq!(names(&t.core), ["t.a"], "the prefix works after an aborted one");
}
