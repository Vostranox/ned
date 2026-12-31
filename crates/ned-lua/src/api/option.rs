// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Unscoped reads use the focused context. Unscoped writes set the global value.
//! An assignment must wait for appliers and roll back before raising an applier's error.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use mlua::{Function, Lua, MetaMethod, MultiValue, Table, UserData, UserDataMethods, UserDataRef};
use ned_base::{CancelToken, ErrorKind, ModeId, OptionId, SubId, UnitId, ViewId, WireId};
use ned_core::AsyncCx;
use ned_core::editor::Editor;
use ned_core::event::{EventKind, Scope, Subscription};
use ned_core::keymap::describe::KeyNames;
use ned_core::keymap::places::Wanted;
use ned_core::option::def::{IntUnit, OptionDef, default_of, group_of, live};
use ned_core::option::store::{self, Rollback, SetRequest};
use ned_core::option::{DefaultValue, OptFlags, OptScope, OptType, Provenance, ScopeMask, Source};
use ned_core::registry::{OwnerClass, RegisterError, Registrar};
use ned_core::value::{Callback, ScriptError, ScriptFn, ScriptTask, SourceLoc, Value};

use super::buffer::Buffer;
use super::frame::Frame;
use crate::callable::{Convention, LuaFn};
use crate::vm::Shared;
use crate::{convert, error, unit};

#[derive(Clone, Debug)]
pub struct LuaType(pub OptType);

impl UserData for LuaType {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_meta_method(MetaMethod::Call, |lua, this, args: MultiValue| {
            narrow(lua, &this.0, args)
        });
        methods.add_meta_method(MetaMethod::ToString, |_, this, ()| Ok(this.0.describe()));
    }
}

fn narrow(lua: &Lua, base: &OptType, args: MultiValue) -> mlua::Result<LuaType> {
    let bad = |what: &str| error::raise(lua, ErrorKind::InvalidArgument, format!("ned.t: {what}"));
    let mut args = args.into_iter();
    let arg = args.next().unwrap_or(mlua::Nil);
    let value_type = args.next();
    let takes_two = matches!(base, OptType::Map(_));
    if args.next().is_some() || (value_type.is_some() && !takes_two) {
        return Err(bad(&format!("too many arguments for {}", base.describe())));
    }
    let table = || match &arg {
        mlua::Value::Table(t) => Ok(t.clone()),
        _ => Err(bad("expected a table")),
    };
    let type_of = |value: &mlua::Value| -> mlua::Result<OptType> {
        match value {
            mlua::Value::UserData(data) => Ok(data.borrow::<LuaType>()?.0.clone()),
            _ => Err(bad("expected a type")),
        }
    };
    let inner = || type_of(&arg);
    let ty = match base {
        OptType::Int { .. } => {
            let t = table()?;
            let bound = |key: &str| match t.get(key)? {
                mlua::Value::Number(n) if !n.is_finite() => Err(bad("min and max must be finite")),
                value => lua.unpack::<Option<i64>>(value),
            };
            let min = bound("min")?.unwrap_or(i64::MIN);
            let max = bound("max")?.unwrap_or(i64::MAX);
            if min > max {
                return Err(bad("min exceeds max"));
            }
            OptType::Int { min, max }
        }
        OptType::Number { .. } => {
            let t = table()?;
            let min = t.get::<Option<f64>>("min")?.unwrap_or(f64::MIN);
            let max = t.get::<Option<f64>>("max")?.unwrap_or(f64::MAX);
            if !min.is_finite() || !max.is_finite() {
                return Err(bad("min and max must be finite"));
            }
            if min > max {
                return Err(bad("min exceeds max"));
            }
            OptType::Number { min, max }
        }
        OptType::Enum(_) => {
            let names: Vec<String> = lua.unpack(mlua::Value::Table(table()?))?;
            if names.is_empty() {
                return Err(bad("an enum needs names"));
            }
            OptType::Enum(names.into_iter().map(Arc::from).collect())
        }
        OptType::List(_) => OptType::List(Box::new(inner()?)),
        OptType::Map(_) => match &value_type {
            None => OptType::Map(Box::new(inner()?)),
            Some(_) if inner()? != OptType::Str => {
                return Err(bad("a map's keys are strings: map(ned.t.string, V), or map(V)"));
            }
            Some(values) => OptType::Map(Box::new(type_of(values)?)),
        },
        OptType::Optional(_) => OptType::Optional(Box::new(inner()?)),
        OptType::Record(_) => {
            let mut fields: Vec<(Arc<str>, OptType)> = Vec::new();
            for pair in table()?.pairs::<String, UserDataRef<LuaType>>() {
                let (name, ty) = pair?;
                fields.push((Arc::from(name), ty.0.clone()));
            }
            fields.sort_by(|a, b| a.0.cmp(&b.0));
            OptType::Record(fields.into())
        }
        other => return Err(bad(&format!("{} takes no parameters", other.describe()))),
    };
    Ok(LuaType(ty))
}

