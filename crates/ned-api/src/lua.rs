// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `ned.api` calls socket methods in-process as the user. Lua-defined methods run
//! on the core and cannot yield.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};

use ned_api_proto::methods::{EventsSubscribe, EventsUnsubscribe, Initialize, InstanceInfo, Method, Ping};
use ned_base::{CallerId, ErrorKind, Kinded, WireId};
use ned_core::api_registry::ApiViews;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{AsyncCx, Cx};
use ned_lua::convert::to_json;
use ned_lua::error::ApiError;
use ned_lua::mlua::{self, Function, Lua, LuaSerdeExt, Table};
use ned_lua::module::{cancellable, task_cancel};
use ned_lua::{LuaModule, Vm};
use ned_rpc::{Offload, RawJson, RpcError};
use parking_lot::{Mutex, RwLock};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::methods::lua::{LuaMethod, LuaSpec};
use crate::methods::{Exec, MethodCx, MethodTable, erase, failure, refused};
use crate::server::policy::{Caller, CallerClass, Policies, Policy};
use crate::server::{instance_info, server};

const STUBS: &str = r#"
afn ned.api.call(method: string, params?: table): any -- Calls a ned-api method in-process, as the user, and returns its result.
fn ned.api.method(name: string, spec?: {doc?: string, mutates?: boolean, agent?: "allow"|"prompt"|"review"|"deny"}, fn: fun(params: table, caller: {class: string, pid?: integer, session?: integer}): any) -- Serves `name` on the socket with `fn`, which returns the result.
fn ned.api.set_policy(profile: string, method: string, policy?: "allow"|"prompt"|"review"|"deny") -- Sets a profile's policy for a method; nil restores the default.
fn ned.api.socket(): string? -- The socket the server listens on, once it does.
"#;

#[derive(Default)]
struct LuaMethods(FxHashMap<&'static str, Definition>);

/// The last layer is current. The registry reads its declaration from `spec`.
struct Definition {
    spec: Arc<RwLock<LuaSpec>>,
    layers: Vec<Layer>,
}

struct Layer {
    /// Rollback must find this definition even if a later unit has shadowed it.
    id: u64,
    func: Function,
    /// Its declaration while a later definition is current.
    spec: Option<LuaSpec>,
}

impl Definition {
    fn new(spec: Arc<RwLock<LuaSpec>>, id: u64, func: Function) -> Self {
        Self {
            spec,
            layers: vec![Layer { id, func, spec: None }],
        }
    }

    fn func(&self) -> Option<&Function> {
        self.layers.last().map(|layer| &layer.func)
    }
}

fn definition_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

struct ApiModule;

impl LuaModule for ApiModule {
    fn name(&self) -> &'static str {
        "api"
    }

    fn build(&self, lua: &Lua, table: &Table) -> mlua::Result<()> {
        table.set("call", lua.create_async_function(call)?)?;
        table.set("method", lua.create_function(method)?)?;
        table.set("set_policy", lua.create_function(set_policy)?)?;
        table.set("socket", lua.create_function(socket)?)
    }

    fn stubs(&self) -> &'static str {
        STUBS
    }
}

pub(crate) fn raise(kind: ErrorKind, message: impl std::fmt::Display) -> mlua::Error {
    mlua::Error::external(ApiError::new(kind, message.to_string()))
}

fn rpc_failed(err: &RpcError) -> mlua::Error {
    let kind = err
        .data_kind()
        .and_then(ErrorKind::from_name)
        .unwrap_or(ErrorKind::Internal);
    raise(kind, &err.message)
}

fn connection_method(core: &AsyncCx, method: &str) -> mlua::Result<Option<serde_json::Value>> {
    match method {
        Ping::NAME => Ok(Some(serde_json::json!({}))),
        InstanceInfo::NAME => {
            let endpoint = core
                .read(|r| server(r.editor()).and_then(|s| s.endpoint().cloned()))
                .map_err(|err| raise(err.kind(), err))?;
            serde_json::to_value(instance_info(endpoint.as_ref()))
                .map(Some)
                .map_err(|err| raise(ErrorKind::Internal, err))
        }
        Initialize::NAME | EventsSubscribe::NAME | EventsUnsubscribe::NAME => Err(raise(
            ErrorKind::Unsupported,
            format!("{method} belongs to a socket connection"),
        )),
        _ => Ok(None),
    }
}

