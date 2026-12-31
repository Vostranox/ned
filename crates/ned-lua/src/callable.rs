// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Lua hooks run synchronously once the editor borrow ends. Commands run as tasks,
//! except for `each` bodies, which cannot yield.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use mlua::{AnyUserData, FromLuaMulti, Function, IntoLuaMulti, Lua, MultiValue};
use ned_base::{CancelToken, ErrorKind, ScriptRef, ScriptSlots, UnitId};
use ned_core::AsyncCx;
use ned_core::registry::{OwnerClass, RegisterError, Registrar};
use ned_core::value::{ScriptError, ScriptFn, ScriptHost, ScriptTask, SourceLoc, Value};

use crate::interrupt::EntryKind;
use crate::vm::Shared;
use crate::{convert, cx, error, task};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Convention {
    Plain,
    /// A command's `run(cx, ...)`: the command context first.
    Command,
    /// `each(cx, sel, ...)` gets the context and the visited selection.
    Each,
}

#[derive(Clone, Copy)]
enum Owner {
    /// The caller supplies the scope, e.g. an event subscription.
    Inherit,
    /// A user callback must clear any enclosing package for the duration of the call.
    Defined(Option<(UnitId, OwnerClass)>),
}

#[derive(Clone)]
pub struct LuaFn {
    shared: Rc<Shared>,
    func: Function,
    origin: SourceLoc,
    convention: Convention,
    owner: Owner,
    /// All selections in one `each` run share a single `ned.Cx`.
    each_cx: RefCell<Option<AnyUserData>>,
}

impl std::fmt::Debug for LuaFn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LuaFn")
            .field("origin", &self.origin)
            .field("convention", &self.convention)
            .finish_non_exhaustive()
    }
}

impl LuaFn {
    pub(crate) fn new(shared: &Rc<Shared>, func: Function, convention: Convention) -> LuaFn {
        LuaFn {
            shared: Rc::clone(shared),
            origin: origin_of(&func),
            func,
            convention,
            owner: Owner::Inherit,
            each_cx: RefCell::default(),
        }
    }

    /// A package command needs its package on every resume. Work started by a user's
    /// command outlives the configuration that defined it.
    pub(crate) fn command(
        shared: &Rc<Shared>,
        func: Function,
        convention: Convention,
    ) -> mlua::Result<LuaFn> {
        let mut command = Self::new(shared, func, convention);
        command.owner = if let Some(owner) = shared.units.adoption()
            && shared
                .core()?
                .read(|r| crate::unit::package_name(r.editor(), owner.0).is_some())
                .map_err(mlua::Error::external)?
        {
            Owner::Defined(Some(owner))
        } else {
            Owner::Defined(None)
        };
        Ok(command)
    }

    pub(crate) fn function(&self) -> &Function {
        &self.func
    }

    fn args(&self, core: &AsyncCx, args: &[Value]) -> mlua::Result<MultiValue> {
        let lua = self.shared.lua()?;
        let mut values = convert::args_to_lua(&lua, &self.shared, args)?;
        match self.convention {
            Convention::Plain => {}
            Convention::Command => values.push_front(mlua::Value::UserData(
                lua.create_userdata(cx::CommandCx::of(core))?,
            )),
            Convention::Each => {
                values.push_front(mlua::Value::UserData(lua.create_userdata(cx::Sel::start(&lua))?));
                values.push_front(mlua::Value::UserData(self.each_cx(&lua, core)?));
            }
        }
        Ok(values)
    }

    fn each_cx(&self, lua: &Lua, core: &AsyncCx) -> mlua::Result<AnyUserData> {
        let cx = cx::CommandCx::of(core);
        let same = |made: &&AnyUserData| {
            made.borrow::<cx::CommandCx>()
                .is_ok_and(|known| known.same_invocation(&cx))
        };
        if let Some(made) = self.each_cx.borrow().as_ref().filter(same) {
            return Ok(made.clone());
        }
        // Made without the cache borrowed: an allocation may run finalizers, which run Lua.
        let made = lua.create_userdata(cx)?;
        self.each_cx.replace(Some(made.clone()));
        Ok(made)
    }
}

pub(crate) fn call_sync<T>(
    shared: &Rc<Shared>,
    core: &AsyncCx,
    origin: &SourceLoc,
    body: impl FnOnce(&Lua) -> mlua::Result<T>,
) -> Result<T, ScriptError> {
    if core.in_update() {
        return Err(ScriptError::Reentrant {
            origin: origin.clone(),
        });
    }
    let lua = shared.lua().map_err(|err| error::script_error(&err, origin))?;
    let interrupt = Arc::clone(&core.services().interrupt);
    let _busy = interrupt.busy();
    let guard = shared
        .running
        .enter(lua.state(), EntryKind::Sync, Some(core), Some(origin));
    let result = body(&lua);
    let fired = guard.fired();
    drop(guard);
    result.map_err(|err| error::call_error(core, &err, fired, origin))
}

impl ScriptFn for LuaFn {
    fn call(&self, core: &AsyncCx, args: Vec<Value>) -> Result<Value, ScriptError> {
        // `Cx::fire` defers script calls until the editor's mutable borrow ends.
        debug_assert!(
            !core.in_update(),
            "Lua function {} called inside update",
            self.origin
        );
        let _owner = match self.owner {
            Owner::Inherit => None,
            Owner::Defined(owner) => Some(self.shared.units.adopt(owner)),
        };
        let value = call_sync(&self.shared, core, &self.origin, |lua| {
            let result = self
                .args(core, &args)
                .and_then(|args| self.func.call::<mlua::Value>(args));
            match self.convention {
                Convention::Each => {
                    cx::Sel::finish(lua);
                    if let Err(err) = &result {
                        command_error_data(&self.shared, error::data_of(lua, err)?);
                    }
                    result.map_err(error::inside_transaction)
                }
                Convention::Plain | Convention::Command => result,
            }
        })?;
        convert::from_lua(&self.shared, value).map_err(|err| error::script_error(&err, &self.origin))
    }

