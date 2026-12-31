// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Defer the first script hook and all subsequent hooks to preserve order across languages.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::Arc;

use ned_base::CancelToken;

use crate::command::def::CmdError;
use crate::cx::{AsyncCx, Cx};
use crate::runtime::{ScriptCall, Then};
use crate::value::{Callback, ScriptError, ScriptFn, ScriptTask, SourceLoc, Value};

/// Runs inline if no hooks were deferred, otherwise in the last hook's continuation.
pub type Resume = Box<dyn FnOnce(&mut Cx<'_>)>;

pub struct Hook {
    pub(crate) callback: Callback,
    pub(crate) args: Vec<Value>,
    pub(crate) then: Then,
}

impl Hook {
    pub fn noted(callback: Callback, args: Vec<Value>, what: Arc<str>, errors: &HookErrors) -> Hook {
        let errors = errors.clone();
        Hook {
            callback,
            args,
            then: Box::new(move |cx, result| errors.note(cx, &what, result)),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub enum HookErrors {
    #[default]
    Report,
    /// Return the first failure to the script after `update` and report the rest.
    Collect(Rc<RefCell<Option<ScriptError>>>),
}

impl HookErrors {
    pub fn collect() -> HookErrors {
        HookErrors::Collect(Rc::new(RefCell::new(None)))
    }

    pub fn take(&self) -> Option<ScriptError> {
        match self {
            HookErrors::Report => None,
            HookErrors::Collect(slot) => slot.borrow_mut().take(),
        }
    }

    pub(crate) fn note(&self, cx: &mut Cx<'_>, what: &str, result: Result<Value, ScriptError>) {
        let Err(err) = result else {
            return;
        };
        if let HookErrors::Collect(slot) = self
            && slot.borrow().is_none()
        {
            *slot.borrow_mut() = Some(err);
            return;
        }
        cx.editor().report_error(what, &CmdError::from(err));
    }
}

pub fn run_hooks(cx: &mut Cx<'_>, mut hooks: VecDeque<Hook>, resume: Resume) {
    while hooks
        .front()
        .is_some_and(|h| matches!(h.callback, Callback::Rust(_)))
        && let Some(hook) = hooks.pop_front()
    {
        cx.fire(&hook.callback, hook.args, Some(hook.then));
    }
    let Some(last) = hooks.pop_back() else {
        resume(cx);
        return;
    };
    for hook in hooks {
        defer(cx, &hook.callback, hook.args, hook.then);
    }
    let Hook { callback, args, then } = last;
    let rest: Then = Box::new(move |cx, result| {
        then(cx, result);
        resume(cx);
    });
    defer(cx, &callback, args, rest);
}

/// Wait for the editor borrow to end so a script can borrow it again.
pub(crate) fn defer(cx: &mut Cx<'_>, callback: &Callback, args: Vec<Value>, then: Then) {
    let cb: Rc<dyn ScriptFn> = match callback {
        Callback::Script(script) => Rc::clone(script),
        rust @ Callback::Rust(_) => Rc::new(LateRust(rust.clone())),
    };
    cx.defer(ScriptCall {
        cb,
        args,
        then: Some(then),
    });
}

/// Deferred Rust hooks need their own `update` and `Cx::fire`'s panic handling.
struct LateRust(Callback);

impl ScriptFn for LateRust {
    fn call(&self, core: &AsyncCx, args: Vec<Value>) -> Result<Value, ScriptError> {
        let slot = Rc::new(RefCell::new(None));
        let out = Rc::clone(&slot);
        core.update(|cx| {
            cx.fire(
                &self.0,
                args,
                Some(Box::new(move |_, result| *out.borrow_mut() = Some(result))),
            );
        })
        .map_err(|err| ScriptError::Reentrant {
            origin: SourceLoc::of(err.at),
        })?;
        slot.take().unwrap_or(Ok(Value::Nil))
    }

    fn start(&self, core: &AsyncCx, args: Vec<Value>, _cancel: CancelToken) -> ScriptTask {
        let (late, core) = (LateRust(self.0.clone()), core.clone());
        Box::pin(async move { late.call(&core, args) })
    }

    fn origin(&self) -> SourceLoc {
        SourceLoc {
            file: Arc::from("(Rust)"),
            line: 0,
        }
    }
}