async fn call(lua: Lua, (method, params): (String, Option<mlua::Value>)) -> mlua::Result<mlua::Value> {
    let core = ned_lua::module::core(&lua)?;
    if let Some(answer) = connection_method(&core, &method)? {
        return lua.to_value(&answer);
    }
    let params = params
        .map(|value| to_json(&lua, value))
        .transpose()?
        .map(|json| RawJson::encode(&json))
        .transpose()
        .map_err(|err| raise(ErrorKind::InvalidArgument, err))?;
    let (table, view) = core
        .read(|r| {
            let ed = r.editor();
            (
                MethodTable::of(ed),
                ed.ext.get::<ApiViews>().map(ApiViews::latest),
            )
        })
        .map_err(|err| raise(err.kind(), err))?;
    let found = table
        .get(&method)
        .cloned()
        .ok_or_else(|| raise(ErrorKind::NotFound, format!("no ned-api method {method}")))?;
    let view = view.ok_or_else(|| raise(ErrorKind::Unsupported, "this editor publishes no API view"))?;
    let cancel = task_cancel(&lua)?;
    let cx = MethodCx {
        caller: Caller {
            id: CallerId::default(),
            class: CallerClass::User,
            session: None,
            pid: Some(std::process::id()),
            profile: Arc::from(CallerClass::User.name()),
        },
        view,
        core: core.services().core.clone(),
        cancel: cancel.child(),
        offload: Offload::on(core.services().cpu.clone()),
    };
    let result = cancellable(&cancel, found.call(cx, params))
        .await?
        .map_err(|err| rpc_failed(&err))?;
    if found.spec().exec != Exec::View {
        cancellable(&cancel, core.services().core.published()).await?;
    }
    let json: serde_json::Value = result.decode().map_err(|err| raise(ErrorKind::Protocol, err))?;
    lua.to_value(&json)
}

fn method(lua: &Lua, (name, spec, func): (String, Option<Table>, Function)) -> mlua::Result<()> {
    if name.split('.').count() < 2 || name.split('.').any(str::is_empty) {
        return Err(raise(
            ErrorKind::InvalidArgument,
            format!("{name} is not a dotted name (x.<plugin>.<name>)"),
        ));
    }
    let declared = declaration(spec)?;
    let core = ned_lua::module::core(lua)?;
    core.update(|cx| define(lua, cx, name, declared, func))
        .map_err(|err| raise(err.kind(), err))?
}

fn parse_policy(name: &str) -> mlua::Result<Policy> {
    Policy::parse(name).ok_or_else(|| raise(ErrorKind::InvalidArgument, format!("no policy {name}")))
}

fn declaration(spec: Option<Table>) -> mlua::Result<LuaSpec> {
    let (doc, mutates, agent) = match spec {
        Some(spec) => (
            spec.get::<Option<String>>("doc")?,
            spec.get::<Option<bool>>("mutates")?,
            spec.get::<Option<String>>("agent")?,
        ),
        None => (None, None, None),
    };
    let agent = match agent.as_deref() {
        None => Policy::Prompt,
        Some(name) => parse_policy(name)?,
    };
    Ok(LuaSpec {
        doc: intern(doc.unwrap_or_default()),
        mutates: mutates.unwrap_or(false),
        agent,
    })
}

/// The first load unit owns the registration. Later units can roll back their
/// redefinitions in any order.
fn define(lua: &Lua, cx: &mut Cx<'_>, name: String, declared: LuaSpec, func: Function) -> mlua::Result<()> {
    let ed = cx.editor();
    let registered = ed.reg.api_methods.iter().any(|m| m.name() == name);
    let ours = ed
        .ext
        .get::<LuaMethods>()
        .is_some_and(|methods| methods.0.contains_key(name.as_str()));
    if crate::server::conn::builtin_classes(&name).is_some() || (!ours && registered) {
        return Err(raise(
            ErrorKind::Conflict,
            format!("{name} is a method of the editor"),
        ));
    }
    let (unit, class) = ned_lua::module::owner(lua, ed)?;
    let methods = ed.ext.get_or_default::<LuaMethods>();
    let existing = methods.0.get_key_value(name.as_str()).map(|(key, _)| *key);
    let id = definition_id();
    let (name, spec) = if let Some(key) = existing
        && let Some(def) = methods.0.get_mut(key)
    {
        if registered {
            let replaced = std::mem::replace(&mut *def.spec.write(), declared);
            if let Some(current) = def.layers.last_mut() {
                current.spec = Some(replaced);
            }
            def.layers.push(Layer { id, func, spec: None });
            ed.units.record(unit, Box::new(move |cx| unload(cx, key, id)));
            return Ok(());
        }
        *def.spec.write() = declared;
        *def = Definition::new(Arc::clone(&def.spec), id, func);
        (key, Arc::clone(&def.spec))
    } else {
        let name = intern(name);
        let spec = Arc::new(RwLock::new(declared));
        methods
            .0
            .insert(name, Definition::new(Arc::clone(&spec), id, func));
        (name, spec)
    };
    let registered_spec = Arc::clone(&spec);
    Registrar::new(ed, unit, class).api_method(erase(LuaMethod { name, spec }));
    ed.units.record(
        unit,
        Box::new(move |cx: &mut Cx<'_>| {
            if let Some(methods) = cx.editor().ext.get_mut::<LuaMethods>()
                && methods
                    .0
                    .get(name)
                    .is_some_and(|current| Arc::ptr_eq(&current.spec, &registered_spec))
            {
                methods.0.remove(name);
            }
        }),
    );
    if let Some(running) = server(ed) {
        running.refresh_methods(MethodTable::of(ed));
    }
    Ok(())
}