fn types(lua: &Lua) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    let int = OptType::Int {
        min: i64::MIN,
        max: i64::MAX,
    };
    let number = OptType::Number {
        min: f64::MIN,
        max: f64::MAX,
    };
    let entries = [
        ("bool", OptType::Bool),
        ("int", int),
        ("number", number),
        ("string", OptType::Str),
        ("enum", OptType::Enum(Arc::from([]))),
        ("list", OptType::List(Box::new(OptType::Str))),
        ("map", OptType::Map(Box::new(OptType::Str))),
        ("record", OptType::Record(Arc::from([]))),
        ("optional", OptType::Optional(Box::new(OptType::Str))),
        ("regex", OptType::Regex),
        ("path", OptType::Path),
        ("color", OptType::Color),
        ("font_family", OptType::FontFamily),
        ("key", OptType::Key),
        ("command", OptType::Command),
        ("mode", OptType::Mode),
        ("face", OptType::Face),
    ];
    for (name, ty) in entries {
        t.set(name, LuaType(ty))?;
    }
    Ok(t)
}

struct OptionHandle {
    id: OptionId,
    name: Arc<str>,
}

impl UserData for OptionHandle {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("remove", |lua, this, ()| {
            let (id, name) = (this.id, Arc::clone(&this.name));
            super::update(lua, move |cx, _| {
                let ed = cx.editor();
                ed.reg.options.forget(&name, id);
                store::invalidate(ed);
            })
        });
        methods.add_meta_method(MetaMethod::ToString, |_, this, ()| {
            Ok(format!("Option({})", this.name))
        });
    }
}

struct WatchHandle(SubId);

impl UserData for WatchHandle {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("remove", |lua, this, ()| {
            let id = this.0;
            super::update(lua, move |cx, _| {
                cx.editor().reg.subscriptions.remove(id);
            })
        });
    }
}

const SPEC_FIELDS: [&str; 12] = [
    "name",
    "type",
    "default",
    "doc",
    "labels",
    "group",
    "scopes",
    "apply",
    "safe",
    "persist",
    "restart",
    "permanent",
];

const FLAG_FIELDS: [(&str, OptFlags); 4] = [
    ("safe", OptFlags::SAFE),
    ("persist", OptFlags::PERSIST),
    ("restart", OptFlags::RESTART),
    ("permanent", OptFlags::PERMANENT),
];

fn define(lua: &Lua, spec: Table) -> mlua::Result<OptionHandle> {
    super::refuse_unknown(lua, &spec, &SPEC_FIELDS, "ned.option.define")?;
    let shared = Shared::of(lua)?;
    let name: String = required(lua, &spec, "name")?;
    let doc: String = required(lua, &spec, "doc")?;
    crate::module::mention_in_doc(lua, &doc)?;
    let ty = match spec.get::<Option<UserDataRef<LuaType>>>("type")? {
        Some(ty) => ty.0.clone(),
        None => return Err(missing(lua, &name, "type")),
    };
    let default = match spec.get::<mlua::Value>("default")? {
        mlua::Value::Function(f) => f.call::<mlua::Value>(std::env::consts::OS)?,
        value => value,
    };
    let def = OptionDef {
        id: OptionId(0),
        name: Arc::from(name.as_str()),
        ty,
        unit: IntUnit::Plain,
        default: DefaultValue::Value(convert::from_lua(&shared, default)?),
        doc: Arc::from(doc),
        scopes: scope_mask(lua, &name, spec.get::<Option<Vec<String>>>("scopes")?)?,
        flags: spec_flags(&spec)?,
        apply: spec
            .get::<Option<Function>>("apply")?
            .map(|f| Callback::Script(Rc::new(LuaFn::new(&shared, f, Convention::Plain)))),
        group: spec
            .get::<Option<String>>("group")?
            .map_or_else(|| Arc::from(group_of(&name)), Arc::from),
        owner: UnitId::default(),
    };
    let labels: Vec<(Arc<str>, Arc<str>)> = spec
        .get::<Option<BTreeMap<String, String>>>("labels")?
        .unwrap_or_default()
        .into_iter()
        .map(|(value, label)| (Arc::from(value), Arc::from(label)))
        .collect();
    let defined = super::update(lua, |cx, shared| {
        let (unit, class) = shared.units.owner(cx.editor());
        let id = Registrar::new(cx.editor(), unit, class).option(def)?;
        if !labels.is_empty() {
            store::set_labels(cx.editor(), id, labels);
        }
        Ok::<_, RegisterError>((id, unit))
    })?;
    let (id, owner) = defined.map_err(|err| super::refused(lua, err))?;
    unit::apply_saved_option(lua, owner, id, &name)?;
    Ok(OptionHandle {
        id,
        name: Arc::from(name),
    })
}

