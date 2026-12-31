// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use ned_base::{CancelToken, InterruptReason, InterruptState, QuitGen};

#[test]
fn a_quit_offer_lets_a_detached_tree_hear_only_later_quits() {
    let quit = Arc::new(QuitGen::new());
    let invocation = CancelToken::quit_scoped(&quit);
    let job = invocation.child();
    let shielded = invocation.child();
    shielded.detach();
    invocation.detach();
    quit.bump();
    let offer = job.offer_quit().expect("a quit-scoped tree");
    assert!(
        !invocation.is_cancelled() && !job.is_cancelled(),
        "a quit while detached stays ignored"
    );
    let second = invocation.offer_quit().expect("a quit-scoped tree");
    drop(second);
    quit.bump();
    assert!(
        invocation.is_cancelled() && job.is_cancelled(),
        "the remaining offer still holds the root"
    );
    assert!(
        !shielded.is_cancelled(),
        "a child detached on its own stays detached"
    );
    drop(offer);
    assert!(job.is_cancelled(), "a quit heard during the offer stays");
    assert!(
        CancelToken::detached().child().offer_quit().is_none(),
        "only quit-scoped trees take offers"
    );
}

#[test]
fn a_quit_once_seen_stays_for_the_token_and_its_children() {
    let quit = Arc::new(QuitGen::new());
    let invocation = CancelToken::quit_scoped(&quit);
    let survivor = invocation.child();
    survivor.detach();
    let job = invocation.child();
    quit.bump();
    assert!(job.is_cancelled());
    job.detach();
    invocation.detach();
    assert!(invocation.is_cancelled());
    assert!(job.is_cancelled());
    assert!(job.child().is_cancelled());
    assert!(!survivor.is_cancelled());
}

#[derive(Default)]
struct Wakes(AtomicUsize);

impl std::task::Wake for Wakes {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

#[test]
fn cancelled_resolves_for_cancellations_before_and_during_the_wait() {
    let wakes = Arc::new(Wakes::default());
    let waker = std::task::Waker::from(wakes.clone());
    let mut cx = std::task::Context::from_waker(&waker);
    let early = CancelToken::detached();
    early.cancel();
    assert!(std::pin::pin!(early.cancelled()).poll(&mut cx).is_ready());
    let quit = Arc::new(QuitGen::new());
    let scoped = CancelToken::quit_scoped(&quit).child();
    let mut waiter = std::pin::pin!(scoped.cancelled());
    assert!(waiter.as_mut().poll(&mut cx).is_pending());
    quit.bump();
    assert!(wakes.0.load(Ordering::SeqCst) > 0);
    assert!(waiter.poll(&mut cx).is_ready());
}

#[test]
fn busy_guards_nest_and_the_outermost_clears_a_fired_interrupt() {
    let state = InterruptState::default();
    assert!(!state.is_busy());
    assert_eq!(state.busy_for(), None);

    let batch = state.busy();
    assert_eq!(batch.depth(), 1);
    {
        let task_poll = state.busy();
        assert_eq!(task_poll.depth(), 2);
        let script = state.busy();
        assert_eq!(script.depth(), 3);
        assert_eq!(state.on_quit_key(), Some(1));
        assert!(state.fired());
    }
    assert!(state.is_busy(), "an inner guard's drop leaves the core busy");
    assert!(
        state.fired(),
        "an inner guard's drop leaves the interrupt pending"
    );
    drop(batch);
    assert!(!state.is_busy());
    assert!(!state.fired(), "the outermost drop clears the interrupt");
}

#[test]
fn c_g_fires_only_when_something_runs_or_holds_the_gate() {
    let state = InterruptState::default();
    let signals = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&signals);
    assert!(state.install_signal(Box::new(move || {
        count.fetch_add(1, Ordering::SeqCst);
    })));
    assert!(!state.install_signal(Box::new(|| {})), "the first signal wins");

    let token = CancelToken::quit_scoped(&state.quit);
    assert_eq!(state.on_quit_key(), None, "idle: the key runs keyboard.quit_dwim");
    assert!(!token.is_cancelled());

    state.set_gate_held(true);
    assert_eq!(state.on_quit_key(), Some(1));
    assert!(token.is_cancelled(), "a held gate's awaits resolve cancelled");
    assert!(!state.fired(), "nothing runs, so the Lua hook is not armed");
    assert_eq!(signals.load(Ordering::SeqCst), 0);
    state.set_gate_held(false);

    let busy = state.busy();
    assert_eq!(state.on_quit_key(), Some(2));
    assert!(state.fired());
    assert_eq!(signals.load(Ordering::SeqCst), 1);
    assert_eq!(state.last_interrupt().unwrap().reason, InterruptReason::User);
    drop(busy);
}

#[test]
fn a_token_is_either_cancelled_or_committed() {
    let done = CancelToken::detached();
    assert!(done.commit());
    done.cancel();
    assert!(!done.is_cancelled(), "its work happened");
    assert!(!done.child().is_cancelled());
    assert!(done.commit(), "committing again changes nothing");

    let stopped = CancelToken::detached();
    stopped.cancel();
    assert!(!stopped.commit());
    assert!(stopped.is_cancelled());

    let parent = CancelToken::detached();
    let child = parent.child();
    parent.cancel();
    assert!(!child.commit(), "an ancestor counts");
    assert!(CancelToken::never().commit());
}
