// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! One Lua VM per editor. Lua closures must obtain `AsyncCx` from the current entry
//! so they don't keep the editor alive between calls.

use std::cell::OnceCell;
use std::rc::Rc;
use std::sync::Arc;

use mlua::chunk::ChunkMode;
use mlua::{Function, Lua, LuaOptions, StdLib, Table, WeakLua};
use ned_base::ScriptRef;
use ned_core::AsyncCx;
use ned_core::cx::Cx;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::syntax::languages::PacksDefined;
use ned_core::value::{Callback, ScriptError, ScriptFn, SourceLoc, Value};

use crate::callable::{Convention, LuaFn, LuaHost, Slots};
use crate::interrupt::{EntryKind, LuaGuard, Running};
use crate::unit::UnitState;
use crate::{convert, embed, error, interrupt, sandbox, task};

#[derive(Clone)]
pub struct Vm(Rc<VmInner>);

struct VmInner {
    lua: Lua,
    shared: Rc<Shared>,
}

impl Drop for VmInner {
    fn drop(&mut self) {
        // A registered LuaFn also holds Shared. No later editor batch can drain its slot.
        self.shared.held.clear();
    }
}

impl std::fmt::Debug for Vm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Vm")
            .field("used_memory", &self.0.lua.used_memory())
            .finish_non_exhaustive()
    }
}

/// Lua closures capture `Shared`, so it must hold the Lua state weakly.
pub(crate) struct Shared {
    lua: WeakLua,
    pub(crate) running: Running,
    pub(crate) held: Slots,
    pub(crate) units: UnitState,
    pub(crate) task_main: OnceCell<Function>,
}

impl Shared {
    pub(crate) fn of(lua: &Lua) -> mlua::Result<Rc<Shared>> {
        lua.app_data_ref::<Rc<Shared>>()
            .map(|shared| Rc::clone(&shared))
            .ok_or_else(|| mlua::Error::runtime("the ned API is not available in this Lua state"))
    }

    pub(crate) fn lua(&self) -> mlua::Result<Lua> {
        self.lua
            .try_upgrade()
            .ok_or_else(|| mlua::Error::runtime("the Lua VM is gone"))
    }

    pub(crate) fn core(&self) -> mlua::Result<AsyncCx> {
        self.running
            .door()
            .ok_or_else(|| mlua::Error::runtime("the editor is not reachable from here"))
    }
}

impl Vm {
    #[allow(unsafe_code, reason = "the debug library needs the unsafe constructor")]
    pub fn new() -> mlua::Result<Vm> {
        // SAFETY: the unsafe constructor only adds the `debug` library, which the sandbox strips to
        // `traceback` and `getinfo` before any other code runs; C modules are disabled there too.
        // `pcall` stays Lua's own, so async calls may suspend inside it; a Rust panic it does not
        // catch reaches Rust, where the task or the dispatcher contains it.
        let lua = unsafe { Lua::unsafe_new_with(StdLib::ALL_SAFE | StdLib::DEBUG, LuaOptions::new()) };
        #[cfg(feature = "luajit")]
        // JIT traces never run hooks, so the quit key could not stop a compiled loop.
        lua.load("jit.off()").set_mode(ChunkMode::Text).exec()?;
        let shared = Rc::new(Shared {
            lua: lua.weak(),
            running: Running::new(),
            held: Slots::default(),
            units: UnitState::default(),
            task_main: OnceCell::new(),
        });
        lua.set_app_data(Rc::clone(&shared));
        let ned = lua.create_table()?;
        let stopped = interrupt::internals(&lua, &ned, &shared)?;
        task::internals(&lua, &ned)?;
        lua.globals().set("ned", &ned)?;
        sandbox::apply(&lua, &shared)?;
        let prelude = embed::load(&lua, "ned/prelude.lua", "@ned/prelude.lua")
            .ok_or_else(|| mlua::Error::runtime("the coroutine prelude is not embedded"))??;
        let task_main = prelude.call::<Function>((&ned, stopped))?;
        if shared.task_main.set(task_main).is_err() {
            return Err(mlua::Error::runtime("the coroutine prelude ran twice"));
        }
        // Only the prelude may tell the interrupt hook which coroutine is running.
        ned.set("__run_on", mlua::Nil)?;
        Ok(Vm(Rc::new(VmInner { lua, shared })))
    }

    pub fn of(core: &AsyncCx) -> Option<Vm> {
        core.read(|r| r.editor().ext.get::<Vm>().cloned()).ok().flatten()
    }