fn spec_flags(spec: &Table) -> mlua::Result<OptFlags> {
    FLAG_FIELDS
        .iter()
        .try_fold(OptFlags::empty(), |flags, (field, flag)| {
            let set = spec.get::<Option<bool>>(*field)?.unwrap_or(false);
            Ok(if set { flags | *flag } else { flags })
        })
}

fn required<T: mlua::FromLua>(lua: &Lua, spec: &Table, field: &str) -> mlua::Result<T> {
    spec.get::<Option<T>>(field)?
        .ok_or_else(|| missing(lua, "option", field))
}

fn missing(lua: &Lua, name: &str, field: &str) -> mlua::Error {
    error::raise(
        lua,
        ErrorKind::InvalidArgument,
        format!("ned.option.define: {name} needs `{field}`"),
    )
}

fn scope_mask(lua: &Lua, name: &str, scopes: Option<Vec<String>>) -> mlua::Result<ScopeMask> {
    let Some(scopes) = scopes else {
        return Ok(ScopeMask::GLOBAL);
    };
    scopes.iter().try_fold(ScopeMask::empty(), |mask, scope| {
        let (_, bit) = ScopeMask::NAMES.iter().find(|(n, _)| n == scope).ok_or_else(|| {
            error::raise(
                lua,
                ErrorKind::InvalidArgument,
                format!("ned.option.define: {name}: unknown scope `{scope}`"),
            )
        })?;
        Ok(mask | *bit)
    })
}

/// Use `view::view_of` to accept `View` userdata too.
pub(crate) fn view_arg(lua: &Lua, value: &mlua::Value) -> mlua::Result<Option<ViewId>> {
    let id = match value {
        mlua::Value::Nil => return Ok(None),
        mlua::Value::Integer(id) => u64::try_from(*id).ok(),
        mlua::Value::Table(t) => t.get::<Option<u64>>("id")?,
        _ => None,
    };
    id.and_then(ViewId::from_wire).map(Some).ok_or_else(|| {
        error::raise(
            lua,
            ErrorKind::InvalidArgument,
            "expected a view (a view handle or its id)",
        )
    })
}

#[derive(Clone, Debug, PartialEq)]
enum ScopeArg {
    Context,
    Global,
    Buffer(ned_base::BufferId),
    View(ViewId),
    Frame(ned_base::FrameId),
    Mode(String),
    Project(PathBuf),
    ProjectMode(PathBuf, String),
}

/// Accept scope tables passed to appliers and watchers by `store::scope_value`.
/// An omitted scope uses the context. An empty table selects the global value.
fn scope_arg(lua: &Lua, value: &mlua::Value) -> mlua::Result<ScopeArg> {
    let table = match value {
        mlua::Value::Nil => return Ok(ScopeArg::Context),
        mlua::Value::String(s) if s.as_bytes().as_ref() == b"global" => return Ok(ScopeArg::Global),
        mlua::Value::Table(t) => t,
        _ => {
            return Err(error::raise(
                lua,
                ErrorKind::InvalidArgument,
                "a scope is \"global\" or a table such as {buffer = buf}",
            ));
        }
    };
    let keys = ["buffer", "view", "frame", "project", "mode", "scope"];
    super::refuse_unknown(lua, table, &keys, "option scope")?;
    let mut supplied = Vec::new();
    for key in keys {
        if key != "scope" && !table.raw_get::<mlua::Value>(key)?.is_nil() {
            supplied.push(key);
        }
    }
    if supplied.len() > 1 && supplied != ["project", "mode"] {
        return Err(error::raise(
            lua,
            ErrorKind::InvalidArgument,
            "give one option scope or a project and mode",
        ));
    }
    let tag = table.raw_get::<mlua::Value>("scope")?;
    let tagged = |name: &str| tag.as_string().is_some_and(|s| s == name);
    let checked = |kind: &str, target| {
        // EditorConfig changes name their buffer. Lua writes still set the buffer's own override.
        if tag.is_nil() || tagged(kind) || (kind == "buffer" && tagged("editorconfig")) {
            Ok(target)
        } else {
            Err(error::invalid(
                lua,
                format!("option scope: `scope` does not match {kind}"),
            ))
        }
    };
    if let Some(buffer) = table.get::<Option<UserDataRef<Buffer>>>("buffer")? {
        return checked("buffer", ScopeArg::Buffer(buffer.id()));
    }
    if let Some(view) = super::view::view_of(lua, &table.get::<mlua::Value>("view")?)? {
        return checked("view", ScopeArg::View(view));
    }
    // Callback frames cross the Lua boundary as {kind = "frame", id = …}.
    if tagged("frame")
        && let mlua::Value::Table(frame) = table.raw_get("frame")?
        && frame.raw_get::<String>("kind")? == "frame"
        && let Some(id) = ned_base::FrameId::from_wire(frame.raw_get("id")?)
    {
        return Ok(ScopeArg::Frame(id));
    }
    if let Some(frame) = table.get::<Option<UserDataRef<Frame>>>("frame")? {
        return checked("frame", ScopeArg::Frame(frame.id()));
    }
    let project = table.get::<Option<String>>("project")?.map(PathBuf::from);
    let mode = table.get::<Option<String>>("mode")?;
    match (project, mode) {
        (Some(root), Some(mode)) => checked("project_mode", ScopeArg::ProjectMode(root, mode)),
        (Some(root), None) => checked("project", ScopeArg::Project(root)),
        (None, Some(mode)) => checked("mode", ScopeArg::Mode(mode)),
        (None, None) => checked("global", ScopeArg::Global),
    }
}

