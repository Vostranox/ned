// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use std::cell::Cell;
use std::rc::Rc;

use ned_app::headless::{Harness, HarnessOpts};
use ned_core::registry::{OwnerClass, Registrar};
use ned_core::session::recipe;

fn lua(h: &mut Harness, source: &str) {
    let source = source.to_owned();
    h.run("lua", |core| async move {
        let vm = ned_lua::Vm::of(&core).expect("the VM");
        vm.eval(&core, "test", &source).expect("runs");
    })
    .expect("evaluated");
    h.settle();
}

#[test]
fn a_cancelled_lua_restore_leaves_a_buffer_to_try_again() {
    let mut h = Harness::new(HarnessOpts {
        files: vec![("work.txt".into(), "the file\n".into())],
        ..HarnessOpts::default()
    })
    .expect("editor");
    h.keys("C-x C-f work.txt RET").settle();
    lua(&mut h, "ned.spawn(function() saved = ned.session.save() end)");
    lua(
        &mut h,
        "assert(saved) ned.spawn(function() ned.buffer.get('work.txt'):kill() end)",
    );
    let waiting = Rc::new(Cell::new(false));
    let ready = Rc::new(Cell::new(false));
    let resumed = Rc::new(Cell::new(false));
    let slow = h.update(|cx| {
        let ed = cx.editor();
        let mut file = recipe::by_kind(ed, recipe::FILE).expect("file recipe");
        let started = Rc::clone(&waiting);
        let ready = Rc::clone(&ready);
        let resumed = Rc::clone(&resumed);
        file.restore = Rc::new(move |_, _| {
            started.set(true);
            let ready = Rc::clone(&ready);
            let resumed = Rc::clone(&resumed);
            Box::pin(std::future::poll_fn(move |_| {
                if ready.get() {
                    resumed.set(true);
                }
                std::task::Poll::Pending
            }))
        });
        let unit = ed.units.open("slow-file");
        recipe::define(&mut Registrar::new(ed, unit, OwnerClass::User), file)
    });
    lua(&mut h, "task = ned.spawn(function() ned.session.restore() end)");
    assert!(waiting.get(), "{}", h.screen());

    // The lookup and the cancellation are ready in the same turn.
    ready.set(true);
    lua(&mut h, "task:cancel()");
    assert!(
        !resumed.get(),
        "the recipe must not start a program after cancellation"
    );
    let text = h.buffer("work.txt");
    assert!(text.contains("Could not restore work.txt: stopped"), "{text}");

    h.update(|cx| recipe::remove(cx.editor(), slow));
    h.keys("M-x session.retry_restore RET").settle();
    assert_eq!(h.buffer("work.txt"), "the file\n");
}
