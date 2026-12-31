// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod common;

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use common::{buffer_id, define, harness};
use futures_util::future::LocalBoxFuture;
use ned_app::headless::Harness;
use ned_base::{CallerId, CancelToken, FrameId};
use ned_core::command::dispatch::{ResolvedCall, run_outermost_with};
use ned_core::command::{
    Args, CmdError, CmdFlags, CmdResult, Handler, Invocation, InvokeOrigin, Prefix, cancellable, kbd_macro,
};
use ned_core::cx::AsyncCx;
use ned_core::keymap::{Binding, KeySeq};
use ned_core::registry::{OwnerClass, Registrar};
use ned_core::runtime::waits::{self, Ended, Wait};
use ned_core::server;
use ned_display::{InputEvent, InputOrigin, KeyInput, KeyboardOpts, UiMsg, chord_of};
use ned_text::{Selection, SelectionSet};

/// The names of the requests taken back so far, in order.
type Taken = Rc<RefCell<Vec<&'static str>>>;

/// `None` lets any frame cancel the request.
fn wait_in(h: &mut Harness, frame: Option<FrameId>, name: &'static str, taken: &Taken) {
    let taken = Rc::clone(taken);
    h.update(|cx| {
        let ed = cx.editor();
        let shown = ed.focused_frame().expect("a frame");
        let view = ed.focused_view(shown).expect("a window");
        let key = waits::key(ed, view);
        waits::push(
            cx,
            Wait {
                frame,
                source: name,
                text: Some(format!("Waiting for {name}")),
                key,
                ended: Rc::new(move |_, why| {
                    assert_eq!(why, Ended::TakenBack);
                    taken.borrow_mut().push(name);
                    true
                }),
            },
        )
    });
}

fn focused(h: &mut Harness) -> FrameId {
    h.update(|cx| cx.editor().focused_frame().expect("a frame"))
}

fn wait(h: &mut Harness, name: &'static str, taken: &Taken) {
    let frame = focused(h);
    wait_in(h, Some(frame), name, taken);
}

fn generation(h: &Harness) -> u64 {
    h.core().services().interrupt.quit.get()
}

fn bind_quit(h: &mut Harness, key: &'static str) {
    h.update(|cx| {
        let ed = cx.editor();
        let unit = ed.units.open("test-quit");
        let mut reg = Registrar::new(ed, unit, OwnerClass::User);
        reg.bind("global", key, Binding::command("keyboard.quit_dwim"))
            .expect("the key binds");
    });
}

#[test]
fn a_press_takes_back_the_newest_wait_and_the_next_press_the_one_before() {
    let mut h = harness();
    let taken = Taken::default();
    for name in ["first", "second", "third"] {
        wait(&mut h, name, &taken);
    }
    let before = generation(&h);
    // Both are typed before the core runs: one input batch.
    h.keys("C-g C-g");
    assert_eq!(*taken.borrow(), ["third", "second"]);
    h.keys("C-g");
    assert_eq!(*taken.borrow(), ["third", "second", "first"]);
    assert_eq!(
        generation(&h),
        before,
        "a press the stack took stops nothing else"
    );
    h.keys("C-g");
    assert_eq!(generation(&h), before + 1, "with nothing waiting it is a quit");
}

#[test]
fn a_press_that_leaves_something_open_takes_back_no_wait() {
    let mut h = harness();
    bind_quit(&mut h, "<f12>");
    h.type_text("one two one");
    let taken = Taken::default();
    wait(&mut h, "request", &taken);
    // Search binds its own quit key. The second search uses a key bound only in the global map.
    for keys in [
        "M-x C-g",
        "C-r o C-g",
        "C-r o <f12>",
        "C-x C-g",
        "C-u C-g",
        "C-x ( C-g",
    ] {
        h.keys(keys);
        h.settle();
        assert!(taken.borrow().is_empty(), "{keys}");
    }
    assert!(
        !h.update(|cx| kbd_macro::recording(cx.editor())),
        "the definition ended"
    );
    h.update(|cx| {
        let ed = cx.editor();
        let view = ed
            .focused_view(ed.focused_frame().expect("a frame"))
            .expect("a window");
        ed.views[view].sels = SelectionSet::new(0);
        ed.views[view].sels.add(Selection::at(4));
    });
    h.keys("C-g");
    assert!(taken.borrow().is_empty(), "it left the extra cursor");
    h.keys("<f12>");
    assert_eq!(
        *taken.borrow(),
        ["request"],
        "nothing is open: any key of the command does"
    );
}