impl ScopeArg {
    fn resolve(&self, lua: &Lua, ed: &Editor) -> mlua::Result<Option<OptScope>> {
        let mode = |name: &str| -> mlua::Result<ModeId> {
            ed.reg
                .modes
                .id(name)
                .ok_or_else(|| error::raise(lua, ErrorKind::NotFound, format!("unknown mode `{name}`")))
        };
        Ok(Some(match self {
            ScopeArg::Context => return Ok(None),
            ScopeArg::Global => OptScope::Global,
            ScopeArg::Buffer(b) => OptScope::Buffer(*b),
            ScopeArg::View(v) => OptScope::View(*v),
            ScopeArg::Frame(f) => OptScope::Frame(*f),
            ScopeArg::Mode(name) => OptScope::Mode(mode(name)?),
            ScopeArg::Project(root) => OptScope::Project(root.clone()),
            ScopeArg::ProjectMode(root, name) => OptScope::ProjectMode(root.clone(), mode(name)?),
        }))
    }
}

fn option_id(lua: &Lua, ed: &Editor, name: &str) -> mlua::Result<OptionId> {
    ed.reg
        .options
        .id(name)
        .ok_or_else(|| error::raise(lua, ErrorKind::NotFound, format!("unknown option `{name}`")))
}

fn caller_source(lua: &Lua) -> Source {
    lua.inspect_stack(1, |frame| {
        let line = u32::try_from(frame.current_line()?).ok()?;
        let file = frame.source().short_src?;
        Some(Source::Unit {
            file: Arc::from(file.as_ref()),
            line,
        })
    })
    .flatten()
    .unwrap_or(Source::Session)
}

fn get_value(lua: &Lua, name: &str, scope: &ScopeArg) -> mlua::Result<mlua::Value> {
    let shared = Shared::of(lua)?;
    let value = super::core(lua)?
        .read(|r| {
            let ed = r.editor();
            let id = option_id(lua, ed, name)?;
            Ok::<_, mlua::Error>(match scope.resolve(lua, ed)? {
                Some(scope) => store::effective(ed, id, &scope),
                None => store::value(ed, id, None, super::view::focused(ed)),
            })
        })
        .map_err(|err| super::reentrant(lua, err))??;
    convert::to_lua(lua, &shared, &value)
}

/// Only `remove` clears a value. An explicit `nil` still goes through type checking.
/// Writes outside a load unit belong to the session and survive unit rollback.
fn set_values(
    lua: &Lua,
    values: Vec<(String, mlua::Value)>,
    scope: &ScopeArg,
    rollback: Rollback,
    remove: bool,
) -> mlua::Result<()> {
    let shared = Shared::of(lua)?;
    let source = caller_source(lua);
    let converted = values
        .into_iter()
        .map(|(name, value)| Ok((name, convert::from_lua(&shared, value)?)))
        .collect::<mlua::Result<Vec<_>>>()?;
    let mut needs = Vec::new();
    if let ScopeArg::Mode(name) | ScopeArg::ProjectMode(_, name) = scope {
        needs.push((Wanted::Mode, name.clone()));
    }
    for (name, value) in &converted {
        if name == ned_core::keymap::leader::LEADER_STATES.name
            && let Value::List(states) = value
        {
            needs.extend(
                states
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|s| (Wanted::State, s.to_owned())),
            );
        }
    }
    if !needs.is_empty() {
        let scope = scope.clone();
        return unit::after_names(lua, needs, None, move |lua| {
            apply_values(lua, converted, &scope, rollback, remove, source)?;
            Ok(super::modal::Registration::new(|_| {}))
        })
        .map(drop);
    }
    apply_values(lua, converted, scope, rollback, remove, source)
}

