// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

mod common;

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

use common::harness;
use ned_core::cx::AsyncCx;
use ned_core::runtime::{MAX_DEPTH, ScriptCall};
use ned_core::value::{ScriptError, ScriptFn, ScriptTask, SourceLoc, Value};

struct Recursive {
    calls: Rc<Cell<u32>>,
    failure: Rc<RefCell<Option<ScriptError>>>,
    me: RefCell<Weak<Recursive>>,
}

impl ScriptFn for Recursive {
    fn call(&self, core: &AsyncCx, _args: Vec<Value>) -> Result<Value, ScriptError> {
        self.calls.set(self.calls.get() + 1);
        let Some(me) = self.me.borrow().upgrade() else {
            return Ok(Value::Nil);
        };
        let failure = Rc::clone(&self.failure);
        let deferred = core.update(move |cx| {
            cx.defer(ScriptCall {
                cb: me,
                args: Vec::new(),
                then: Some(Box::new(move |_cx, result| {
                    if let Err(err) = result {
                        failure.borrow_mut().get_or_insert(err);
                    }
                })),
            });
        });
        deferred.map(|()| Value::Nil).map_err(|_| ScriptError::Reentrant {
            origin: self.origin(),
        })
    }

    fn start(&self, _core: &AsyncCx, _args: Vec<Value>, _cancel: ned_base::CancelToken) -> ScriptTask {
        Box::pin(async { Ok(Value::Nil) })
    }

    fn origin(&self) -> SourceLoc {
        SourceLoc {
            file: "recursive.lua".into(),
            line: 3,
        }
    }
}

#[test]
fn deferred_calls_nest_at_most_sixteen_deep() {
    let mut h = harness();
    let script = Rc::new(Recursive {
        calls: Rc::new(Cell::new(0)),
        failure: Rc::new(RefCell::new(None)),
        me: RefCell::new(Weak::new()),
    });
    *script.me.borrow_mut() = Rc::downgrade(&script);
    let cb: Rc<dyn ScriptFn> = Rc::clone(&script) as Rc<dyn ScriptFn>;
    h.update(move |cx| {
        cx.defer(ScriptCall {
            cb,
            args: Vec::new(),
            then: None,
        });
    });
    assert_eq!(script.calls.get(), MAX_DEPTH, "16 nested drains run");
    let failure = script.failure.borrow().clone();
    assert_eq!(
        failure,
        Some(ScriptError::DepthExceeded {
            origin: SourceLoc {
                file: "recursive.lua".into(),
                line: 3,
            },
        }),
        "the 17th fails, naming the callback"
    );
    h.type_text("ok");
    assert_eq!(h.buffer("scratch"), "ok", "the editor keeps working");
}