fn unload(cx: &mut Cx<'_>, name: &str, id: u64) {
    let Some(def) = cx
        .editor()
        .ext
        .get_mut::<LuaMethods>()
        .and_then(|methods| methods.0.get_mut(name))
    else {
        return;
    };
    let Some(at) = def.layers.iter().position(|layer| layer.id == id) else {
        return;
    };
    def.layers.remove(at);
    if at == def.layers.len()
        && let Some(declared) = def.layers.last_mut().and_then(|current| current.spec.take())
    {
        *def.spec.write() = declared;
    }
}

/// `MethodSpec` keeps names and descriptions across redefinitions, so leak each only once.
fn intern(text: String) -> &'static str {
    static INTERNED: LazyLock<Mutex<FxHashSet<&'static str>>> = LazyLock::new(Default::default);
    let mut interned = INTERNED.lock();
    if let Some(found) = interned.get(text.as_str()) {
        return found;
    }
    let leaked: &'static str = Box::leak(text.into_boxed_str());
    interned.insert(leaked);
    leaked
}

fn set_policy(lua: &Lua, (profile, method, policy): (String, String, Option<String>)) -> mlua::Result<()> {
    let policy = policy.as_deref().map(parse_policy).transpose()?;
    type Settings = ned_lua::unit::SlotOwners<(String, String), Option<Policy>>;
    ned_lua::module::registrar(lua, |reg| {
        let unit = reg.unit();
        let ed = reg.editor();
        let key = (profile, method);
        let policies = ed.ext.get_or_default::<Policies>().clone();
        let previous = policies.replace(&key.0, &key.1, policy);
        ed.ext
            .get_or_default::<Settings>()
            .record(key.clone(), unit, previous);
        ed.units.record(
            unit,
            Box::new(move |cx| {
                if let Some(previous) = cx
                    .editor()
                    .ext
                    .get::<Settings>()
                    .and_then(|s| s.restore(&key, unit))
                {
                    policies.set(&key.0, &key.1, previous);
                }
            }),
        );
    })
}

fn socket(lua: &Lua, (): ()) -> mlua::Result<Option<String>> {
    let core = ned_lua::module::core(lua)?;
    core.read(|r| server(r.editor()).and_then(|s| s.endpoint().map(|e| e.socket.to_string())))
        .map_err(|err| raise(err.kind(), err))
}

/// Call on the core outside any editor borrow.
pub(crate) fn call_method(
    core: &AsyncCx,
    name: &str,
    params: &serde_json::Value,
    caller: &Caller,
) -> Result<serde_json::Value, RpcError> {
    let vm = Vm::of(core).ok_or_else(|| refused(ErrorKind::Unsupported, "no Lua VM"))?;
    let func = core
        .read(|r| {
            r.editor()
                .ext
                .get::<LuaMethods>()
                .and_then(|methods| methods.0.get(name))
                .and_then(Definition::func)
                .cloned()
        })
        .map_err(|err| failure(&err))?
        .ok_or_else(|| RpcError::method_not_found(name))?;
    let lua = vm.lua();
    let script = |err: mlua::Error| refused(ErrorKind::User, err.to_string());
    let params = lua.to_value(params).map_err(script)?;
    let who = lua.create_table().map_err(script)?;
    who.set("class", caller.class.name()).map_err(script)?;
    who.set("pid", caller.pid).map_err(script)?;
    who.set("session", caller.session.map(WireId::to_wire))
        .map_err(script)?;
    let interrupt = Arc::clone(&core.services().interrupt);
    let _busy = interrupt.busy();
    let guard = vm.enter(core);
    let value = func.call::<mlua::Value>((params, who));
    drop(guard);
    let value = value.map_err(script)?;
    to_json(lua, value).map_err(script)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    ned_lua::module::register(reg, ApiModule)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde_json::json;

    use super::*;

    #[test]
    fn a_lua_methods_result_is_read_with_sorted_keys() {
        let vm = Vm::new().expect("a VM");
        let lua = vm.lua();
        let value: mlua::Value = lua
            .load(
                "local r = { nested = { zeta = 1, alpha = 2, mid = { y = 1, b = 2 } } }
                for i = 26, 1, -1 do r[string.char(96 + i)] = i end
                return r",
            )
            .eval()
            .expect("a table");
        let mut expected: BTreeMap<String, serde_json::Value> = (1..=26u8)
            .map(|i| (char::from(96 + i).to_string(), json!(i)))
            .collect();
        expected.insert(
            "nested".to_owned(),
            json!({"alpha": 2, "mid": {"b": 2, "y": 1}, "zeta": 1}),
        );
        assert_eq!(
            to_json(lua, value).expect("JSON").to_string(),
            serde_json::to_string(&expected).expect("JSON")
        );
    }
}