fn apply_values(
    lua: &Lua,
    converted: Vec<(String, Value)>,
    scope: &ScopeArg,
    rollback: Rollback,
    remove: bool,
    source: Source,
) -> mlua::Result<()> {
    let started = super::update(lua, |cx, shared| {
        let ed = cx.editor();
        let scope = scope.resolve(lua, ed)?.unwrap_or(OptScope::Global);
        let requests = converted
            .into_iter()
            .map(|(name, value)| {
                Ok(SetRequest {
                    option: option_id(lua, ed, &name)?,
                    scope: scope.clone(),
                    value: (!remove).then_some(value),
                    source: source.clone(),
                })
            })
            .collect::<mlua::Result<Vec<_>>>()?;
        let (unit, class) = shared.units.owner(ed);
        for request in &requests {
            unit::mention_modes(ed, unit, request);
        }
        Ok::<_, mlua::Error>(match shared.units.running() {
            Some(unit) => store::start_for_unit(cx, requests, rollback, unit),
            None => {
                unit::report_keymap_warnings(ed, unit, class);
                match requests.as_slice() {
                    [request] if remove => store::reset_session(cx, request.option, scope),
                    _ => store::start(cx, requests, rollback),
                }
            }
        })
    })??;
    let pending = started.map_err(|err| error::raise_model(lua, &err))?;
    pending.result().map_err(|err| error::raise_model(lua, &err))
}

/// A scheme's default lasts until the scheme changes, even if its load unit stays open.
pub(super) fn scheme_option(
    lua: &Lua,
    (name, value): (String, mlua::Value),
) -> mlua::Result<Option<Function>> {
    let value = convert::from_lua(&Shared::of(lua)?, value)?;
    let (pending, registration) = super::update(lua, |cx, shared| {
        let ed = cx.editor();
        let option = option_id(lua, ed, &name)?;
        let (unit, _) = shared.units.owner(ed);
        if store::held(ed, option, &OptScope::Global).is_some() {
            return Ok::<_, mlua::Error>((None, store::covered_scheme(ed, unit, option, value)));
        }
        let request = SetRequest {
            option,
            scope: OptScope::Global,
            value: Some(value),
            source: Source::Scheme,
        };
        let (pending, registration) =
            store::register(cx, request, Some(unit)).map_err(|err| error::raise_model(lua, &err))?;
        Ok((Some(pending), Some(registration)))
    })??;
    if let Some(pending) = pending {
        pending.result().map_err(|err| error::raise_model(lua, &err))?;
    }
    let Some(registration) = registration else {
        return Ok(None);
    };
    lua.create_function(move |lua, ()| {
        if let Some(pending) = super::update(lua, |cx, _| registration.remove(cx))? {
            pending.result().map_err(|err| error::raise_model(lua, &err))?;
        }
        Ok(())
    })
    .map(Some)
}

struct Info {
    def: OptionDef,
    doc: String,
    value: Value,
    /// The scope that holds the value (`below` when a scope asked for holds none).
    layer: &'static str,
    provenance: Option<Provenance>,
    labels: Vec<(Arc<str>, Arc<str>)>,
}

fn gather(lua: &Lua, name: &str, scope: &ScopeArg) -> mlua::Result<Info> {
    let core = super::core(lua)?;
    core.read(|r| {
        let ed = r.editor();
        let id = option_id(lua, ed, name)?;
        let def = live(ed, id).ok_or_else(|| error::raise(lua, ErrorKind::NotFound, "gone"))?;
        let (value, layer, provenance) = match scope.resolve(lua, ed)? {
            Some(scope) => {
                let held = store::held(ed, id, &scope);
                let layer = if held.is_some() { scope.kind() } else { "below" };
                (store::effective(ed, id, &scope), layer, held.map(|(_, p)| p))
            }
            None => store::origin(ed, id, None, super::view::focused(ed)),
        };
        Ok(Info {
            doc: KeyNames::focused(r, &core).substitute(&def.doc).into_owned(),
            def: def.clone(),
            value,
            layer,
            provenance,
            labels: store::labels(ed, id).to_vec(),
        })
    })
    .map_err(|err| super::reentrant(lua, err))?
}

