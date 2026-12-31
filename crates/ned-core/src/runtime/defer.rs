// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Deferred scripts run without an editor borrow and cannot yield. Continuations get a fresh `update`.
//! Take the whole queue before calling a script so a nested drain runs only its own deferrals.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;

use ned_base::budget::{self, SpanId};

use crate::command::def::CmdError;
use crate::cx::{AsyncCx, Cx};
use crate::registry::{RegisterError, Registrar};
use crate::value::{ScriptError, ScriptFn, Value};

pub const MAX_DEPTH: u32 = 16;

pub type Then = Box<dyn FnOnce(&mut Cx<'_>, Result<Value, ScriptError>)>;

pub struct ScriptCall {
    pub cb: Rc<dyn ScriptFn>,
    pub args: Vec<Value>,
    pub then: Option<Then>,
}

impl std::fmt::Debug for ScriptCall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScriptCall")
            .field("origin", &self.cb.origin())
            .field("args", &self.args)
            .field("then", &self.then.is_some())
            .finish()
    }
}

#[derive(Default)]
pub(crate) struct ScriptQueue {
    pub(crate) calls: RefCell<VecDeque<ScriptCall>>,
    pub(crate) depth: Cell<u32>,
}

impl ScriptQueue {
    pub(crate) fn push(&self, call: ScriptCall) {
        self.calls.borrow_mut().push_back(call);
    }

    fn take(&self) -> VecDeque<ScriptCall> {
        std::mem::take(&mut *self.calls.borrow_mut())
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.calls.borrow().is_empty()
    }

    /// Drops the calls of an `update` that panicked: they belonged to work that was rolled back.
    pub(crate) fn discard(&self) {
        self.calls.borrow_mut().clear();
    }
}

struct DepthGuard<'a> {
    depth: &'a Cell<u32>,
    previous: u32,
}

impl Drop for DepthGuard<'_> {
    fn drop(&mut self) {
        self.depth.set(self.previous);
    }
}

pub(crate) fn drain(core: &AsyncCx) {
    let queue = &core.0.rt.scripts;
    let calls = queue.take();
    if calls.is_empty() {
        return;
    }
    let depth = queue.depth.get();
    if depth >= MAX_DEPTH {
        calls.into_iter().for_each(|call| fail_too_deep(core, call));
        return;
    }
    queue.depth.set(depth + 1);
    let _restore = DepthGuard {
        depth: &queue.depth,
        previous: depth,
    };
    for call in calls {
        let span = budget::span(SpanId::LuaCallback);
        let result = call.cb.call(core, call.args);
        drop(span);
        finish(core, call.cb.as_ref(), call.then, result);
    }
}

fn finish(core: &AsyncCx, cb: &dyn ScriptFn, then: Option<Then>, result: Result<Value, ScriptError>) {
    match then {
        Some(then) => core.update_unborrowed(|cx| then(cx, result)),
        None => {
            if let Err(err) = result {
                let origin = cb.origin();
                core.update_unborrowed(|cx| {
                    cx.editor()
                        .report_error(&origin.to_string(), &CmdError::from(err));
                });
            }
        }
    }
}

/// Draining the continuation's deferrals here would let a hook chain recurse past the limit.
fn fail_too_deep(core: &AsyncCx, call: ScriptCall) {
    let err = ScriptError::DepthExceeded {
        origin: call.cb.origin(),
    };
    match call.then {
        Some(then) => {
            core.update_undrained(|cx| then(cx, Err(err)));
            for dropped in core.0.rt.scripts.take() {
                let err = ScriptError::DepthExceeded {
                    origin: dropped.cb.origin(),
                };
                core.update_undrained(|cx| {
                    cx.editor().report_error("deferred hook", &CmdError::from(err));
                });
            }
        }
        None => core.update_undrained(|cx| {
            cx.editor().report_error("deferred hook", &CmdError::from(err));
        }),
    }
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
