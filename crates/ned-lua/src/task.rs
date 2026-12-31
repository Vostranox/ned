// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Use a fresh coroutine for each task. A hook error can leave hooks disabled on the
//! coroutine it kills. The prelude's `xpcall` unwinds `<close>` handlers while they
//! can still be interrupted.

use std::cell::Cell;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use futures_util::future::{BoxFuture, LocalBoxFuture};
use mlua::thread::AsyncThread;
use mlua::{Function, Lua, MultiValue, Table, Thread};
use ned_base::CancelToken;
use ned_core::AsyncCx;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::{ScriptError, SourceLoc};

use crate::error;
use crate::interrupt::EntryKind;
use crate::vm::Shared;

/// Grace period from the first poll that sees cancellation, giving Lua time to unwind.
pub const ABORT_AFTER: Duration = Duration::from_secs(2);

/// A task waits on one command at a time. The coroutine only borrows it, so even a Lua reference
/// to a suspended coroutine cannot keep a cancelled task's command alive.
pub(crate) type PendingCommand = Cell<Option<LocalBoxFuture<'static, mlua::Result<()>>>>;

pub(crate) struct LuaTask {
    shared: Rc<Shared>,
    thread: Thread,
    run: AsyncThread<MultiValue>,
    command: Rc<PendingCommand>,
    core: AsyncCx,
    cancel: CancelToken,
    origin: SourceLoc,
    /// A coroutine that has entered Lua gets a chance to unwind on cancellation.
    started: bool,
    cancelled: Option<BoxFuture<'static, ()>>,
    grace: Option<BoxFuture<'static, ()>>,
    /// The `err.data` of the error the task ended with, which a [`ScriptError`] does not carry.
    data: mlua::Value,
}

impl LuaTask {
    pub(crate) fn new(
        shared: &Rc<Shared>,
        core: &AsyncCx,
        func: &Function,
        mut args: MultiValue,
        cancel: CancelToken,
        origin: SourceLoc,
    ) -> mlua::Result<LuaTask> {
        let lua = shared.lua()?;
        let main = shared
            .task_main
            .get()
            .ok_or_else(|| mlua::Error::runtime("the coroutine prelude has not run"))?;
        let thread = lua.create_thread(main.clone())?;
        args.push_front(mlua::Value::Function(func.clone()));
        let run = thread.clone().into_async::<MultiValue>(args)?;
        let token = cancel.clone();
        Ok(LuaTask {
            shared: Rc::clone(shared),
            thread,
            run,
            command: Rc::default(),
            core: core.clone(),
            cancel,
            origin,
            started: false,
            cancelled: Some(Box::pin(async move { token.cancelled().await })),
            grace: None,
            data: mlua::Nil,
        })
    }

    pub(crate) fn into_data(self) -> mlua::Value {
        self.data
    }

    /// Register our own wake-ups for cancellation and the grace deadline in case the
    /// pending call ignores the token.
    fn grace_over(&mut self, cx: &mut Context<'_>) -> bool {
        if let Some(cancelled) = &mut self.cancelled {
            if cancelled.as_mut().poll(cx).is_pending() {
                return false;
            }
            self.cancelled = None;
        }
        let clock = &self.core.services().clock;
        let grace = self
            .grace
            .get_or_insert_with(|| clock.sleep_until(clock.now() + ABORT_AFTER));
        grace.as_mut().poll(cx).is_ready()
    }

    /// Reset from a borrow-free poll, never from `Drop`. Pending `<close>` handlers
    /// run during reset and must remain interruptible.
    fn abort(&self) {
        drop(self.command.take());
        let closed = self.shared.lua().and_then(|lua| {
            let spare = lua.create_function(|_, ()| Ok(()))?;
            let guard = self.shared.running.enter(
                self.thread.state(),
                EntryKind::Task(self.cancel.clone(), Rc::downgrade(&self.command)),
                Some(&self.core),
                Some(&self.origin),
            );
            let reset = self.thread.reset(spare);
            drop(guard);
            reset
        });
        if let Err(err) = closed {
            tracing::debug!(target: "ned_lua", "{}: closing an aborted task: {err}", self.origin);
        }
    }
}

impl Future for LuaTask {
    type Output = Result<MultiValue, ScriptError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = &mut *self;
        if !this.started && this.cancel.is_cancelled() {
            return Poll::Ready(Err(ScriptError::Cancelled));
        }
        this.started = true;
        let interrupt = Arc::clone(&this.core.services().interrupt);
        let _busy = interrupt.busy();
        if this.grace_over(cx) {
            this.abort();
            return Poll::Ready(Err(ScriptError::Cancelled));
        }
        let guard = this.shared.running.enter(
            this.thread.state(),
            EntryKind::Task(this.cancel.clone(), Rc::downgrade(&this.command)),
            Some(&this.core),
            Some(&this.origin),
        );
        let polled = Pin::new(&mut this.run).poll(cx);
        let fired = guard.fired();
        drop(guard);
        polled.map_err(|err| {
            this.data = this
                .shared
                .lua()
                .and_then(|lua| error::data_of(&lua, &err))
                .unwrap_or_default();
            error::call_error(&this.core, &err, fired, &this.origin)
        })
    }
}

pub(crate) fn start(
    shared: &Rc<Shared>,
    core: &AsyncCx,
    func: &Function,
    args: mlua::Result<MultiValue>,
    cancel: CancelToken,
    origin: SourceLoc,
) -> Result<LuaTask, ScriptError> {
    args.and_then(|args| LuaTask::new(shared, core, func, args, cancel, origin.clone()))
        .map_err(|err| error::script_error(&err, &origin))
}

/// The prelude forwards mlua's pending signal from nested coroutines to the task.
pub(crate) fn internals(lua: &Lua, ned: &Table) -> mlua::Result<()> {
    let pending = Lua::poll_pending();
    ned.set(
        "__is_pending",
        lua.create_function(move |_, value: mlua::Value| {
            Ok(matches!(value, mlua::Value::LightUserData(v) if v == pending))
        })?,
    )
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

/// Each suspended future owns one registration, even when several use the same waker.
#[derive(Default)]
pub(crate) struct Waiters(
    std::cell::RefCell<slotmap::SlotMap<slotmap::DefaultKey, Option<std::task::Waker>>>,
);

pub(crate) struct Wait<'a>(&'a Waiters, slotmap::DefaultKey);

impl Waiters {
    pub(crate) fn register(&self) -> Wait<'_> {
        Wait(self, self.0.borrow_mut().insert(None))
    }

    pub(crate) fn wake(&self) {
        let ready: Vec<_> = self
            .0
            .borrow_mut()
            .values_mut()
            .filter_map(Option::take)
            .collect();
        for waker in ready {
            waker.wake();
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.borrow().is_empty()
    }
}

impl Wait<'_> {
    pub(crate) fn pending<T>(&self, cx: &Context<'_>) -> Poll<T> {
        self.0.0.borrow_mut()[self.1] = Some(cx.waker().clone());
        Poll::Pending
    }
}

impl Drop for Wait<'_> {
    fn drop(&mut self) {
        self.0.0.borrow_mut().remove(self.1);
    }
}

#[cfg(test)]
#[test]
fn a_wait_replaces_its_waker_and_releases_it_on_drop() {
    let waiters = Waiters::default();
    let wait = waiters.register();
    let waker = futures_util::task::noop_waker();
    let cx = Context::from_waker(&waker);
    for _ in 0..10 {
        assert!(wait.pending::<()>(&cx).is_pending());
    }
    assert_eq!(waiters.0.borrow().len(), 1);
    drop(wait);
    assert!(waiters.is_empty());
}