fn info(lua: &Lua, (name, scope): (String, mlua::Value)) -> mlua::Result<Table> {
    let shared = Shared::of(lua)?;
    let info = gather(lua, &name, &scope_arg(lua, &scope)?)?;
    let def = &info.def;
    let t = lua.create_table()?;
    t.set("name", &*def.name)?;
    t.set("value", convert::to_lua(lua, &shared, &info.value)?)?;
    t.set("default", convert::to_lua(lua, &shared, &default_of(def))?)?;
    t.set("type", def.ty.describe())?;
    t.set("doc", info.doc.as_str())?;
    t.set("group", &*def.group)?;
    t.set("scope", info.layer)?;
    let scopes: Vec<&str> = ScopeMask::NAMES
        .iter()
        .filter(|(_, bit)| def.scopes.contains(*bit))
        .map(|(name, _)| *name)
        .collect();
    t.set("scopes", scopes)?;
    for (field, flag) in FLAG_FIELDS {
        t.set(field, def.flags.contains(flag))?;
    }
    t.set("source", source_table(lua, info.provenance.as_ref(), info.layer)?)?;
    if !info.labels.is_empty() {
        let labels = info.labels.iter().map(|(value, label)| (&**value, &**label));
        t.set("labels", lua.create_table_from(labels)?)?;
    }
    Ok(t)
}

fn source_table(lua: &Lua, provenance: Option<&Provenance>, layer: &str) -> mlua::Result<Table> {
    let source = lua.create_table()?;
    match provenance {
        Some(p) => {
            source.set("kind", p.source.kind())?;
            source.set("location", p.source.location())?;
            let secs = p.at.duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
            source.set("time", secs)?;
        }
        None if layer == "mode" => source.set("kind", "mode")?,
        None => source.set("kind", "default")?,
    }
    Ok(source)
}

fn watch(lua: &Lua, (name, func): (String, Function)) -> mlua::Result<WatchHandle> {
    let shared = Shared::of(lua)?;
    let func = LuaFn::new(&shared, func, Convention::Plain);
    let id = super::update(lua, |cx, _| {
        let id = option_id(lua, cx.editor(), &name)?;
        let (unit, class) = shared.units.owner(cx.editor());
        let watcher = Watcher {
            func,
            shared: Rc::clone(&shared),
            owner: (unit, class),
        };
        let callback = Callback::Script(Rc::new(watcher));
        Ok::<_, mlua::Error>(ned_core::event::bus::subscribe_with(
            &mut Registrar::new(cx.editor(), unit, class),
            Subscription {
                id: SubId::default(),
                kind: EventKind::OptionChanged(id),
                priority: 0,
                scope: Scope::Global,
                once: false,
                is_async: false,
                callback,
                owner: unit,
            },
            ned_core::event::SubOptions {
                kinds: Some(ned_core::event::BufferKinds::all()),
                about: None,
            },
        ))
    })??;
    shared.units.count(|r| r.hooks += 1);
    Ok(WatchHandle(id))
}

/// When no unit is loading, an open unit owns its watcher's registrations for rollback.
struct Watcher {
    func: LuaFn,
    shared: Rc<Shared>,
    owner: (UnitId, OwnerClass),
}

impl Watcher {
    /// The bus prepends a buffer that watchers omit.
    fn change(mut args: Vec<Value>) -> Vec<Value> {
        if !args.is_empty() {
            args.remove(0);
        }
        args
    }
}

impl ScriptFn for Watcher {
    fn call(&self, core: &AsyncCx, args: Vec<Value>) -> Result<Value, ScriptError> {
        let _adopting = self.shared.units.adopt(Some(self.owner));
        self.func.call(core, Self::change(args))
    }

    fn start(&self, core: &AsyncCx, args: Vec<Value>, cancel: CancelToken) -> ScriptTask {
        Box::pin(unit::adopted(
            Rc::clone(&self.shared),
            Some(self.owner),
            self.func.start(core, Self::change(args), cancel),
        ))
    }

    fn origin(&self) -> SourceLoc {
        self.func.origin()
    }
}

fn list(lua: &Lua, (): ()) -> mlua::Result<Vec<String>> {
    super::core(lua)?
        .read(|r| {
            let ed = r.editor();
            let mut names: Vec<String> = ed
                .reg
                .options
                .iter()
                .filter(|(id, def)| ed.reg.options.id(&def.name) == Some(*id))
                .map(|(_, def)| def.name.to_string())
                .collect();
            names.sort();
            names
        })
        .map_err(|err| super::reentrant(lua, err))
}

fn is_group(ed: &Editor, prefix: &str) -> bool {
    ed.reg.options.iter().any(|(id, def)| {
        def.name
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('.'))
            && ed.reg.options.id(&def.name) == Some(id)
    })
}

enum Name {
    Option,
    Group,
    Unknown,
}

fn classify(lua: &Lua, name: &str) -> mlua::Result<Name> {
    super::core(lua)?
        .read(|r| {
            let ed = r.editor();
            if ed.reg.options.id(name).is_some() {
                Name::Option
            } else if is_group(ed, name) {
                Name::Group
            } else {
                Name::Unknown
            }
        })
        .map_err(|err| super::reentrant(lua, err))
}