    pub(crate) fn of_registrar(reg: &mut Registrar<'_>) -> Result<Vm, RegisterError> {
        reg.editor()
            .ext
            .get::<Vm>()
            .cloned()
            .ok_or_else(|| RegisterError::Invalid(Arc::from("the Lua VM is not installed")))
    }

    pub fn lua(&self) -> &Lua {
        &self.0.lua
    }

    pub(crate) fn shared(&self) -> &Rc<Shared> {
        &self.0.shared
    }

    /// Hold a `BusyGuard` around the call and never enter Lua inside `update`.
    pub fn enter(&self, core: &AsyncCx) -> LuaGuard<'_> {
        // `Lua::state` is the state mlua runs a call on now: the main state, or the coroutine whose Rust
        // callback is making this call.
        self.0
            .shared
            .running
            .enter(self.0.lua.state(), EntryKind::Sync, Some(core), None)
    }

    /// `t.lua` runs directly here. Editor evaluations need a load unit to roll back registrations.
    pub fn eval(&self, core: &AsyncCx, name: &str, source: &str) -> Result<Value, ScriptError> {
        let origin = SourceLoc {
            file: Arc::from(name),
            line: 1,
        };
        if core.in_update() {
            return Err(ScriptError::Reentrant { origin });
        }
        let interrupt = Arc::clone(&core.services().interrupt);
        let _busy = interrupt.busy();
        let guard = self.enter(core);
        let result = self
            .0
            .lua
            .load(source)
            .set_name(format!("@{name}"))
            .set_mode(ChunkMode::Text)
            .call::<mlua::Value>(());
        let fired = guard.fired();
        drop(guard);
        let value = result.map_err(|err| error::call_error(core, &err, fired, &origin))?;
        convert::from_lua(&self.0.shared, value).map_err(|err| error::script_error(&err, &origin))
    }

    pub fn function(&self, r: &ScriptRef) -> Option<Rc<dyn ScriptFn>> {
        self.0.shared.held.function(r)
    }

    /// Dropped references still count until the batch ends.
    pub fn held(&self) -> usize {
        self.0.shared.held.len()
    }

    /// The interrupt benchmark stops timing when the outermost Lua frame returns.
    pub fn interrupted_at_us(&self) -> Option<u64> {
        self.0.shared.running.interrupted_at_us()
    }

    pub(crate) fn namespace(&self, name: &str) -> mlua::Result<Table> {
        let ned: Table = self.0.lua.globals().get("ned")?;
        if let Some(table) = ned.get::<Option<Table>>(name)? {
            return Ok(table);
        }
        let table = self.0.lua.create_table()?;
        ned.set(name, &table)?;
        Ok(table)
    }

    pub(crate) fn set(&self, name: &str, value: impl mlua::IntoLua) -> mlua::Result<()> {
        let ned: Table = self.0.lua.globals().get("ned")?;
        ned.set(name, value)
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let vm = Vm::new().map_err(|err| RegisterError::Invalid(Arc::from(format!("the Lua VM: {err}"))))?;
    reg.script_host(Rc::new(LuaHost::new(Rc::clone(vm.shared()))));
    let resolve = vm
        .lua()
        .create_function(|lua, ()| crate::unit::resolve_names(lua))
        .map_err(|err| RegisterError::Invalid(Arc::from(err.to_string())))?;
    let resolve = LuaFn::new(vm.shared(), resolve, Convention::Plain);
    reg.extension(PacksDefined(Callback::Script(Rc::new(resolve))));
    reg.background("lua.release", release_step);
    reg.extension(vm);
    Ok(())
}

fn release_step(cx: &mut Cx<'_>) {
    if let Some(vm) = cx.editor().ext.get::<Vm>() {
        vm.shared().held.collect();
        vm.lua().expire_registry_values();
    }
}

#[cfg(test)]
mod tests {
    use mlua::FromLua;

    use super::*;

    fn eval<T: FromLua>(vm: &Vm, code: &str) -> T {
        vm.lua()
            .load(code)
            .set_mode(ChunkMode::Text)
            .eval()
            .unwrap_or_else(|e| panic!("{code}: {e}"))
    }