    fn start(&self, core: &AsyncCx, args: Vec<Value>, cancel: CancelToken) -> ScriptTask {
        let task = task::start(
            &self.shared,
            core,
            &self.func,
            self.args(core, &args),
            cancel,
            self.origin.clone(),
        );
        let shared = Rc::clone(&self.shared);
        let origin = self.origin.clone();
        let convention = self.convention;
        let run = async move {
            let mut task = task?;
            let values = (&mut task).await.inspect_err(|_| {
                if convention == Convention::Command {
                    command_error_data(&shared, task.into_data());
                }
            })?;
            match convention {
                // `CmdResult` carries no value, so skip conversion.
                Convention::Command | Convention::Each => Ok(Value::Nil),
                Convention::Plain => {
                    let first = values.into_iter().next().unwrap_or(mlua::Nil);
                    convert::from_lua(&shared, first).map_err(|err| error::script_error(&err, &origin))
                }
            }
        };
        match self.owner {
            Owner::Inherit => Box::pin(run),
            Owner::Defined(owner) => Box::pin(crate::unit::adopted(Rc::clone(&self.shared), owner, run)),
        }
    }

    fn origin(&self) -> SourceLoc {
        self.origin.clone()
    }
}

fn command_error_data(shared: &Shared, data: mlua::Value) {
    if !data.is_nil() {
        ned_core::command::dispatch::set_script_error_data(|| shared.held.insert(Held::Value(data)));
    }
}

/// A synchronous entry rejects async calls before they start, even inside a task.
pub(crate) fn call_without_yield<R: FromLuaMulti>(
    lua: &Lua,
    func: &Function,
    args: impl IntoLuaMulti,
) -> mlua::Result<R> {
    // A standalone Lua state has no enclosing task to mask.
    let shared = Shared::of(lua).ok();
    let _entry = shared
        .as_ref()
        .map(|shared| shared.running.enter(lua.state(), EntryKind::Sync, None, None));
    func.call(args)
}

pub(crate) fn origin_of(func: &Function) -> SourceLoc {
    let info = func.info();
    SourceLoc {
        file: Arc::from(info.short_src.as_deref().unwrap_or("?")),
        line: info
            .line_defined
            .and_then(|line| u32::try_from(line).ok())
            .unwrap_or(0),
    }
}

pub(crate) enum Held {
    Function(Rc<LuaFn>),
    Value(mlua::Value),
}

/// Generations keep stale `ScriptRef`s from reaching reused slots. Releases can arrive
/// from any thread and are collected on the core thread.
#[derive(Default)]
pub(crate) struct Slots(RefCell<ScriptSlots<Held>>);

impl Slots {
    pub(crate) fn clear(&self) {
        drop(self.0.take());
    }

    /// Dropping the last `ScriptRef` queues the slot for release.
    pub(crate) fn insert(&self, value: Held) -> ScriptRef {
        self.0.borrow_mut().insert(value)
    }

    pub(crate) fn function(&self, r: &ScriptRef) -> Option<Rc<dyn ScriptFn>> {
        match self.0.borrow().get(r)? {
            Held::Function(f) => Some(Rc::clone(f) as Rc<dyn ScriptFn>),
            Held::Value(_) => None,
        }
    }

    pub(crate) fn value(&self, r: &ScriptRef) -> Option<mlua::Value> {
        match self.0.borrow().get(r)? {
            Held::Function(f) => Some(mlua::Value::Function(f.function().clone())),
            Held::Value(v) => Some(v.clone()),
        }
    }

    pub(crate) fn collect(&self) -> usize {
        let mut released = Vec::new();
        let freed = self.0.borrow_mut().collect_released(|held| released.push(held));
        // Dropped outside the table's borrow: a value's drop may release more references.
        drop(released);
        freed
    }

    pub(crate) fn len(&self) -> usize {
        self.0.borrow().len()
    }
}

pub(crate) struct LuaHost(Rc<Shared>);

impl LuaHost {
    pub(crate) fn new(shared: Rc<Shared>) -> Self {
        LuaHost(shared)
    }
}

impl ScriptHost for LuaHost {
    fn function(&self, r: &ScriptRef) -> Option<Rc<dyn ScriptFn>> {
        self.0.held.function(r)
    }

    fn eval(&self, core: &AsyncCx, name: &str, source: &str) -> Result<Value, ScriptError> {
        let origin = SourceLoc {
            file: Arc::from(name),
            line: 1,
        };
        if core.in_update() {
            return Err(ScriptError::Reentrant { origin });
        }
        let vm = crate::Vm::of(core).ok_or_else(|| ScriptError::Raised {
            kind: ErrorKind::Unsupported,
            message: Arc::from("the editor has no Lua VM"),
            traceback: None,
        })?;
        let values = crate::unit::evaluate(vm.lua(), core, name, source.as_bytes())
            .map_err(|err| error::call_error(core, &err, false, &origin))?;
        let first = values.into_iter().next().unwrap_or(mlua::Value::Nil);
        convert::from_lua(&self.0, first).map_err(|err| error::script_error(&err, &origin))
    }

    fn compiles(&self, core: &AsyncCx, source: &str) -> bool {
        crate::Vm::of(core)
            .is_none_or(|vm| crate::unit::compile(vm.lua(), "compiles", source.as_bytes()).is_ok())
    }
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