/// A proxy resolves each dotted name as an option or another group at the same scope.
pub fn proxy(lua: &Lua, prefix: Option<Arc<str>>, scope: &mlua::Value) -> mlua::Result<Table> {
    let scope = scope_arg(lua, scope)?;
    scoped_proxy(lua, prefix, scope)
}

fn scoped_proxy(lua: &Lua, prefix: Option<Arc<str>>, scope: ScopeArg) -> mlua::Result<Table> {
    let table = lua.create_table()?;
    let meta = lua.create_table()?;
    let (read_prefix, read_scope) = (prefix.clone(), scope.clone());
    meta.set(
        "__index",
        lua.create_function(move |lua, (_, key): (Table, String)| {
            let name = dotted(read_prefix.as_deref(), &key);
            match classify(lua, &name)? {
                Name::Option => get_value(lua, &name, &read_scope),
                Name::Group => {
                    scoped_proxy(lua, Some(Arc::from(name)), read_scope.clone()).map(mlua::Value::Table)
                }
                Name::Unknown => Err(error::raise(
                    lua,
                    ErrorKind::NotFound,
                    format!("unknown option `{name}`"),
                )),
            }
        })?,
    )?;
    meta.set(
        "__newindex",
        lua.create_function(move |lua, (_, key, value): (Table, String, mlua::Value)| {
            let values = flatten(lua, &dotted(prefix.as_deref(), &key), value)?;
            set_values(lua, values, &scope, Rollback::Each, false)
        })?,
    )?;
    table.set_metatable(Some(meta))?;
    Ok(table)
}

fn dotted(prefix: Option<&str>, key: &str) -> String {
    match prefix {
        Some(prefix) => format!("{prefix}.{key}"),
        None => key.to_owned(),
    }
}