#[test]
fn a_press_in_another_frame_reaches_only_its_frame() {
    let mut h = harness();
    let scratch = buffer_id(&h, "scratch");
    let first = focused(&mut h);
    let second = h.update(|cx| cx.editor().create_frame(scratch, (640, 480), 1.0));
    let taken = Taken::default();
    wait_in(&mut h, None, "anywhere", &taken);
    wait_in(&mut h, Some(first), "here", &taken);
    let focus = |h: &mut Harness, frame, focused| {
        h.send(UiMsg::Input(InputEvent::Focus { frame, focused }));
    };
    focus(&mut h, first, false);
    focus(&mut h, second, true);
    h.keys("C-g");
    assert_eq!(
        *taken.borrow(),
        ["anywhere"],
        "the newer one waits in the other frame"
    );
    h.keys("C-g");
    assert_eq!(taken.borrow().len(), 1);
    focus(&mut h, second, false);
    focus(&mut h, first, true);
    h.keys("C-g");
    assert_eq!(*taken.borrow(), ["anywhere", "here"]);
}

#[test]
fn a_request_moves_to_the_focused_frame_when_its_own_goes() {
    let mut h = harness();
    let scratch = buffer_id(&h, "scratch");
    let first = focused(&mut h);
    let taken = Taken::default();
    let second = h.update(|cx| {
        let second = cx.editor().create_frame(scratch, (640, 480), 1.0);
        server::focus_frame(cx.editor(), second);
        second
    });
    wait(&mut h, "older", &taken);
    wait_in(&mut h, Some(first), "newer", &taken);
    h.advance(Duration::from_millis(200));
    h.update(|cx| server::close_frame(cx, second).expect("closed"));
    assert_eq!(focused(&mut h), first);
    h.keys("C-g C-g");
    assert_eq!(*taken.borrow(), ["newer", "older"]);
}

fn call(core: &AsyncCx, name: &str, origin: InvokeOrigin) -> ResolvedCall {
    core.read(|r| {
        let ed = r.editor();
        let frame = ed.focused_frame().expect("a frame");
        ResolvedCall {
            command: ed.reg.commands.id(name).expect("the command"),
            keys: KeySeq::Keys(Default::default()),
            origin,
            input: InputOrigin::Interactive,
            args: None,
            prefix: Some(Prefix::None),
            shift_translated: false,
            frame,
            view: ed.focused_view(frame).expect("a window"),
            press: None,
        }
    })
    .expect("free")
}

#[test]
fn a_key_that_went_to_a_program_takes_back_no_wait() {
    let mut h = harness();
    bind_quit(&mut h, "ESC");
    let taken = Taken::default();
    wait(&mut h, "request", &taken);
    let key = KeyInput::spec("ESC").remove(0);
    let chord = chord_of(&key, &KeyboardOpts::default()).expect("a chord");
    h.send(UiMsg::Input(InputEvent::Key {
        seq: ned_base::InputSeq(1 << 40),
        key,
        chord,
        interrupt: None,
        bypassed: true,
        origin: InputOrigin::Interactive,
    }));
    assert!(taken.borrow().is_empty());
}

fn until_cancelled(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let sleep = core.sleep_until(core.services().clock.now() + Duration::from_secs(9));
        cancellable(&inv.cancel, sleep).await
    })
}

#[test]
fn a_callers_own_cancel_is_no_quit_in_either_order() {
    let mut h = harness();
    let wait = Handler::Async(until_cancelled);
    define(&mut h, "test.wait", wait, CmdFlags::empty(), "<f9>");
    for (quits, cancels) in [(false, true), (true, true), (true, false)] {
        let outcome = h
            .run("caller", move |core| async move {
                let caller = CancelToken::detached();
                let api = InvokeOrigin::Api(CallerId::default());
                let asked = call(&core, "test.wait", api);
                let mut run = std::pin::pin!(run_outermost_with(&core, asked, &caller));
                assert!(futures_util::poll!(run.as_mut()).is_pending());
                core.idle().await;
                if quits {
                    core.services().interrupt.quit.bump();
                }
                if cancels {
                    caller.cancel();
                }
                run.await
            })
            .expect("it ended");
        let expected = if cancels {
            CmdError::Cancelled
        } else {
            CmdError::Quit
        };
        assert_eq!(
            format!("{:?}", outcome.map(drop)),
            format!("{:?}", Err::<(), _>(expected)),
            "quit {quits}, cancelled {cancels}"
        );
    }
}