    #[test]
    fn a_tracked_resume_keeps_its_coroutine_on_the_stack_only_while_it_runs() {
        let vm = Vm::new().expect("a VM");
        let shared = Rc::clone(vm.shared());
        let depth = vm
            .lua()
            .create_function(move |_, ()| Ok(shared.running.depth()))
            .expect("a function");
        vm.lua().globals().set("depth", depth).expect("set");
        let depths: String = eval(
            &vm,
            r#"local inside
               local co = coroutine.create(function() inside = depth() end)
               coroutine.resume(co)
               local wrapped = coroutine.wrap(function() return depth() end)()
               return table.concat({ inside, wrapped, depth() }, ",")"#,
        );
        assert_eq!(depths, "1,1,0");
    }

    #[test]
    #[cfg(feature = "lua54")]
    fn wrap_closes_a_coroutine_that_died_by_an_error() {
        let vm = Vm::new().expect("a VM");
        let closed: bool = eval(
            &vm,
            r#"local closed = false
               local g = coroutine.wrap(function()
                 local guard <close> = setmetatable({}, { __close = function() closed = true end })
                 error("boom")
               end)
               pcall(g)
               return closed"#,
        );
        assert!(closed);
        let closed_by_close: bool = eval(
            &vm,
            r#"local closed = false
               local co = coroutine.create(function()
                 local guard <close> = setmetatable({}, { __close = function() closed = true end })
                 coroutine.yield()
               end)
               coroutine.resume(co)
               assert(coroutine.close(co))
               return closed"#,
        );
        assert!(closed_by_close);
        assert_eq!(vm.shared().running.depth(), 0);
    }

    #[test]
    fn the_sandbox_removes_process_and_write_access() {
        let vm = Vm::new().expect("a VM");
        let removed: bool = eval(
            &vm,
            "return os.execute == nil and os.exit == nil and os.remove == nil and os.rename == nil \
             and os.tmpname == nil and os.setlocale == nil and io.popen == nil and io.read == nil \
             and io.write == nil and io.input == nil and io.output == nil and io.tmpfile == nil \
             and io.stdin == nil and io.stdout == nil and io.stderr == nil and dofile == nil \
             and loadfile == nil and package.loadlib == nil and debug.sethook == nil \
             and debug.getlocal == nil and debug.getregistry == nil",
        );
        assert!(removed);
        let required_debug: bool = eval(
            &vm,
            "local required = require('debug') \
             return required == debug and package.loaded.debug == debug and required.sethook == nil \
             and required.getupvalue == nil and required.setupvalue == nil and required.getregistry == nil",
        );
        assert!(required_debug, "require('debug') returns the stripped table");
        let stream: String = eval(&vm, "return tostring(select(2, pcall(io.lines)))");
        assert!(stream.contains("io.lines needs a file"), "{stream}");
        let closing: String = eval(&vm, "return tostring(select(2, pcall(io.close)))");
        assert!(closing.contains("io.close needs a file"), "{closing}");
        let searched: String = eval(
            &vm,
            "return tostring(select(2, pcall(package.searchpath, 'x', './?.lua')))",
        );
        assert!(searched.contains("only while startup files load"), "{searched}");
        let kept: bool = eval(
            &vm,
            "return type(debug.traceback) == 'function' and type(debug.getinfo) == 'function' \
             and type(os.time) == 'function' and type(io.open) == 'function'",
        );
        assert!(kept);
        let refused: String = eval(
            &vm,
            "local chunk, why = load(string.dump(function() end)); assert(chunk == nil); return why",
        );
        assert!(!refused.is_empty(), "binary chunks are refused");
        let with_env: i64 = eval(&vm, "return load('return x', 'chunk', 't', { x = 7 })()");
        assert_eq!(with_env, 7, "an explicit environment is kept");
        let outside: String = eval(&vm, "return tostring(select(2, pcall(io.open, '/etc/hostname')))");
        assert!(outside.contains("only while startup files load"), "{outside}");
        let required: String = eval(&vm, "return tostring(select(2, pcall(require, 'user.missing')))");
        assert!(required.contains("module not cached"), "{required}");
    }

    #[test]
    fn dropping_the_editor_releases_slots_of_registered_commands() {
        let weak = {
            use crate::callable::{Convention, Held, LuaFn};
            let vm = Vm::new().expect("VM");
            let run = vm.lua().load("return function() end").eval().expect("command");
            let command = LuaFn::new(vm.shared(), run, Convention::Command);
            let _slot = vm.shared().held.insert(Held::Function(Rc::new(command)));
            Rc::downgrade(vm.shared())
        };
        assert!(weak.upgrade().is_none());
    }
}