fn flatten(lua: &Lua, name: &str, value: mlua::Value) -> mlua::Result<Vec<(String, mlua::Value)>> {
    let mut out = Vec::new();
    collect(lua, name, value, &mut out, &mut Vec::new())?;
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

fn collect(
    lua: &Lua,
    name: &str,
    value: mlua::Value,
    out: &mut Vec<(String, mlua::Value)>,
    ancestors: &mut Vec<Table>,
) -> mlua::Result<()> {
    match (classify(lua, name)?, value) {
        (Name::Option, value) => out.push((name.to_owned(), value)),
        (Name::Group, mlua::Value::Table(members)) => {
            if ancestors.contains(&members) {
                return Err(error::raise(
                    lua,
                    ErrorKind::InvalidArgument,
                    format!("cycle in option group `{name}`"),
                ));
            }
            ancestors.push(members.clone());
            for pair in members.pairs::<String, mlua::Value>() {
                let (member, value) = pair?;
                collect(lua, &format!("{name}.{member}"), value, out, ancestors)?;
            }
            ancestors.pop();
        }
        _ => {
            return Err(error::raise(
                lua,
                ErrorKind::NotFound,
                format!("unknown option `{name}`"),
            ));
        }
    }
    Ok(())
}

fn batch(lua: &Lua, table: Table) -> mlua::Result<Vec<(String, mlua::Value)>> {
    let mut out = Vec::new();
    for pair in table.pairs::<String, mlua::Value>() {
        let (name, value) = pair?;
        collect(lua, &name, value, &mut out, &mut vec![table.clone()])?;
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

/// Compare normalized items so `2` matches `2.0` in a list of numbers.
fn edit_list(lua: &Lua, name: &str, item: mlua::Value, add: bool) -> mlua::Result<()> {
    let shared = Shared::of(lua)?;
    let item = convert::from_lua(&shared, item)?;
    let (current, item) = super::core(lua)?
        .read(|r| {
            let ed = r.editor();
            let id = option_id(lua, ed, name)?;
            let item = match live(ed, id).and_then(|d| item_type(&d.ty)) {
                Some(ty) => ty.normalize(item),
                None => item,
            };
            Ok::<_, mlua::Error>((store::effective(ed, id, &OptScope::Global), item))
        })
        .map_err(|err| super::reentrant(lua, err))??;
    let Value::List(items) = current else {
        return Err(error::raise(
            lua,
            ErrorKind::InvalidArgument,
            format!("{name} is not a list"),
        ));
    };
    let mut items: Vec<Value> = items.iter().filter(|v| add || **v != item).cloned().collect();
    if add {
        items.push(item);
    }
    let list = convert::to_lua(lua, &shared, &Value::List(items.into()))?;
    set_values(
        lua,
        vec![(name.to_owned(), list)],
        &ScopeArg::Global,
        Rollback::Each,
        false,
    )
}

fn item_type(ty: &OptType) -> Option<&OptType> {
    match ty {
        OptType::List(item) => Some(item),
        OptType::Optional(inner) => item_type(inner),
        _ => None,
    }
}

fn opt_table(lua: &Lua) -> mlua::Result<Table> {
    let opt = scoped_proxy(lua, None, ScopeArg::Context)?;
    opt.raw_set(
        "set",
        lua.create_function(|lua, table: Table| {
            let values = batch(lua, table)?;
            set_values(lua, values, &ScopeArg::Context, Rollback::Each, false)
        })?,
    )?;
    opt.raw_set(
        "set_atomic",
        lua.create_function(|lua, table: Table| {
            let values = batch(lua, table)?;
            set_values(lua, values, &ScopeArg::Context, Rollback::Batch, false)
        })?,
    )?;
    opt.raw_set(
        "append",
        lua.create_function(|lua, (name, item): (String, mlua::Value)| edit_list(lua, &name, item, true))?,
    )?;
    opt.raw_set(
        "remove",
        lua.create_function(|lua, (name, item): (String, mlua::Value)| edit_list(lua, &name, item, false))?,
    )?;
    Ok(opt)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    super::install_with(reg, "option", |vm| {
        let lua = vm.lua();
        let option = vm.namespace("option")?;
        option.set("define", lua.create_function(define)?)?;
        option.set(
            "get",
            lua.create_function(|lua, (name, scope): (String, mlua::Value)| {
                get_value(lua, &name, &scope_arg(lua, &scope)?)
            })?,
        )?;
        option.set(
            "set",
            lua.create_function(|lua, (name, value, scope): (String, mlua::Value, mlua::Value)| {
                let scope = scope_arg(lua, &scope)?;
                set_values(lua, vec![(name, value)], &scope, Rollback::Each, false)
            })?,
        )?;
        option.set(
            "reset",
            lua.create_function(|lua, (name, scope): (String, mlua::Value)| {
                let scope = scope_arg(lua, &scope)?;
                set_values(lua, vec![(name, mlua::Nil)], &scope, Rollback::Each, true)
            })?,
        )?;
        option.set("info", lua.create_function(info)?)?;
        option.set("watch", lua.create_function(watch)?)?;
        option.set("list", lua.create_function(list)?)?;
        vm.set("opt", opt_table(lua)?)?;
        vm.set("t", types(lua)?)
    })
}

pub(crate) const STUBS: &str = r#"
class ned.OptionType -- An option type (`ned.t.*`).
class ned.OptionSpec
field ned.OptionSpec.name: string -- `group.name`.
field ned.OptionSpec.type: ned.OptionType
field ned.OptionSpec.default: any
field ned.OptionSpec.doc: string
field ned.OptionSpec.labels?: table<string, string>
field ned.OptionSpec.group?: string
field ned.OptionSpec.safe?: boolean
field ned.OptionSpec.persist?: boolean
field ned.OptionSpec.restart?: boolean
field ned.OptionSpec.permanent?: boolean
field ned.OptionSpec.scopes?: string[]
field ned.OptionSpec.apply?: fun(new: any, old: any, scope: table) -- An error restores the old value.
fn ned.option.define(spec: ned.OptionSpec): ned.Handle -- Defines an option.
fn ned.option.get(name: string, scope?: table|"global"): any -- The value effective now, or at `scope`.
fn ned.option.set(name: string, value: any, scope?: table|"global") -- Sets a value (global unless `scope`).
fn ned.option.info(name: string, scope?: table|"global"): table -- Value, default, type, scopes, doc and source.
fn ned.option.reset(name: string, scope?: table|"global") -- Back to the next lower source.
fn ned.option.watch(name: string, fn: fun(scope: table, old: any, new: any)): ned.Handle -- Called after each applied change.
fn ned.option.list(): string[] -- The option names.
fn ned.opt.set(values: table) -- Sets several options, each with its own rollback.
fn ned.opt.set_atomic(values: table) -- Sets several options, all or nothing.
fn ned.opt.append(name: string, value: any) -- Appends to a list option.
fn ned.opt.remove(name: string, value: any) -- Removes from a list option.
field ned.t.bool: ned.OptionType
field ned.t.int: ned.OptionType
field ned.t.number: ned.OptionType
field ned.t.string: ned.OptionType
field ned.t.regex: ned.OptionType
field ned.t.path: ned.OptionType
field ned.t.color: ned.OptionType
field ned.t.font_family: ned.OptionType
field ned.t.key: ned.OptionType
field ned.t.command: ned.OptionType
field ned.t.mode: ned.OptionType
field ned.t.face: ned.OptionType
field ned.t.enum: ned.OptionType -- Called with the names: `ned.t.enum{"a", "b"}`.
field ned.t.list: ned.OptionType -- Called with the item type.
field ned.t.map: ned.OptionType -- Called with the value type.
field ned.t.record: ned.OptionType -- Called with the fields.
field ned.t.optional: ned.OptionType -- Called with the type.
"#;
