// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Bindings may precede map declarations. Check for undeclared maps only after the unit loads.
//! Key predicates run during resolution and may only read editor state.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use mlua::{
    AnyUserData, FromLua, Function, IntoLua, Lua, MetaMethod, Table, UserData, UserDataFields,
    UserDataMethods,
};
use ned_base::{BufferId, CommandId, ErrorKind, KeymapId, Kinded, UnitId, ViewId};
use ned_core::command::Prefix;
use ned_core::command::StaticPlace;
use ned_core::editor::Editor;
use ned_core::keymap::describe;
use ned_core::keymap::layer::{self, LayerDef, LayerWhen};
use ned_core::keymap::leader;
use ned_core::keymap::map::{self, CommandCall, PrefixScale, SlotKey};
use ned_core::keymap::places::{self, Wanted};
use ned_core::keymap::repeat::{self, Repeat};
use ned_core::keymap::resolve::{self, Lookup, LookupOpts, Outcome, Via};
use ned_core::keymap::sets;
use ned_core::keymap::source::{self, Noted, Origin, RowSource, TableAt};
use ned_core::keymap::transient::{self, Keep, Transient, TransientId};
use ned_core::keymap::{Binding, Key, KeyCtx, KeyScript, KeySeq, Predicate, pop_transient, push_transient};
use ned_core::menu::where_is;
use ned_core::registry::{KEY_FILE_UNIT, OwnerClass, RegisterError, Registrar};
use ned_core::value::{Callback, Handle, ScriptError, SourceLoc, Value};
use ned_core::{AsyncCx, CommandDef, Handler};

use super::buffer::Buffer;
use super::modal::Registration;
use super::refuse_unknown;
use crate::callable::{Convention, Held, LuaFn, call_sync, origin_of};
use crate::module::mention;
use crate::unit::{self, UserSchemes};
use crate::vm::Shared;
use crate::{convert, embed, error};

#[derive(Clone)]
struct KeymapRef {
    id: KeymapId,
    name: Arc<str>,
}

impl UserData for KeymapRef {
    fn add_fields<F: UserDataFields<Self>>(fields: &mut F) {
        fields.add_field_method_get("name", |_, this| Ok(this.name.to_string()));
    }

    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_meta_method(MetaMethod::ToString, |_, this, ()| {
            Ok(format!("keymap {}", this.name))
        });
        methods.add_meta_method(MetaMethod::Eq, |_, this, other: AnyUserData| {
            Ok(other.borrow::<KeymapRef>().is_ok_and(|other| other.id == this.id))
        });
    }
}

struct LuaKeyScript {
    shared: Rc<Shared>,
    func: Function,
    origin: SourceLoc,
}

impl LuaKeyScript {
    fn of(shared: &Rc<Shared>, func: Function) -> Rc<dyn KeyScript> {
        Rc::new(LuaKeyScript {
            shared: Rc::clone(shared),
            origin: origin_of(&func),
            func,
        })
    }
}

impl KeyScript for LuaKeyScript {
    fn holds(&self, core: &AsyncCx, ctx: &KeyCtx<'_>) -> Result<bool, ScriptError> {
        // Predicates can run under `read`. `call_sync` refuses entry during an `update`.
        let answer = call_sync(&self.shared, core, &self.origin, |lua| {
            lua.create_userdata(KeyContext::of(ctx))
                .and_then(|ctx| self.func.call::<mlua::Value>(ctx))
        })?;
        Ok(!matches!(answer, mlua::Value::Nil | mlua::Value::Boolean(false)))
    }

    fn origin(&self) -> SourceLoc {
        self.origin.clone()
    }
}

/// Each field becomes a Lua value only when the predicate reads it.
struct KeyContext {
    buffer: BufferId,
    view: Option<ViewId>,
    state: Option<Arc<str>>,
    mode: Option<Arc<str>>,
    keys: KeySeq,
    prefix: Prefix,
    region_active: Option<bool>,
    cursors: Option<usize>,
}

impl KeyContext {
    fn of(ctx: &KeyCtx<'_>) -> KeyContext {
        let ed = ctx.editor();
        let view = ctx.view().and_then(|id| ed.views.get(id));
        KeyContext {
            buffer: ctx.buffer(),
            view: ctx.view(),
            state: ctx.state().and_then(|id| ed.reg.states.name_of(id)).cloned(),
            mode: ctx.mode().and_then(|id| ed.reg.modes.name_of(id)).cloned(),
            keys: KeySeq::Keys(ctx.keys().iter().copied().collect()),
            prefix: ctx.prefix(),
            region_active: view.map(|v| v.sels.region.is_active()),
            cursors: view.map(|v| v.sels.len()),
        }
    }
}

impl UserData for KeyContext {
    fn add_fields<F: UserDataFields<Self>>(fields: &mut F) {
        fields.add_field_method_get("buffer", |lua, this| Buffer::new(this.buffer).into_lua(lua));
        fields.add_field_method_get("view", |lua, this| match this.view {
            Some(view) => {
                let shared = Shared::of(lua)?;
                convert::to_lua(lua, &shared, &Value::Handle(Handle::View(view)))
            }
            None => Ok(mlua::Nil),
        });
        fields.add_field_method_get("state", |lua, this| {
            this.state.as_deref().map(|s| lua.create_string(s)).transpose()
        });
        fields.add_field_method_get("mode", |lua, this| {
            this.mode.as_deref().map(|m| lua.create_string(m)).transpose()
        });
        fields.add_field_method_get("keys", |_, this| Ok(this.keys.to_string()));
        fields.add_field_method_get("prefix", |_, this| {
            Ok(this.prefix.is_given().then(|| this.prefix.numeric()))
        });
        fields.add_field_method_get("region_active", |_, this| Ok(this.region_active));
        fields.add_field_method_get("cursors", |_, this| Ok(this.cursors));
    }

    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("matches", |lua, this, name: String| {
            let core = super::core(lua)?;
            core.read(|r| {
                let predicate = map::named_predicate(r.editor(), &name)?;
                Some(resolve::predicate_matches(
                    r,
                    &core,
                    this.view,
                    this.buffer,
                    this.keys.keys(),
                    &predicate,
                ))
            })
            .map_err(|err| super::reentrant(lua, err))?
            .ok_or_else(|| super::refused(lua, unknown("key predicate", &name)))
        });
    }
}

struct TransientHandle(TransientId);

impl UserData for TransientHandle {
    fn add_fields<F: UserDataFields<Self>>(fields: &mut F) {
        fields.add_field_method_get("active", |lua, this| {
            let core = super::core(lua)?;
            core.read(|r| transient::is_active(r.editor(), this.0))
                .map_err(|err| super::reentrant(lua, err))
        });
    }

    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("pop", |lua, this, ()| {
            let id = this.0;
            super::update(lua, |cx, _| pop_transient(cx, id))
        });
    }
}

fn set(
    lua: &Lua,
    (map, keys, binding, opts): (mlua::Value, String, mlua::Value, Option<Table>),
) -> mlua::Result<Registration> {
    let map = map_arg(lua, map, "map")?;
    let rule = match &opts {
        Some(opts) => {
            refuse_unknown(lua, opts, &["repeats", "timeout"], "ned.keys.set")?;
            repeat_of(lua, opts.get("repeats")?, opts.get("timeout")?, "ned.keys.set")?
        }
        None => None,
    };
    let site = Site::call(lua);
    let (bound, lambdas) = with_lambdas(lua, |made| {
        let mut binding = binding_of(lua, binding, made)?;
        if let Some(rule) = rule {
            with_repeat(lua, &mut binding, rule)?;
        }
        bind_all(lua, &map, vec![(keys, binding)], site.as_ref())
    })?;
    Ok(unbinding(bound, lambdas))
}

fn repeat_group(lua: &Lua, (rows, opts): (Table, Option<Table>)) -> mlua::Result<Registration> {
    const WHAT: &str = "ned.keys.repeats";
    let (timeout, source) = match &opts {
        Some(opts) => {
            refuse_unknown(lua, opts, &["timeout", "source"], WHAT)?;
            let timeout = opts.get::<Option<f64>>("timeout")?;
            let timeout = timeout.map(|s| seconds(lua, s, WHAT)).transpose()?;
            (timeout, opts.get::<Option<String>>("source")?)
        }
        None => (None, None),
    };
    let rows: Vec<(String, mlua::Value)> = rows.pairs().collect::<mlua::Result<_>>()?;
    let origin = match source {
        Some(chunk) => {
            let site = Site::scheme(lua, &chunk)?;
            Some(match site.rows {
                Some(text) => Noted::Table(Rc::new(TableAt {
                    file: site.file,
                    rows: text,
                    within: Box::from("repeats"),
                    keys: rows.iter().map(|(keys, _)| Box::from(keys.as_str())).collect(),
                })),
                None => Noted::At(Origin {
                    file: site.file,
                    line: 0,
                }),
            })
        }
        None => Site::call(lua).map(|site| {
            Noted::At(Origin {
                file: site.file,
                line: site.line,
            })
        }),
    };
    let (id, lambdas) = with_lambdas(lua, |made| {
        let mut parsed = Vec::new();
        for (keys, binding) in rows {
            parsed.push((one_key(lua, &keys, WHAT)?, binding_of(lua, binding, made)?));
        }
        // Sort for a stable repeat order across runs.
        parsed.sort_by_key(|(key, _)| *key);
        let def = repeat::GroupDef {
            rows: parsed,
            timeout,
            origin,
        };
        super::update(lua, |cx, shared| {
            let (unit, class) = shared.units.owner(cx.editor());
            repeat::declare(&mut Registrar::new(cx.editor(), unit, class), def)
        })?
        .map_err(|err| super::refused(lua, err))
    })?;
    Ok(Registration::new(move |cx| {
        repeat::withdraw(cx, id);
        forget_lambdas(cx.editor(), &lambdas);
    }))
}

/// `repeats` avoids the Lua keyword `repeat`. A zero timeout waits until another key.
fn repeat_of(
    lua: &Lua,
    repeat: mlua::Value,
    timeout: Option<f64>,
    what: &str,
) -> mlua::Result<Option<Repeat>> {
    let timeout = timeout.map(|s| seconds(lua, s, what)).transpose()?;
    let bad = |message: &str| error::raise(lua, ErrorKind::InvalidArgument, format!("{what}: {message}"));
    match repeat {
        mlua::Value::Nil if timeout.is_some() => Err(bad("`timeout` goes with `repeats`")),
        mlua::Value::Nil => Ok(None),
        mlua::Value::Boolean(false) if timeout.is_some() => {
            Err(bad("`timeout` goes with a key that repeats"))
        }
        mlua::Value::Boolean(false) => Ok(Some(Repeat::Off)),
        mlua::Value::Boolean(true) => Ok(Some(Repeat::Key { key: None, timeout })),
        mlua::Value::String(key) => Ok(Some(Repeat::Key {
            key: Some(one_key(lua, &key.to_str()?, what)?),
            timeout,
        })),
        _ => Err(bad("`repeats` is true, false or a key")),
    }
}

fn seconds(lua: &Lua, seconds: f64, what: &str) -> mlua::Result<Duration> {
    Duration::try_from_secs_f64(seconds).map_err(|_| {
        error::raise(
            lua,
            ErrorKind::InvalidArgument,
            format!("{what}: `timeout` is seconds, 0 or more, not {seconds}"),
        )
    })
}

fn one_key(lua: &Lua, keys: &str, what: &str) -> mlua::Result<Key> {
    match SlotKey::parse(keys) {
        Ok(SlotKey::Keys(KeySeq::Keys(seq))) if seq.len() == 1 => Ok(seq[0]),
        _ => Err(error::raise(
            lua,
            ErrorKind::InvalidArgument,
            format!("{what}: {keys:?} is not one key"),
        )),
    }
}

fn with_repeat(lua: &Lua, binding: &mut Binding, rule: Repeat) -> mlua::Result<()> {
    match binding {
        Binding::Command(call) => {
            call.repeat = Some(rule);
            Ok(())
        }
        Binding::When(inner, _) => with_repeat(lua, inner, rule),
        _ => Err(error::raise(
            lua,
            ErrorKind::InvalidArgument,
            "`repeats` needs a binding that runs a command",
        )),
    }
}

fn unset(lua: &Lua, (map, keys): (mlua::Value, String)) -> mlua::Result<Registration> {
    let map = map_arg(lua, map, "map")?;
    let site = Site::call(lua);
    let bound = bind_all(lua, &map, vec![(keys, Binding::Hide)], site.as_ref())?;
    Ok(unbinding(bound, Vec::new()))
}

fn set_many(lua: &Lua, (map, bindings): (mlua::Value, Table)) -> mlua::Result<Registration> {
    let map = map_arg(lua, map, "map")?;
    bind_table(lua, &map, bindings, true, Site::table(lua))
}

pub(super) fn bind_table(
    lua: &Lua,
    map: &str,
    bindings: Table,
    sort: bool,
    site: Option<Site>,
) -> mlua::Result<Registration> {
    let (bound, lambdas) = with_lambdas(lua, |made| {
        let mut all = Vec::new();
        for pair in bindings.pairs::<String, mlua::Value>() {
            let (keys, binding) = pair?;
            all.push((keys, binding_of(lua, binding, made)?));
        }
        // Sort so that rows reaching the same slot through different prefixes always have the same winner.
        if sort {
            all.sort_by(|a, b| a.0.cmp(&b.0));
        }
        bind_all(lua, map, all, site.as_ref())
    })?;
    Ok(unbinding(bound, lambdas))
}

pub(super) struct Site {
    file: Arc<str>,
    /// Exact for a single binding, approximate for a table.
    line: u32,
    /// Help indexes the file on first use.
    rows: Option<Rc<RowSource>>,
}

impl Site {
    fn call(lua: &Lua) -> Option<Site> {
        let (chunk, line) = call_site(lua)?;
        if is_library(&chunk) {
            return Site::table(lua);
        }
        Some(Site {
            file: shown_file(&chunk),
            line,
            rows: None,
        })
    }

    /// Library code binds on behalf of the load unit. Look up rows in the unit's file.
    pub(super) fn table(lua: &Lua) -> Option<Site> {
        let (chunk, line) = call_site(lua)?;
        if is_library(&chunk) {
            let unit = super::update(lua, |cx, shared| {
                let (unit, _) = shared.units.owner(cx.editor());
                cx.editor().units.get(unit).map(|u| u.name.to_string())
            })
            .ok()
            .flatten()?;
            return Some(Site::of_chunk(&unit, 0, None));
        }
        Some(Site::of_chunk(&chunk, line, None))
    }

    fn scheme(lua: &Lua, chunk: &str) -> mlua::Result<Site> {
        let chunk = chunk.strip_prefix('@').unwrap_or(chunk);
        let user = user_scheme_text(lua, chunk)?;
        Ok(Site::of_chunk(chunk, 0, user))
    }

    fn of_chunk(chunk: &str, line: u32, user: Option<Arc<str>>) -> Site {
        Site {
            file: shown_file(chunk),
            line,
            rows: match user {
                Some(text) => Some(Rc::new(RowSource::loaded(text))),
                None => shipped_file(chunk).map(|path| row_source(&path)),
            },
        }
    }

    fn file_only(&self) -> Noted {
        Noted::At(Origin {
            file: Arc::clone(&self.file),
            line: 0,
        })
    }

    fn origin(&self, map: &Arc<str>, keys: &str) -> Noted {
        match &self.rows {
            Some(rows) => Noted::row(
                Arc::clone(&self.file),
                self.line,
                Rc::clone(rows),
                Arc::clone(map),
                keys,
            ),
            None => Noted::At(Origin {
                file: Arc::clone(&self.file),
                line: self.line,
            }),
        }
    }
}

/// The file and line of the script that called, or its unit's name behind library code alone.
pub(crate) fn written_at(lua: &Lua) -> mlua::Result<Arc<str>> {
    let site = (1..)
        .map_while(|level| frame_site(lua, level))
        .flatten()
        .find(|(chunk, _)| !is_library(chunk));
    if let Some((chunk, line)) = site {
        return Ok(Arc::from(format!("{}:{line}", shown_file(&chunk))));
    }
    super::update(lua, |cx, shared| {
        let (unit, _) = shared.units.owner(cx.editor());
        let unit = cx.editor().units.get(unit);
        unit.map_or_else(|| Arc::from("?"), |unit| Arc::clone(&unit.name))
    })
}

/// Where a table of the calling script, or of the scheme file `chunk`, writes each of its keys.
pub(super) fn keys_written_at(
    lua: &Lua,
    chunk: Option<&str>,
    table: &str,
    keys: &[&str],
) -> mlua::Result<Vec<Arc<str>>> {
    let site = match chunk {
        Some(chunk) => Some(Site::scheme(lua, chunk)?),
        None => Site::table(lua),
    };
    let table: Arc<str> = Arc::from(table);
    Ok(keys
        .iter()
        .map(|key| {
            let origin = site
                .as_ref()
                .map(|site| site.origin(&table, key).origin().to_string());
            Arc::from(origin.unwrap_or_default())
        })
        .collect())
}

/// The line of a scheme's file that holds the string `name`.
fn string_written_at(lua: &Lua, chunk: &str, name: &str) -> mlua::Result<Arc<str>> {
    let chunk = chunk.strip_prefix('@').unwrap_or(chunk);
    let user = user_scheme_text(lua, chunk)?;
    let text = user
        .as_deref()
        .or_else(|| embed::source(chunk))
        .unwrap_or_default();
    let (double, single) = (format!("\"{name}\""), format!("'{name}'"));
    let line = text
        .lines()
        .position(|l| l.contains(&double) || l.contains(&single));
    let file = shown_file(chunk);
    Ok(match line {
        Some(line) => Arc::from(format!("{file}:{}", line + 1)),
        None => file,
    })
}

fn frame_site(lua: &Lua, level: usize) -> Option<Option<(String, u32)>> {
    lua.inspect_stack(level, |frame| {
        let chunk = frame.source().source?.strip_prefix('@')?.to_owned();
        let line = u32::try_from(frame.current_line()?).ok()?;
        Some((chunk, line))
    })
}

/// Skip mlua's poll loop and C frames to find the Lua caller.
pub(super) fn call_site(lua: &Lua) -> Option<(String, u32)> {
    (1..).map_while(|level| frame_site(lua, level)).find_map(|at| at)
}

fn is_library(chunk: &str) -> bool {
    chunk.starts_with("ned/")
}

pub(super) fn shown_file(chunk: &str) -> Arc<str> {
    shipped_file(chunk)
        .and_then(|path| path.strip_prefix("ned/").map(Arc::from))
        .unwrap_or_else(|| Arc::from(chunk))
}

fn user_scheme_text(lua: &Lua, chunk: &str) -> mlua::Result<Option<Arc<str>>> {
    if shipped_file(chunk).is_some() {
        return Ok(None);
    }
    super::core(lua)?
        .read(|r| unit::user_scheme_text(r.editor(), chunk))
        .map_err(|err| super::reentrant(lua, err))
}

fn shipped_file(chunk: &str) -> Option<String> {
    let path = match chunk.strip_prefix(KEY_FILE_UNIT) {
        Some(area) => format!("ned/keys/{area}.lua"),
        None => chunk.to_owned(),
    };
    embed::source(&path).is_some().then_some(path)
}

thread_local! {
    static ROWS: RefCell<HashMap<String, Rc<RowSource>>> = RefCell::new(HashMap::new());
}

fn row_source(path: &str) -> Rc<RowSource> {
    ROWS.with_borrow_mut(|all| {
        if let Some(rows) = all.get(path) {
            return Rc::clone(rows);
        }
        let rows = Rc::new(RowSource::shipped(embed::source(path).unwrap_or_default()));
        all.insert(path.to_owned(), Rc::clone(&rows));
        rows
    })
}

/// Keep the old bindings so a failed scheme swap can restore them.
pub(crate) struct MapsHandle(RefCell<Option<MapsBound>>);

struct MapsBound {
    bound: Vec<map::Bound>,
    made: Vec<MapRow>,
    lambdas: Vec<Lambda>,
}

struct MapRow {
    map: Arc<str>,
    keys: String,
    slot: SlotKey,
    binding: Binding,
    origin: Option<Noted>,
}

fn row_location(origin: Option<&Noted>, map: &str, keys: &str) -> Option<String> {
    let origin = origin?.origin();
    Some(format!("{origin}: {map} {keys:?}: "))
}

fn row_error(lua: &Lua, err: RegisterError, at: Option<String>) -> mlua::Error {
    match at {
        Some(at) => error::failed(err.kind(), format!("{at}{err}")),
        None => super::refused(lua, err),
    }
}

impl UserData for MapsHandle {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("remove", |lua, this, ()| {
            super::update(lua, |cx, _| {
                if let Some(maps) = this.0.borrow_mut().take() {
                    unwind(cx.editor(), &maps.bound);
                    forget_lambdas(cx.editor(), &maps.lambdas);
                }
            })
        });
    }
}

#[derive(Clone, Default)]
struct RowNote {
    /// The chunk `sources` names for this row, e.g. an inherited file. Otherwise the map's source applies.
    file: Option<Rc<str>>,
    /// `None` uses the bound keys. `Some(Some(keys))` uses the original keys before a layout move.
    /// `Some(None)` gives only the file when the row can't be located by key.
    row: Option<Option<String>>,
    map: Option<Arc<str>>,
}

struct RowNotes {
    origins: Option<Table>,
    sources: Option<Table>,
    chunks: Vec<Rc<str>>,
}

impl RowNotes {
    fn of_map(&self, map: &str) -> mlua::Result<(Option<Table>, Option<Table>)> {
        let of = |table: &Option<Table>| match table {
            Some(table) => table.raw_get::<Option<Table>>(map),
            None => Ok(None),
        };
        Ok((of(&self.origins)?, of(&self.sources)?))
    }

    fn of_row(
        &mut self,
        (origins, sources): &(Option<Table>, Option<Table>),
        keys: &mlua::Value,
    ) -> mlua::Result<RowNote> {
        let row = match origins {
            Some(rows) => match rows.raw_get::<mlua::Value>(keys)? {
                mlua::Value::Nil => None,
                value => Some(value.as_string().map(|s| s.to_string_lossy())),
            },
            None => None,
        };
        let file = match sources {
            Some(files) => match files.raw_get::<mlua::Value>(keys)? {
                // A scheme row can move to another map through a named prefix.
                mlua::Value::Table(source) => {
                    let chunk: mlua::LuaString = source.get("chunk")?;
                    return Ok(RowNote {
                        file: Some(self.chunk(&chunk.as_bytes())),
                        row: Some(Some(source.get("keys")?)),
                        map: Some(Arc::from(source.get::<String>("map")?)),
                    });
                }
                mlua::Value::String(chunk) => Some(self.chunk(&chunk.as_bytes())),
                _ => None,
            },
            None => None,
        };
        Ok(RowNote { file, row, map: None })
    }

    fn chunk(&mut self, bytes: &[u8]) -> Rc<str> {
        if let Some(chunk) = self.chunks.iter().find(|c| c.as_bytes() == bytes) {
            return Rc::clone(chunk);
        }
        let chunk: Rc<str> = Rc::from(String::from_utf8_lossy(bytes));
        self.chunks.push(Rc::clone(&chunk));
        chunk
    }
}

/// Swap all maps in one editor update so no partial layout is visible.
fn set_maps(
    lua: &Lua,
    (maps, replacing, opts): (Table, Option<AnyUserData>, Option<Table>),
) -> mlua::Result<MapsHandle> {
    let (source, mut notes) = match &opts {
        Some(opts) => {
            refuse_unknown(
                lua,
                opts,
                &["source", "origins", "sources"],
                "ned.keymap.set_maps",
            )?;
            (
                opts.get::<Option<String>>("source")?,
                RowNotes {
                    origins: opts.get::<Option<Table>>("origins")?,
                    sources: opts.get::<Option<Table>>("sources")?,
                    chunks: Vec::new(),
                },
            )
        }
        None => (
            None,
            RowNotes {
                origins: None,
                sources: None,
                chunks: Vec::new(),
            },
        ),
    };
    let site = match source {
        Some(chunk) => Some(Site::scheme(lua, &chunk)?),
        None => Site::table(lua),
    };
    let (made, lambdas) = with_lambdas(lua, |lambdas| {
        let mut made = Vec::new();
        for pair in maps.pairs::<mlua::Value, Table>() {
            let (map, bindings) = pair?;
            let map: Arc<str> = Arc::from(map_arg(lua, map, "map")?);
            let tables = notes.of_map(&map)?;
            for pair in bindings.pairs::<mlua::Value, mlua::Value>() {
                let (key, binding) = pair?;
                let note = notes.of_row(&tables, &key)?;
                let keys = String::from_lua(key, lua)?;
                let binding = match map_binding(lua, binding, lambdas) {
                    Ok(binding) => binding,
                    Err(err) => {
                        let from = super::core(lua)?
                            .read(|r| {
                                row_origin(r.editor(), &mut HashMap::new(), &note, site.as_ref(), &map, &keys)
                            })
                            .map_err(|e| super::reentrant(lua, e))?;
                        let Some(at) = row_location(from.as_ref(), &map, &keys) else {
                            return Err(err);
                        };
                        return Err(error::failed(error::kind_of(&err), format!("{at}{err}")));
                    }
                };
                made.push((Arc::clone(&map), keys, binding, note));
            }
        }
        // Different prefixes can reach the same slot. Sort so Lua table order can't pick the winner.
        made.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
        // Parse before removing the old handle. Reinstalling a covered row would put it
        // above a later binding of the same class.
        super::core(lua)?
            .read(|r| {
                let mut sites = HashMap::new();
                made.into_iter()
                    .map(|(map, keys, binding, note)| {
                        let origin = row_origin(r.editor(), &mut sites, &note, site.as_ref(), &map, &keys);
                        let slot = SlotKey::parse_binding(&keys)
                            .map_err(|err| (err, row_location(origin.as_ref(), &map, &keys)))?;
                        Ok(MapRow {
                            map,
                            keys,
                            slot,
                            binding,
                            origin,
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()
            })
            .map_err(|err| super::reentrant(lua, err))?
            .map_err(|(err, at)| row_error(lua, err, at))
    })?;
    let handle = match &replacing {
        Some(handle) => match handle.borrow::<MapsHandle>() {
            Ok(handle) => Some(handle),
            Err(err) => {
                super::update(lua, |cx, _| forget_lambdas(cx.editor(), &lambdas))?;
                return Err(err);
            }
        },
        None => None,
    };
    let count = u32::try_from(made.len()).unwrap_or(u32::MAX);
    let swapped = super::update(lua, |cx, shared| {
        let replaced = handle.as_ref().and_then(|h| h.0.borrow_mut().take());
        let (unit, class) = shared.units.owner(cx.editor());
        if let Some(old) = &replaced {
            unwind(cx.editor(), &old.bound);
        }
        let mut reg = Registrar::new(cx.editor(), unit, class);
        match bind_each(&mut reg, &made) {
            Ok(bound) => {
                if let Some(old) = &replaced {
                    forget_lambdas(reg.editor(), &old.lambdas);
                }
                Ok(bound)
            }
            Err((bound, err)) => {
                // `bind_each` stops at the first refusal, so the next row is the one that failed.
                let at = made
                    .get(bound.len())
                    .and_then(|row| row_location(row.origin.as_ref(), &row.map, &row.keys));
                // The old maps need their slots back before they can be rebound.
                unwind(reg.editor(), &bound);
                forget_lambdas(reg.editor(), &lambdas);
                let mut restore_error = None;
                if let (Some(handle), Some(mut old)) = (&handle, replaced) {
                    old.bound = match bind_each(&mut reg, &old.made) {
                        Ok(bound) => bound,
                        Err((partial, refusal)) => {
                            unwind(reg.editor(), &partial);
                            restore_error = Some(refusal);
                            Vec::new()
                        }
                    };
                    *handle.0.borrow_mut() = Some(old);
                }
                Err(Box::new((err, at, restore_error)))
            }
        }
    })?;
    match swapped {
        Ok(bound) => {
            bound_rows(lua, count)?;
            Ok(MapsHandle(RefCell::new(Some(MapsBound { bound, made, lambdas }))))
        }
        Err(refusal) => {
            let (err, at, restore_error) = *refusal;
            if let Some(restore) = restore_error {
                return Err(error::failed(
                    err.kind(),
                    format!(
                        "{}{err}; restoring previous bindings failed: {restore}",
                        at.unwrap_or_default()
                    ),
                ));
            }
            Err(row_error(lua, err, at))
        }
    }
}

fn row_origin(
    ed: &Editor,
    sites: &mut HashMap<Rc<str>, Site>,
    note: &RowNote,
    site: Option<&Site>,
    map: &Arc<str>,
    keys: &str,
) -> Option<Noted> {
    let site = match &note.file {
        Some(chunk) => Some(&*sites.entry(Rc::clone(chunk)).or_insert_with(|| {
            let chunk = chunk.strip_prefix('@').unwrap_or(chunk);
            let user = shipped_file(chunk)
                .is_none()
                .then(|| unit::user_scheme_text(ed, chunk))
                .flatten();
            Site::of_chunk(chunk, 0, user)
        })),
        None => site,
    }?;
    Some(match &note.row {
        Some(Some(row)) => site.origin(note.map.as_ref().unwrap_or(map), row),
        Some(None) => site.file_only(),
        None => site.origin(map, keys),
    })
}

fn bind_each(
    reg: &mut Registrar<'_>,
    made: &[MapRow],
) -> Result<Vec<map::Bound>, (Vec<map::Bound>, RegisterError)> {
    let mut bound = Vec::with_capacity(made.len());
    for row in made {
        match map::bind_slot(reg, &row.map, &row.keys, row.slot.clone(), row.binding.clone()) {
            Ok(b) => {
                if let Some(origin) = &row.origin {
                    source::note(reg.editor(), &b, origin.clone());
                }
                bound.push(b);
            }
            Err(err) => return Err((bound, err)),
        }
    }
    Ok(bound)
}

fn bound_rows(lua: &Lua, count: u32) -> mlua::Result<()> {
    let shared = Shared::of(lua)?;
    shared.units.count(|r| r.bindings += count);
    if shared.units.running().is_none() {
        super::update(lua, |cx, shared| {
            let (unit, class) = shared.units.owner(cx.editor());
            if class != OwnerClass::Scheme {
                unit::report_keymap_warnings(cx.editor(), unit, class);
            }
        })?;
    }
    Ok(())
}

fn bind_all(
    lua: &Lua,
    map: &str,
    bindings: Vec<(String, Binding)>,
    site: Option<&Site>,
) -> mlua::Result<Vec<map::Bound>> {
    let count = u32::try_from(bindings.len()).unwrap_or(u32::MAX);
    let shared_map: Arc<str> = Arc::from(map);
    let bound = super::update(lua, |cx, shared| {
        let (unit, class) = shared.units.owner(cx.editor());
        let mut reg = Registrar::new(cx.editor(), unit, class);
        let mut bound = Vec::with_capacity(bindings.len());
        for (keys, binding) in bindings {
            match map::bind_explicit(&mut reg, map, &keys, binding) {
                Ok(b) => {
                    if let Some(site) = site {
                        source::note(reg.editor(), &b, site.origin(&shared_map, &keys));
                    }
                    bound.push(b);
                }
                Err(err) => {
                    unwind(reg.editor(), &bound);
                    return Err((err, keys));
                }
            }
        }
        Ok(bound)
    })?
    .map_err(|(err, keys)| {
        if let Some(site) = site {
            let origin = site.origin(&shared_map, &keys).origin();
            if origin.line != 0 {
                return error::failed(err.kind(), format!("{origin}: {err}"));
            }
        }
        super::refused(lua, err)
    })?;
    bound_rows(lua, count)?;
    Ok(bound)
}

/// Two different prefixes may reach the same slot. Undo the last change first.
fn unwind(ed: &mut Editor, bound: &[map::Bound]) {
    for b in bound.iter().rev() {
        map::unbind(ed, b);
    }
}

fn unbinding(bound: Vec<map::Bound>, lambdas: Vec<Lambda>) -> Registration {
    Registration::new(move |cx| {
        unwind(cx.editor(), &bound);
        forget_lambdas(cx.editor(), &lambdas);
    })
}

/// An exported slot can combine several owners' rows, in lookup order.
fn map_binding(lua: &Lua, value: mlua::Value, made: &mut Vec<Lambda>) -> mlua::Result<Binding> {
    if let mlua::Value::Table(spec) = &value
        && let Some(mut choices) = spec.raw_get::<Option<Vec<mlua::Value>>>("choices")?
    {
        refuse_unknown(lua, spec, &["choices"], "binding")?;
        let last = choices
            .pop()
            .ok_or_else(|| mlua::Error::runtime("choices needs a binding"))?;
        let mut result = binding_of(lua, last, made)?;
        for row in choices.into_iter().rev() {
            let mut next = binding_of(lua, row, made)?;
            let Binding::When(_, condition) = &mut next else {
                return Err(mlua::Error::runtime("only the last choice can omit when"));
            };
            condition.otherwise = Some(Box::new(result));
            result = next;
        }
        return Ok(result);
    }
    binding_of(lua, value, made)
}

fn binding_of(lua: &Lua, value: mlua::Value, made: &mut Vec<Lambda>) -> mlua::Result<Binding> {
    match value {
        mlua::Value::Table(spec) => {
            let mut inner = if let Some(name) = spec.get::<Option<String>>("keymap")? {
                refuse_unknown(lua, &spec, &["keymap", "when"], "prefix")?;
                Binding::Prefix(reference(lua, name)?.id)
            } else {
                refuse_unknown(
                    lua,
                    &spec,
                    &["cmd", "when", "args", "prefix", "repeats", "timeout"],
                    "binding",
                )?;
                plain_binding(lua, spec.get("cmd")?, made)?
            };
            if let Some(rule) = repeat_of(lua, spec.get("repeats")?, spec.get("timeout")?, "binding")? {
                with_repeat(lua, &mut inner, rule)?;
            }
            if let Some(prefix) = spec.get::<Option<mlua::Value>>("prefix")? {
                let Binding::Command(call) = &mut inner else {
                    return Err(error::raise(
                        lua,
                        ErrorKind::InvalidArgument,
                        "binding field `prefix` needs a command in `cmd`",
                    ));
                };
                call.prefix = Some(super::command::prefix_scale_of(lua, prefix)?);
            }
            if let Some(args) = spec.get::<Option<Table>>("args")? {
                let Binding::Command(call) = &mut inner else {
                    return Err(error::raise(
                        lua,
                        ErrorKind::InvalidArgument,
                        "binding field `args` needs a command in `cmd`",
                    ));
                };
                call.args = Some(super::command::script_values(lua, &args)?);
            }
            match spec.get::<mlua::Value>("when")? {
                mlua::Value::Nil => Ok(inner),
                mlua::Value::Function(when) => {
                    let script = LuaKeyScript::of(&Shared::of(lua)?, when);
                    Ok(Binding::when(inner, Predicate::Script(script)))
                }
                mlua::Value::String(name) => {
                    let name = name.to_str()?;
                    match super::update(lua, |cx, _| map::named_predicate(cx.editor(), &name))? {
                        Some(predicate) => Ok(Binding::when(inner, predicate)),
                        None => Err(super::refused(lua, unknown("key predicate", &name))),
                    }
                }
                _ => Err(error::raise(
                    lua,
                    ErrorKind::InvalidArgument,
                    "binding field `when` is a function or the name of a key predicate",
                )),
            }
        }
        value => plain_binding(lua, value, made),
    }
}

/// `false` hides lower owner classes and parent maps.
fn plain_binding(lua: &Lua, value: mlua::Value, made: &mut Vec<Lambda>) -> mlua::Result<Binding> {
    if let Some(handle) = super::cmd::handle_of(&value) {
        return Ok(handle.binding());
    }
    match value {
        mlua::Value::Function(func) => {
            let lambda = lambda(lua, func)?;
            let binding = Binding::command(&lambda.name);
            made.push(lambda);
            Ok(binding)
        }
        mlua::Value::String(name) => {
            let name = name.to_str()?;
            Ok(if &*name == "undefined" {
                Binding::Undefined
            } else {
                Binding::command(&name)
            })
        }
        mlua::Value::Boolean(false) => Ok(Binding::Hide),
        mlua::Value::UserData(map) if map.is::<KeymapRef>() => {
            Ok(Binding::Prefix(map.borrow::<KeymapRef>()?.id))
        }
        _ => Err(error::raise(
            lua,
            ErrorKind::InvalidArgument,
            "a binding is a command name or handle, a function, \"undefined\", false, ned.keymap.ref(map) or {cmd = …, when = fn}",
        )),
    }
}

#[derive(Clone, Debug)]
struct Lambda {
    id: CommandId,
    name: Arc<str>,
    /// Where its function is defined (`lambda@init.lua:12`).
    place: Arc<str>,
    /// Suffix at this location. The first has none.
    number: u32,
    /// Names and ids can be reused after removal.
    serial: u64,
    /// Identifies this use of the command.
    used: u64,
}

struct Live {
    first: Lambda,
    function: usize,
    unit: UnitId,
    uses: BTreeSet<u64>,
}

/// One unit shares a command across bindings of the same function until its last use.
/// Reuse numbers so rebinding a closure doesn't keep allocating command names.
#[derive(Default)]
struct Lambdas {
    places: HashMap<Arc<str>, Numbers>,
    live: HashMap<CommandId, Live>,
    of_function: HashMap<(UnitId, usize), CommandId>,
    serial: u64,
}

#[derive(Default)]
struct Numbers {
    high: u32,
    free: BTreeSet<u32>,
}

impl Numbers {
    fn take(&mut self) -> u32 {
        self.free.pop_first().unwrap_or_else(|| {
            self.high += 1;
            self.high
        })
    }
}

fn lambda_name(place: &str, number: u32) -> String {
    if number == 1 {
        place.to_owned()
    } else {
        format!("{place}#{number}")
    }
}

/// A refused binding must leave no anonymous commands behind.
fn with_lambdas<T>(
    lua: &Lua,
    f: impl FnOnce(&mut Vec<Lambda>) -> mlua::Result<T>,
) -> mlua::Result<(T, Vec<Lambda>)> {
    let mut made = Vec::new();
    match f(&mut made) {
        Ok(value) => Ok((value, made)),
        Err(err) => {
            if !made.is_empty() {
                super::update(lua, |cx, _| forget_lambdas(cx.editor(), &made))?;
            }
            Err(err)
        }
    }
}

fn record_lambda_use(ed: &mut Editor, unit: UnitId, lambda: &Lambda) {
    let forget = lambda.clone();
    ed.units.record(
        unit,
        Box::new(move |cx| forget_lambdas(cx.editor(), std::slice::from_ref(&forget))),
    );
}

fn forget_lambdas(ed: &mut Editor, lambdas: &[Lambda]) {
    for lambda in lambdas {
        let all = ed.ext.get_or_default::<Lambdas>();
        let Some(live) = all
            .live
            .get_mut(&lambda.id)
            .filter(|live| live.first.serial == lambda.serial)
        else {
            continue;
        };
        live.uses.remove(&lambda.used);
        if !live.uses.is_empty() {
            continue;
        }
        let function = (live.unit, live.function);
        all.live.remove(&lambda.id);
        all.of_function.remove(&function);
        all.places
            .entry(Arc::clone(&lambda.place))
            .or_default()
            .free
            .insert(lambda.number);
        ed.reg.commands.remove_command(lambda.id);
    }
}

fn lambda(lua: &Lua, func: Function) -> mlua::Result<Lambda> {
    let function = func.to_pointer() as usize;
    let reused = super::update(lua, |cx, shared| {
        let ed = cx.editor();
        let (unit, _) = shared.units.owner(ed);
        let all = ed.ext.get_or_default::<Lambdas>();
        let id = *all.of_function.get(&(unit, function))?;
        all.serial += 1;
        let used = all.serial;
        let live = all.live.get_mut(&id)?;
        live.uses.insert(used);
        let lambda = Lambda {
            used,
            ..live.first.clone()
        };
        record_lambda_use(ed, unit, &lambda);
        Some(lambda)
    })?;
    if let Some(lambda) = reused {
        return Ok(lambda);
    }
    let origin = origin_of(&func);
    let file = std::path::Path::new(&*origin.file)
        .file_name()
        .map_or_else(|| origin.file.to_string(), |f| f.to_string_lossy().into_owned());
    let place: Arc<str> = Arc::from(format!("lambda@{file}:{}", origin.line));
    let doc = format!(
        "Runs the function bound to a key at {}:{}.",
        origin.file, origin.line
    );
    let shared = Shared::of(lua)?;
    let script = Rc::new(LuaFn::command(&shared, func, Convention::Command)?);
    let run = shared.held.insert(Held::Function(script));
    let made = super::update(lua, |cx, shared| {
        let ed = cx.editor();
        let taken = |ed: &Editor, name: &str| {
            let commands = &ed.reg.commands;
            commands
                .id(name)
                .and_then(|id| commands.get(id))
                .is_some_and(|def| super::help::is_defined(commands, def))
        };
        // Permanently skip names taken by other commands.
        let (number, name) = loop {
            let number = ed
                .ext
                .get_or_default::<Lambdas>()
                .places
                .entry(Arc::clone(&place))
                .or_default()
                .take();
            let name = lambda_name(&place, number);
            if !taken(ed, &name) {
                break (number, name);
            }
        };
        let (unit, class) = shared.units.owner(ed);
        let def = CommandDef::at(
            StaticPlace::Internal,
            &name,
            &doc,
            Handler::Script {
                run,
                per_selection: false,
            },
        )
        .with_flags(ned_core::CmdFlags::ANONYMOUS);
        let id = match Registrar::new(ed, unit, class).command(def) {
            Ok(id) => id,
            Err(err) => {
                let all = ed.ext.get_or_default::<Lambdas>();
                all.places
                    .entry(Arc::clone(&place))
                    .or_default()
                    .free
                    .insert(number);
                return Err(err);
            }
        };
        let all = ed.ext.get_or_default::<Lambdas>();
        all.serial += 1;
        let lambda = Lambda {
            id,
            name: Arc::from(name),
            place,
            number,
            serial: all.serial,
            used: all.serial,
        };
        all.live.insert(
            id,
            Live {
                first: lambda.clone(),
                function,
                unit,
                uses: BTreeSet::from([lambda.used]),
            },
        );
        all.of_function.insert((unit, function), id);
        record_lambda_use(ed, unit, &lambda);
        Ok::<_, RegisterError>(lambda)
    })?
    .map_err(|err| super::refused(lua, err))?;
    shared.units.count(|r| r.commands += 1);
    Ok(made)
}

fn global(lua: &Lua, (keys, binding): (String, mlua::Value)) -> mlua::Result<Registration> {
    let site = Site::call(lua);
    let (bound, lambdas) = with_lambdas(lua, |made| {
        let binding = binding_of(lua, binding, made)?;
        bind_all(lua, "global", vec![(keys, binding)], site.as_ref())
    })?;
    Ok(unbinding(bound, lambdas))
}

/// Unnamed predicates read back as `true`.
enum Shown {
    Command(CommandCall),
    Undefined,
    Hide,
    Prefix(KeymapRef),
    When(Box<Shown>, Option<Arc<str>>),
}

impl Shown {
    fn of(ed: &Editor, binding: &Binding) -> Shown {
        match binding {
            Binding::Command(call) => Shown::Command(call.clone()),
            Binding::Undefined => Shown::Undefined,
            Binding::Hide => Shown::Hide,
            Binding::Prefix(id) => Shown::Prefix(keymap_ref(ed, *id)),
            Binding::When(inner, condition) => Shown::When(
                Box::new(Shown::of(ed, inner)),
                condition.predicate.name().map(Arc::from),
            ),
        }
    }

    fn into_lua(self, lua: &Lua) -> mlua::Result<mlua::Value> {
        Ok(match self {
            Shown::Command(call)
                if call.prefix.is_none() && call.args.is_none() && shown_rule(&call).is_none() =>
            {
                mlua::Value::String(lua.create_string(&*call.name)?)
            }
            Shown::Command(call) => mlua::Value::Table(call_table(lua, &call)?),
            Shown::Undefined => mlua::Value::String(lua.create_string("undefined")?),
            Shown::Hide => mlua::Value::Boolean(false),
            Shown::Prefix(map) => mlua::Value::UserData(lua.create_userdata(map)?),
            Shown::When(inner, name) => {
                let spec = match *inner {
                    Shown::Command(call) => call_table(lua, &call)?,
                    other => {
                        let spec = lua.create_table()?;
                        spec.set("cmd", other.into_lua(lua)?)?;
                        spec
                    }
                };
                match name {
                    Some(name) => spec.set("when", &*name)?,
                    None => spec.set("when", true)?,
                }
                mlua::Value::Table(spec)
            }
        })
    }
}

fn call_table(lua: &Lua, call: &CommandCall) -> mlua::Result<Table> {
    let spec = lua.create_table()?;
    spec.set("cmd", &*call.name)?;
    match call.prefix {
        Some(PrefixScale::Times(n)) => spec.set("prefix", n)?,
        Some(PrefixScale::Universal) => spec.set("prefix", "C-u")?,
        None => {}
    }
    if let Some(args) = &call.args {
        let shared = Shared::of(lua)?;
        let list = lua.create_table()?;
        for value in args.iter() {
            list.push(convert::to_lua(lua, &shared, value)?)?;
        }
        spec.set("args", list)?;
    }
    match shown_rule(call) {
        Some(Repeat::Off) => spec.set("repeats", false)?,
        Some(Repeat::Key { key, timeout }) => {
            match key {
                Some(key) => spec.set("repeats", key.to_string())?,
                None => spec.set("repeats", true)?,
            }
            if let Some(timeout) = timeout {
                spec.set("timeout", timeout.as_secs_f64())?;
            }
        }
        Some(Repeat::Group(_)) | None => {}
    }
    Ok(spec)
}

// A row displaced by a leader was never installed. Turn its handles into plain scheme fields.
fn export_row(lua: &Lua, value: mlua::Value) -> mlua::Result<mlua::Value> {
    let cmd = match &value {
        mlua::Value::Table(t) => t.get("cmd")?,
        other => other.clone(),
    };
    let spec = if let Some(handle) = super::cmd::handle_of(&cmd)
        && let Binding::Command(call) = handle.binding()
    {
        call_table(lua, &call)?
    } else if let (Some(name), _) = prefix_name(&cmd)? {
        let table = lua.create_table()?;
        table.set("keymap", name)?;
        table
    } else {
        return Ok(value);
    };
    if let mlua::Value::Table(t) = value {
        for pair in t.pairs::<String, mlua::Value>() {
            let (field, value) = pair?;
            if field != "cmd" {
                spec.set(field, value)?;
            }
        }
    }
    Ok(mlua::Value::Table(spec))
}

/// Repeat groups keep their rules on the group's own keys.
fn shown_rule(call: &CommandCall) -> Option<Repeat> {
    call.repeat.filter(|rule| !matches!(rule, Repeat::Group(_)))
}

fn keymap_ref(ed: &Editor, id: KeymapId) -> KeymapRef {
    let name = ed
        .reg
        .keymaps
        .get(id)
        .map_or_else(|| Arc::from(format!("#{}", id.0)), |km| Arc::clone(&km.name));
    KeymapRef { id, name }
}

fn reference(lua: &Lua, name: String) -> mlua::Result<KeymapRef> {
    places::check_name(&name, "place").map_err(|err| super::refused(lua, err))?;
    crate::module::prepare_menu(lua, &name)?;
    super::update(lua, |cx, shared| {
        let (unit, class) = shared.units.owner(cx.editor());
        let id = Registrar::new(cx.editor(), unit, class).keymap_id(&name);
        KeymapRef {
            id,
            name: Arc::from(name.as_str()),
        }
    })
}

fn map_arg(lua: &Lua, value: mlua::Value, field: &str) -> mlua::Result<String> {
    match value {
        mlua::Value::String(name) => {
            let name = name.to_str()?;
            places::check_name(&name, "place").map_err(|err| super::refused(lua, err))?;
            crate::module::prepare_menu(lua, &name)?;
            Ok(name.to_owned())
        }
        mlua::Value::UserData(map) if map.is::<KeymapRef>() => {
            // A live handle can address an implicit prefix with a space in its name.
            let map = map.borrow::<KeymapRef>()?;
            super::core(lua)?
                .read(|r| r.editor().reg.keymaps.name_of(map.id).map(ToString::to_string))
                .map_err(|err| super::reentrant(lua, err))?
                .ok_or_else(|| super::refused(lua, unknown("keymap", &map.name)))
        }
        _ => Err(error::raise(
            lua,
            ErrorKind::InvalidArgument,
            format!("`{field}` is a keymap name or ned.keymap.ref(name)"),
        )),
    }
}

fn define(lua: &Lua, (name, spec): (String, Option<Table>)) -> mlua::Result<KeymapRef> {
    define_in(lua, name, spec, None)
}

// The scheme watcher outlives its maps. Give their definitions one rollback of their own.
fn layout_definitions(lua: &Lua, chunk: String) -> mlua::Result<(Registration, Function)> {
    let (part, handle) = super::update(lua, |cx, shared| {
        let ed = cx.editor();
        let (unit, _) = shared.units.owner(ed);
        let part = ed.units.open_part(shown_file(chunk.trim_start_matches('@')));
        let undo = move |cx: &mut ned_core::Cx<'_>| {
            ned_core::unit::rollback(cx, part);
        };
        ed.units.record(unit, Box::new(undo));
        (part, Registration::new(undo))
    })?;
    let install = lua.create_function(move |lua, (name, spec)| define_in(lua, name, spec, Some(part)))?;
    Ok((handle, install))
}

fn define_in(lua: &Lua, name: String, spec: Option<Table>, part: Option<UnitId>) -> mlua::Result<KeymapRef> {
    let (doc, parents) = match &spec {
        Some(spec) => {
            refuse_unknown(lua, spec, &["doc", "parents"], "ned.keymap.define")?;
            let parents = match spec.get::<Option<Table>>("parents")? {
                Some(list) => Some(
                    list.sequence_values::<mlua::Value>()
                        .map(|p| map_arg(lua, p?, "parents"))
                        .collect::<mlua::Result<Vec<String>>>()?,
                ),
                None => None,
            };
            (spec.get::<Option<String>>("doc")?, parents)
        }
        None => (None, None),
    };
    if let Some(names) = &parents {
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        mention(lua, Wanted::Place, &names)?;
    }
    let id = super::update(lua, |cx, shared| {
        let (unit, class) = shared.units.owner(cx.editor());
        let mut reg = Registrar::new(cx.editor(), part.unwrap_or(unit), class);
        let parents = parents.map(|names| names.iter().map(|p| reg.keymap_id(p)).collect::<Vec<KeymapId>>());
        map::define(&mut reg, &name, doc.map(Arc::from), parents.as_deref())
    })?
    .map_err(|err| super::refused(lua, err))?;
    Ok(KeymapRef {
        id,
        name: Arc::from(name.as_str()),
    })
}

fn get(
    lua: &Lua,
    (map, keys, opts): (mlua::Value, String, Option<Table>),
) -> mlua::Result<(mlua::Value, Option<&'static str>)> {
    let map = map_arg(lua, map, "map")?;
    let at = SlotKey::parse(&keys).map_err(|err| error::raise(lua, ErrorKind::InvalidArgument, err))?;
    let wanted = match &opts {
        Some(opts) => {
            refuse_unknown(lua, opts, &["class"], "ned.keymap.get")?;
            opts.get::<Option<String>>("class")?
        }
        None => None,
    };
    let core = super::core(lua)?;
    let found = core
        .read(|r| {
            let ed = r.editor();
            let id = ed.reg.keymaps.id(&map)?;
            // An explicit class can select a shadowed binding in the resolved slot.
            let (class, binding, _) = map::slot_at(ed, id, &at)?
                .classes()
                .find(|(class, _, _)| wanted.as_deref().is_none_or(|w| class.name() == w))?;
            Some((Shown::of(ed, binding), class))
        })
        .map_err(|err| super::reentrant(lua, err))?;
    match found {
        Some((shown, class)) => Ok((shown.into_lua(lua)?, Some(class.name()))),
        None => Ok((mlua::Value::Nil, None)),
    }
}

struct Where {
    buffer: Option<BufferId>,
    modal: bool,
}

impl Where {
    fn read(lua: &Lua, opts: Option<Table>, fields: &[&str], what: &str) -> mlua::Result<Where> {
        let Some(opts) = opts else {
            return Ok(Where {
                buffer: None,
                modal: true,
            });
        };
        refuse_unknown(lua, &opts, fields, what)?;
        let buffer = match opts.get::<Option<AnyUserData>>("buffer")? {
            Some(buffer) => Some(buffer.borrow::<Buffer>()?.id()),
            None => None,
        };
        Ok(Where {
            buffer,
            modal: opts.get::<Option<bool>>("modal")?.unwrap_or(true),
        })
    }

    fn view(&self, ed: &Editor) -> Option<ViewId> {
        match self.buffer {
            Some(buffer) => ed.view_showing(buffer),
            None => super::view::focused(ed),
        }
    }
}

struct Answer {
    keys: String,
    outcome: Outcome,
    command: Option<Arc<str>>,
    map: Option<Arc<str>>,
    layer: Option<Arc<str>>,
    class: Option<OwnerClass>,
    via: Option<Via>,
    remapped_from: Option<Arc<str>>,
    shift_translated: bool,
}

impl Answer {
    fn of(ed: &Editor, lookup: &Lookup) -> Answer {
        let command_name = |id| ed.reg.commands.get(id).map(|def| Arc::clone(&def.name));
        let source = lookup.source.as_ref();
        Answer {
            keys: lookup.keys.to_string(),
            outcome: lookup.outcome.clone(),
            command: match lookup.outcome {
                Outcome::Command(id) => command_name(id),
                _ => None,
            },
            map: source.and_then(|s| ed.reg.keymaps.get(s.found.map).map(|km| Arc::clone(&km.name))),
            layer: source.map(|s| describe::layer_name(ed, &s.layer)),
            class: source.map(|s| s.found.class),
            via: source.map(|s| s.found.via),
            remapped_from: source
                .and_then(|s| s.remap.as_ref())
                .and_then(|r| command_name(r.from)),
            shift_translated: source.is_some_and(|s| s.shift_translated),
        }
    }

    fn into_lua(self, lua: &Lua) -> mlua::Result<Table> {
        let t = lua.create_table()?;
        t.set("keys", self.keys)?;
        match self.outcome {
            Outcome::Command(_) => t.set("cmd", self.command.as_deref())?,
            Outcome::Prefix => t.set("prefix", true)?,
            Outcome::Undefined => t.set("undefined", true)?,
            Outcome::Unknown(name) => t.set("unknown", &*name)?,
            Outcome::Aborted => t.set("aborted", true)?,
        }
        t.set("map", self.map.as_deref())?;
        t.set("layer", self.layer.as_deref())?;
        t.set("class", self.class.map(OwnerClass::name))?;
        t.set(
            "via",
            self.via.map(|via| match via {
                Via::Key => "key",
                Via::Default => "default",
                Via::Printable => "printable",
            }),
        )?;
        t.set("remapped_from", self.remapped_from.as_deref())?;
        t.set("shift_translated", self.shift_translated)?;
        Ok(t)
    }
}

fn key_sequence(lua: &Lua, keys: &str) -> mlua::Result<KeySeq> {
    match SlotKey::parse(keys) {
        Ok(SlotKey::Keys(seq)) if seq.remap().is_none() => Ok(seq),
        Ok(_) => Err(error::raise(
            lua,
            ErrorKind::InvalidArgument,
            format!("`{keys}` is not a key sequence"),
        )),
        Err(err) => Err(error::raise(lua, ErrorKind::InvalidArgument, err)),
    }
}

fn terminal_prefix(lua: &Lua, (place, keys, group): (String, String, String)) -> mlua::Result<Registration> {
    super::update(lua, |cx, shared| {
        let ed = cx.editor();
        let (unit, class) = shared.units.owner(ed);
        let mut reg = Registrar::new(ed, unit, class);
        let target = reg.keymap_id(&group);
        Registration::new(leader::terminal(&mut reg, place, keys, target))
    })
}

/// Leader options allow several keys per word. Return the spelling for a binding too.
fn first_chord(lua: &Lua, keys: String) -> mlua::Result<(Option<String>, String)> {
    let seq = leader::parse(&keys).map_err(|err| error::raise(lua, ErrorKind::InvalidArgument, err))?;
    Ok((seq.keys().first().map(ToString::to_string), seq.to_string()))
}

fn lookup(lua: &Lua, (keys, opts): (String, Option<Table>)) -> mlua::Result<Table> {
    let seq = key_sequence(lua, &keys)?;
    let place = Where::read(lua, opts, &["buffer", "modal"], "ned.keymap.lookup")?;
    let core = super::core(lua)?;
    let answer = core
        .read(|r| {
            let view = place.view(r.editor())?;
            let opts = LookupOpts {
                modal: place.modal,
                ..LookupOpts::default()
            };
            let found = resolve::lookup(r, &core, view, seq.keys(), opts);
            Some(Answer::of(r.editor(), &found))
        })
        .map_err(|err| super::reentrant(lua, err))?
        .ok_or_else(|| error::raise(lua, ErrorKind::NotFound, "no window shows that buffer"))?;
    answer.into_lua(lua)
}

fn where_is(lua: &Lua, (command, opts): (String, Option<Table>)) -> mlua::Result<Vec<String>> {
    let place = Where::read(lua, opts, &["buffer"], "ned.keymap.where_is")?;
    let core = super::core(lua)?;
    core.read(|r| {
        let ed = r.editor();
        let (Some(id), Some(view)) = (ed.reg.commands.id(&command), place.view(ed)) else {
            return Vec::new();
        };
        describe::where_is(r, &core, view, id)
            .placements
            .into_iter()
            .map(|p| p.keys.to_string())
            .collect()
    })
    .map_err(|err| super::reentrant(lua, err))
}

fn describe_map(lua: &Lua, map: mlua::Value) -> mlua::Result<Table> {
    let map = map_arg(lua, map, "map")?;
    let core = super::core(lua)?;
    let entries = core
        .read(|r| {
            let ed = r.editor();
            let Some(id) = ed.reg.keymaps.id(&map) else {
                return Vec::new();
            };
            describe::bindings(ed, id)
                .into_iter()
                .map(|e| (e.at.to_string(), Shown::of(ed, &e.binding), e.class, e.shadowed))
                .collect()
        })
        .map_err(|err| super::reentrant(lua, err))?;
    let list = lua.create_table()?;
    for (keys, shown, class, shadowed) in entries {
        let t = lua.create_table()?;
        t.set("keys", keys)?;
        t.set("binding", shown.into_lua(lua)?)?;
        t.set("class", class.name())?;
        t.set(
            "shadowed",
            shadowed.into_iter().map(OwnerClass::name).collect::<Vec<_>>(),
        )?;
        list.push(t)?;
    }
    Ok(list)
}

fn add_layer(lua: &Lua, spec: Table) -> mlua::Result<Registration> {
    refuse_unknown(
        lua,
        &spec,
        &["name", "priority", "map", "when", "state", "mode"],
        "ned.keymap.layer",
    )?;
    let name: String = spec.get("name")?;
    let priority: i32 = spec.get("priority")?;
    let map = map_arg(lua, spec.get("map")?, "map")?;
    let when = spec.get::<Option<Function>>("when")?;
    let state = spec.get::<Option<String>>("state")?;
    let mode = spec.get::<Option<String>>("mode")?;
    if usize::from(when.is_some()) + usize::from(state.is_some()) + usize::from(mode.is_some()) > 1 {
        return Err(error::raise(
            lua,
            ErrorKind::InvalidArgument,
            "a layer takes one of `when`, `state` and `mode`",
        ));
    }
    let shared = Shared::of(lua)?;
    let script = when.map(|f| Predicate::Script(LuaKeyScript::of(&shared, f)));
    let mut needs = Vec::new();
    needs.extend(state.clone().map(|s| (Wanted::State, s)));
    needs.extend(mode.clone().map(|m| (Wanted::Mode, m)));
    unit::after_names(lua, needs, None, move |lua| {
        let registered = super::update(lua, |cx, shared| {
            let (unit, class) = shared.units.owner(cx.editor());
            let ed = cx.editor();
            let when = match (script, state, mode) {
                (Some(predicate), _, _) => LayerWhen::When(predicate),
                (None, Some(state), _) => {
                    LayerWhen::State(ed.reg.states.id(&state).ok_or_else(|| unknown("state", &state))?)
                }
                (None, None, Some(mode)) => {
                    LayerWhen::Mode(ed.reg.modes.id(&mode).ok_or_else(|| unknown("mode", &mode))?)
                }
                (None, None, None) => LayerWhen::Always,
            };
            let mut reg = Registrar::new(ed, unit, class);
            let keymap = reg.keymap(&map);
            let def = LayerDef {
                name: Arc::from(name.as_str()),
                priority,
                keymap,
                when,
                owner: unit,
                registered: 0,
            };
            layer::register(&mut reg, def).map(|()| unit)
        })?;
        let unit = registered.map_err(|err| super::refused(lua, err))?;
        Ok(Registration::new(move |cx| {
            layer::unregister(cx.editor(), &name, unit);
        }))
    })
}

fn unknown(what: &'static str, name: &str) -> RegisterError {
    RegisterError::Unknown {
        what,
        name: Arc::from(name),
    }
}

fn push(lua: &Lua, spec: Table) -> mlua::Result<TransientHandle> {
    refuse_unknown(
        lua,
        &spec,
        &["map", "keep", "timeout_ms", "on_exit", "echo"],
        "ned.keymap.transient",
    )?;
    let map = map_arg(lua, spec.get("map")?, "map")?;
    let shared = Shared::of(lua)?;
    let keep = match spec.get::<mlua::Value>("keep")? {
        mlua::Value::Nil | mlua::Value::Boolean(false) => Keep::OneShot,
        mlua::Value::Boolean(true) => Keep::WhileInMap,
        mlua::Value::String(rule) if &*rule.to_str()? == "oneshot" => Keep::OneShot,
        mlua::Value::String(rule) if &*rule.to_str()? == "in_map" => Keep::WhileInMap,
        mlua::Value::Function(f) => Keep::Script(LuaKeyScript::of(&shared, f)),
        _ => {
            return Err(error::raise(
                lua,
                ErrorKind::InvalidArgument,
                "`keep` is \"oneshot\", \"in_map\", a boolean or a function",
            ));
        }
    };
    let timeout = spec
        .get::<Option<f64>>("timeout_ms")?
        .map(|ms| {
            Duration::try_from_secs_f64(ms / 1000.0).map_err(|_| {
                error::raise(
                    lua,
                    ErrorKind::InvalidArgument,
                    format!("{ms} is not a duration in milliseconds"),
                )
            })
        })
        .transpose()?;
    let on_exit = spec
        .get::<Option<Function>>("on_exit")?
        .map(|f| Callback::Script(Rc::new(LuaFn::new(&shared, f, Convention::Plain))));
    let echo = spec.get::<Option<String>>("echo")?.map(Arc::from);
    let id = super::update(lua, |cx, shared| {
        let (unit, class) = shared.units.owner(cx.editor());
        let keymap = Registrar::new(cx.editor(), unit, class).keymap(&map);
        push_transient(
            cx,
            Transient {
                keymap,
                keep,
                timeout,
                on_exit,
                echo,
            },
        )
    })?;
    Ok(TransientHandle(id))
}

const AREA_LIST: &str = "areas";

fn base_set(lua: &Lua, spec: Table) -> mlua::Result<Registration> {
    refuse_unknown(lua, &spec, &["base", "keys", "replace", "source"], "set")?;
    let invalid = |why: String| error::raise(lua, ErrorKind::InvalidArgument, why);
    match spec.get::<Option<String>>("base")? {
        Some(base) if base == sets::CORE => {}
        Some(base) => {
            return Err(invalid(format!(
                "a key scheme's base is \"{}\", not {base:?}",
                sets::CORE
            )));
        }
        None => {
            return Err(invalid(format!(
                "a key scheme names its base: base = \"{}\"",
                sets::CORE
            )));
        }
    }
    let areas: Vec<String> = spec.get::<Option<Vec<String>>>("keys")?.ok_or_else(|| {
        invalid("a key scheme lists the key files it uses: keys = { \"dir\", … }".to_owned())
    })?;
    // `areas` lists the key files and binds nothing.
    if let Some(unknown) = areas
        .iter()
        .find(|area| *area == AREA_LIST || embed::source(&format!("ned/keys/{area}.lua")).is_none())
    {
        return Err(invalid(format!("keys: ned ships no key file {unknown:?}")));
    }
    let replace: Vec<String> = spec.get::<Option<Vec<String>>>("replace")?.unwrap_or_default();
    let written = match spec.get::<Option<String>>("source")? {
        Some(chunk) => replace
            .iter()
            .map(|name| string_written_at(lua, &chunk, name))
            .collect::<mlua::Result<Vec<_>>>()?,
        None => {
            let at = written_at(lua)?;
            replace.iter().map(|_| Arc::clone(&at)).collect()
        }
    };
    let hidden = super::update(lua, |cx, shared| {
        let (unit, class) = shared.units.owner(cx.editor());
        for (name, at) in replace.iter().zip(written) {
            places::mention(cx.editor(), unit, Wanted::Place, name, at);
        }
        let mut reg = Registrar::new(cx.editor(), unit, class);
        let areas: Vec<&str> = areas.iter().map(String::as_str).collect();
        let names: Vec<&str> = replace.iter().map(String::as_str).collect();
        sets::hide(&mut reg, &areas, &names)
    })?;
    Ok(Registration::new(move |cx| hidden.restore(cx.editor())))
}

fn describe_keys(lua: &Lua, (map, keys): (mlua::Value, String)) -> mlua::Result<Option<Table>> {
    let map = map_arg(lua, map, "map")?;
    let at = SlotKey::parse(&keys).map_err(|err| error::raise(lua, ErrorKind::InvalidArgument, err))?;
    let core = super::core(lua)?;
    let found = core
        .read(|r| {
            let ed = r.editor();
            let root = ed.reg.keymaps.id(&map)?;
            let (id, slot) = map::place_at(ed, root, &at)?;
            let (class, binding, unit) = map::slot_at(ed, root, &at)?.classes().next()?;
            let origin = source::origin(ed, id, slot, class, unit);
            Some((Shown::of(ed, binding), class, origin))
        })
        .map_err(|err| super::reentrant(lua, err))?;
    let Some((shown, class, origin)) = found else {
        return Ok(None);
    };
    let out = lua.create_table()?;
    out.set("binding", shown.into_lua(lua)?)?;
    out.set("class", class.name())?;
    if let Some(origin) = origin {
        out.set("file", &*origin.file)?;
        if origin.line > 0 {
            out.set("line", origin.line)?;
        }
    }
    Ok(Some(out))
}

fn unbound(lua: &Lua, (): ()) -> mlua::Result<Vec<String>> {
    let core = super::core(lua)?;
    core.read(|r| {
        let Some(view) = super::view::focused(r.editor()) else {
            return Vec::new();
        };
        source::unbound(r, &core, view)
            .iter()
            .map(ToString::to_string)
            .collect()
    })
    .map_err(|err| super::reentrant(lua, err))
}

fn reference_sheet(lua: &Lua, (): ()) -> mlua::Result<String> {
    let core = super::core(lua)?;
    let menus = where_is::every(&core);
    core.read(|r| source::reference(r, &core, &menus))
        .map_err(|err| super::reentrant(lua, err))
}

/// The main file must come first. Only the remaining files get an area name.
type SchemeFiles = Vec<(String, Arc<str>)>;

fn scheme_files_of<'f>(
    name: &str,
    files: impl Iterator<Item = (&'f str, Result<Arc<str>, String>)>,
) -> Result<Option<SchemeFiles>, error::Refusal> {
    let (single, init) = (format!("{name}.lua"), format!("{name}/init.lua"));
    let conflict = || {
        (
            ErrorKind::InvalidArgument,
            format!("key scheme {name} is a file and a folder: keep one"),
        )
    };
    let mut main = None;
    let mut folder = Vec::new();
    let mut found = false;
    for (path, text) in files.filter(|(path, _)| unit::scheme_of(path) == Some(name)) {
        let text = text.map_err(|err| {
            (
                ErrorKind::Io,
                format!("cannot read {}/{path}: {err}", unit::SCHEMES_DIR),
            )
        })?;
        found = true;
        if path == single || path == init {
            if main.is_some() {
                return Err(conflict());
            }
            main = Some((path.to_owned(), text));
        } else {
            folder.push((path.to_owned(), text));
        }
    }
    if !found {
        return Ok(None);
    }
    let main = main.ok_or_else(|| {
        (
            ErrorKind::InvalidArgument,
            format!("key scheme {name}: its folder has no init.lua"),
        )
    })?;
    if main.0 == single && !folder.is_empty() {
        return Err(conflict());
    }
    folder.sort();
    let mut out = vec![main];
    out.extend(folder);
    Ok(Some(out))
}

pub(crate) fn schemes(lua: &Lua, (): ()) -> mlua::Result<Vec<String>> {
    super::core(lua)?
        .read(|r| scheme_names(r.editor()))
        .map_err(|err| super::reentrant(lua, err))
}

async fn refresh_schemes(lua: Lua, (): ()) -> mlua::Result<()> {
    unit::reread_user_schemes(&super::core(&lua)?).await;
    Ok(())
}

pub(crate) fn scheme_names(ed: &Editor) -> Vec<String> {
    let mut names: BTreeSet<String> = embed::files()
        .filter_map(|(path, _)| unit::scheme_of(path.strip_prefix(unit::SHIPPED_SCHEMES_DIR)?))
        .map(str::to_owned)
        .collect();
    if let Some(schemes) = ed.ext.get::<UserSchemes>() {
        names.extend(
            schemes
                .files()
                .filter_map(|(path, _)| unit::scheme_of(path).map(str::to_owned)),
        );
    }
    names.into_iter().collect()
}

/// `ned.layouts` compiles user files. Shipped files can use embedded bytecode.
fn scheme_files(lua: &Lua, (name, opts): (String, Option<Table>)) -> mlua::Result<Option<Table>> {
    let shipped = match &opts {
        Some(opts) => {
            refuse_unknown(lua, opts, &["shipped"], "ned.keys.scheme_files")?;
            opts.get::<Option<bool>>("shipped")?.unwrap_or(false)
        }
        None => false,
    };
    if !unit::is_scheme_name(&name) {
        return Err(error::invalid(lua, format!("{name:?} is no key scheme's name")));
    }
    // Use full paths for user files so help and errors can distinguish them from shipped key files.
    let user = if shipped {
        None
    } else {
        let found = super::core(lua)?
            .read(|r| {
                let ed = r.editor();
                let schemes = ed.ext.get::<UserSchemes>()?;
                let files =
                    scheme_files_of(&name, schemes.sources().map(|(path, text)| (path, text.clone())));
                Some(files.map(|found| {
                    found.map(|files| {
                        files
                            .into_iter()
                            .map(|(path, text)| (unit::user_scheme_chunk(ed, &path), path, text))
                            .collect::<Vec<_>>()
                    })
                }))
            })
            .map_err(|err| super::reentrant(lua, err))?;
        found
            .transpose()
            .map_err(|err| error::raise_refusal(lua, err))?
            .flatten()
    };
    let (files, is_user) = match user {
        Some(files) => (files, true),
        None => {
            let embedded = embed::files().filter_map(|(path, text)| {
                Some((path.strip_prefix(unit::SHIPPED_SCHEMES_DIR)?, Ok(Arc::from(text))))
            });
            match scheme_files_of(&name, embedded).map_err(|err| error::raise_refusal(lua, err))? {
                Some(files) => {
                    let named = files
                        .into_iter()
                        .map(|(path, text)| (format!("{}{path}", unit::SHIPPED_SCHEMES_DIR), path, text));
                    (named.collect(), false)
                }
                None => return Ok(None),
            }
        }
    };
    let out = lua.create_table()?;
    for (i, (chunk, path, text)) in files.iter().enumerate() {
        let file = lua.create_table()?;
        file.set("chunk", format!("@{chunk}"))?;
        file.set("source", &**text)?;
        if !is_user && let Some(Ok(compiled)) = embed::load(lua, chunk, &format!("@{chunk}")) {
            file.set("compiled", compiled)?;
        }
        if i > 0
            && let Some(area) = path.rsplit('/').next().and_then(|f| f.strip_suffix(".lua"))
        {
            file.set("area", area)?;
        }
        out.push(file)?;
    }
    out.set("user", is_user)?;
    Ok(Some(out))
}

/// A descendant bound after the leader would write through the reference into the shared map.
fn without_leader(lua: &Lua, (bindings, leader): (Table, String)) -> mlua::Result<(Table, String)> {
    let prefix = leader::parse(&leader).map_err(|err| error::raise(lua, ErrorKind::InvalidArgument, err))?;
    let rows = rows_beside(lua, &bindings, std::slice::from_ref(&prefix))?;
    Ok((rows, prefix.to_string()))
}

/// The rows of `parent` that a scheme inherits under its own rows of the same place.
fn inherited_rows(lua: &Lua, (parent, own): (Table, Table)) -> mlua::Result<Table> {
    let mut taken = Vec::new();
    for pair in own.pairs::<String, mlua::Value>() {
        if let Some(seq) = row_keys(&pair?.0) {
            taken.push(seq);
        }
    }
    rows_beside(lua, &parent, &taken)
}

/// The rows of `bindings` that can be bound together with rows on the keys `taken`. A row on such keys or
/// below them goes, and so does a row on their beginning, unless it opens a map that takes the longer keys.
fn rows_beside(lua: &Lua, bindings: &Table, taken: &[KeySeq]) -> mlua::Result<Table> {
    let out = lua.create_table()?;
    for pair in bindings.pairs::<String, mlua::Value>() {
        let (keys, binding) = pair?;
        if let Some(seq) = row_keys(&keys) {
            let seq = seq.keys();
            let below = taken.iter().any(|t| seq.starts_with(t.keys()));
            if below
                || (taken.iter().any(|t| t.keys().starts_with(seq)) && prefix_name(&binding)?.0.is_none())
            {
                continue;
            }
        }
        out.raw_set(keys, binding)?;
    }
    Ok(out)
}

/// Compare parsed chords so that different spellings of one sequence agree. A `<remap>` row has no keys.
fn row_keys(keys: &str) -> Option<KeySeq> {
    match SlotKey::parse_binding(keys) {
        Ok(SlotKey::Keys(seq @ KeySeq::Keys(_))) => Some(seq),
        _ => None,
    }
}

fn layout_location(lua: &Lua, (chunk, map, keys): (String, String, String)) -> mlua::Result<String> {
    Ok(Site::scheme(lua, &chunk)?
        .origin(&Arc::from(map), &keys)
        .origin()
        .to_string())
}

fn slot_name(lua: &Lua, row: (String, String, String)) -> mlua::Result<String> {
    match SlotKey::parse_binding(&row.2) {
        Ok(slot) => Ok(slot.to_string()),
        Err(err) => Err(error::failed(
            err.kind(),
            format!("{}: {err}", layout_location(lua, row)?),
        )),
    }
}

/// An opener can be a scheme table or a reference, also in a conditional binding.
fn prefix_name(binding: &mlua::Value) -> mlua::Result<(Option<String>, bool)> {
    if let mlua::Value::Table(spec) = binding
        && let Some(choices) = spec.raw_get::<Option<Table>>("choices")?
    {
        for row in choices.sequence_values::<mlua::Value>() {
            if let (Some(name), _) = single_prefix(&row?)? {
                return Ok((Some(name), true));
            }
        }
    }
    single_prefix(binding)
}

fn single_prefix(binding: &mlua::Value) -> mlua::Result<(Option<String>, bool)> {
    let target = |v: &mlua::Value| match v {
        mlua::Value::UserData(map) => map.borrow::<KeymapRef>().ok().map(|m| m.name.to_string()),
        _ => None,
    };
    if let mlua::Value::Table(spec) = binding {
        let name = spec
            .get::<Option<String>>("keymap")?
            .or(target(&spec.get("cmd")?));
        return Ok((name, spec.contains_key("when")?));
    }
    Ok((target(binding), false))
}

/// A layout's declarations last until deactivation, even though its option and
/// save handlers keep running under the same unit. Only a successful live build
/// needs its own check. The initial build is checked with the load unit.
fn finish_layout(lua: &Lua, loaded: bool) -> mlua::Result<Option<Registration>> {
    super::update(lua, |cx, shared| {
        let ed = cx.editor();
        let (unit, class) = shared.units.owner(ed);
        // An explicit layouts.use() from user code shares the file's other declarations.
        if class != OwnerClass::Scheme {
            return None;
        }
        if !loaded {
            Registrar::new(ed, unit, class).undeclare_keymaps();
            return None;
        }
        if shared.units.running().is_none() {
            unit::report_keymap_warnings(ed, unit, class);
        }
        Some(Registration::new(move |cx| {
            Registrar::new(cx.editor(), unit, class).undeclare_keymaps();
        }))
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    super::install_with(reg, "keymap", |vm| {
        let keymap: Table = vm.namespace("keymap")?;
        let lua = vm.lua();
        // Bind the activation helpers here to keep them out of the public keymap API.
        let layouts = embed::load(lua, "ned/layouts/init.lua", "@ned/layouts/init.lua")
            .ok_or_else(|| mlua::Error::runtime("ned.layouts is not embedded"))??;
        let preload: Table = lua.globals().get::<Table>("package")?.get("preload")?;
        preload.set(
            "ned.layouts",
            layouts.bind((
                lua.create_function(finish_layout)?,
                lua.create_function(layout_definitions)?,
                lua.create_function(super::menu::scheme_menus)?,
                lua.create_function(super::option::scheme_option)?,
                lua.create_function(without_leader)?,
                lua.create_function(inherited_rows)?,
                lua.create_function(|lua, ()| super::update(lua, |cx, _| sets::named_prefixes(cx.editor())))?,
                lua.create_function(slot_name)?,
                lua.create_function(|_, binding: mlua::Value| prefix_name(&binding))?,
                lua.create_function(layout_location)?,
                lua.create_function(export_row)?,
                lua.create_function(super::modal::export_states)?,
                lua.create_function(|lua, state: String| super::modal::place_of(lua, &state))?,
                lua.create_function(|lua, name: String| {
                    super::update(lua, |cx, _| unit::announce_scheme(cx, &name))
                })?,
                lua.create_function(unit::check_switch)?,
                // The failed scheme's rollback can unload ned.layouts before the fallback requires it.
                lua.create_table()?,
            ))?,
        )?;
        keymap.set("__first_chord", lua.create_function(first_chord)?)?;
        keymap.set("__terminal_prefix", lua.create_function(terminal_prefix)?)?;
        keymap.set("set", lua.create_function(set)?)?;
        keymap.set("global", lua.create_function(global)?)?;
        keymap.set("set_many", lua.create_function(set_many)?)?;
        keymap.set("set_maps", lua.create_function(set_maps)?)?;
        keymap.set("define", lua.create_function(define)?)?;
        keymap.set("ref", lua.create_function(reference)?)?;
        keymap.set("get", lua.create_function(get)?)?;
        keymap.set("lookup", lua.create_function(lookup)?)?;
        keymap.set("where_is", lua.create_function(where_is)?)?;
        keymap.set("describe", lua.create_function(describe_map)?)?;
        keymap.set("layer", lua.create_function(add_layer)?)?;
        keymap.set("base_set", lua.create_function(base_set)?)?;
        keymap.set("transient", lua.create_function(push)?)?;
        let keys: Table = vm.namespace("keys")?;
        keys.set("set", lua.create_function(set)?)?;
        keys.set("unset", lua.create_function(unset)?)?;
        keys.set("repeats", lua.create_function(repeat_group)?)?;
        keys.set("describe", lua.create_function(describe_keys)?)?;
        keys.set("unbound", lua.create_function(unbound)?)?;
        keys.set("reference", lua.create_function(reference_sheet)?)?;
        keys.set("schemes", lua.create_function(schemes)?)?;
        keys.set("refresh_schemes", lua.create_async_function(refresh_schemes)?)?;
        keys.set("scheme_files", lua.create_function(scheme_files)?)
    })
}

pub(crate) const STUBS: &str = r#"
class ned.KeymapRef -- A keymap as a prefix binding.
class ned.ConditionalBinding
field ned.ConditionalBinding.cmd: ned.CommandName|ned.CmdHandle
field ned.ConditionalBinding.when?: (fun(ctx: table): boolean)|string|true -- Applies while it returns true (may only read), or while the key predicate of that name holds (`"list.browsing"`); `ned.keymap.get` reads a function's back as `true`.
field ned.ConditionalBinding.args?: any[] -- The command's arguments, as its specs read them.
field ned.ConditionalBinding.prefix?: integer|"C-u" -- Scales the typed prefix argument (1 without one): `{cmd = "edit.kill_word", prefix = -1}` kills a word back and, after a prefix argument of 3, three; `"C-u"` adds a universal argument (`\[prefix.universal]`). `ned.command.alias(name, cmd, {prefix = -1})` names the same call.
field ned.ConditionalBinding.repeats?: boolean|string -- After the command ran from this key, `true` lets the key's last key without modifiers run it again (`C-M-s` then `s s`), a key (`"n"`) that key; `false` turns repeating off, the command's repeat group too.
field ned.ConditionalBinding.timeout?: number -- How long the repeat key waits, in seconds; 0 until another key (past `keys.repeat_timeout`).
class ned.Transient : ned.Handle -- A pushed transient keymap.
field ned.Transient.active: boolean
fn ned.Transient:pop() -- Ends it.
fn ned.keymap.set(map: ned.Keymap, keys: string, binding: ned.Binding, opts?: {repeats?: boolean|string, timeout?: number}): ned.Handle -- Binds keys (`"C-x C-f"`); `opts` gives the binding a repeat rule, as `{cmd = …, repeats = …}` does.
fn ned.keymap.global(keys: string, binding: ned.Binding): ned.Handle -- Binds keys in the global map: `ned.keymap.set("global", keys, binding)`.
fn ned.keymap.set_many(map: ned.Keymap, bindings: table<string, ned.Binding>): ned.Handle -- Binds several keys under one handle.
fn ned.keymap.set_maps(maps: table<string, table<string, ned.Binding>>, replacing?: ned.Handle, opts?: {source?: string, origins?: table<string, table<string, string|false>>, sources?: table<string, table<string, string>>}): ned.Handle -- Binds every map's keys under one handle in one change, taking back the bindings of `replacing` (a handle `set_maps` returned) in the same change; a refused binding binds nothing and leaves `replacing`'s bound (when those cannot be bound again either, none stay bound and the error names both refusals). `source` names the chunk the maps come from (`debug.getinfo(…).source`), for the bindings' file and line; `origins[map][keys]` names the keys of the row a key a layout moved comes from in that file (`false`: no row of its own); `sources[map][keys]` names another chunk for one row.
fn ned.keymap.define(name: string, spec?: {doc?: string, parents?: ned.Keymap[]}): ned.KeymapRef -- Declares a map of your own with optional documentation and parents. Bindings in an undeclared map warn at load.
fn ned.keymap.ref(name: string): ned.KeymapRef -- The map as a prefix binding.
fn ned.keymap.get(map: ned.Keymap, keys: string, opts?: {class?: "base"|"scheme"|"package"|"user"}): ned.Binding|nil, string|nil -- The binding of `keys` in `map` alone, and its owner class; with `class`, that class's binding, even where a higher class shadows it.
fn ned.keymap.lookup(keys: string, opts?: {buffer?: ned.Buffer, modal?: boolean}): table -- What `keys` do in the focused view, including a prompt, or in `opts.buffer`.
fn ned.keymap.layer(spec: {name: string, priority: integer, map: ned.Keymap, when?: function, state?: string, mode?: string}): ned.Handle -- A keymap layer.
fn ned.keymap.transient(spec: {map: ned.Keymap, keep?: "oneshot"|"in_map"|boolean|function, timeout_ms?: number, on_exit?: function, echo?: string}): ned.Transient -- Pushes a transient keymap.
fn ned.keymap.describe(map: ned.Keymap): table[] -- The map's bindings.
fn ned.keymap.where_is(cmd: ned.CommandName, opts?: {buffer?: ned.Buffer}): string[] -- The keys that run `cmd` now.
fn ned.keymap.base_set(spec: {base: "core", keys: string[], replace?: string[], source?: string}): ned.Handle -- Which built-in rows apply while this unit is loaded: the base's (`keys/core.lua`) and those of the key files `keys` lists (`"dir"` for `keys/dir.lua`), but in the places `replace` lists; `source` names a scheme's chunk, for its file and line in a warning.
ns ned.keys -- Bind or unbind a key, see where it is set or list commands with no key.
fn ned.keys.set(map: ned.Keymap, keys: string, binding: ned.Binding, opts?: {repeats?: boolean|string, timeout?: number}): ned.Handle -- Binds keys, as `ned.keymap.set` does: `ned.keys.set("global", "C-S-l", "buffer.switch")`; `{repeats = true}` lets the last key without modifiers run it again (`C-M-s` then `s s`), `{repeats = "n"}` the key `n`, `{repeats = false}` none.
fn ned.keys.repeats(group: table<string, ned.Binding>, opts?: {timeout?: number, source?: string}): ned.Handle -- A repeat group: after any of its commands ran from a key, each of its keys (one key each) runs its command alone, until another key or `timeout` seconds; a row `{cmd = …, repeats = false}` runs its command and ends the repeat. The last group of a command wins, `init.lua`'s over a scheme's over the key files'.
fn ned.keys.unset(map: ned.Keymap, keys: string): ned.Handle -- Unbinds keys: the lower classes' bindings and the parent maps' are hidden.
fn ned.keys.describe(map: ned.Keymap, keys: string): {binding: ned.Binding, class: string, file?: string, line?: integer}|nil -- The binding of keys in map alone, its owner class and the file and line that set it.
fn ned.keys.unbound(): string[] -- The commands no key runs now, sorted: what only `\[command.execute]` reaches.
fn ned.keys.reference(): string -- The active key scheme's sheet in Markdown: every map's keys, what they run, where each is set, and the unbound commands.
fn ned.keys.schemes(): string[] -- The key schemes `keys.scheme` can name, sorted: ned's and yours (`~/.config/ned/keys/NAME.lua` or `NAME/`).
afn ned.keys.refresh_schemes() -- Rereads personal scheme files and updates the layouts that use them.
fn ned.keys.scheme_files(name: string, opts?: {shipped?: boolean}): {chunk: string, source: string, area?: string, compiled?: function}[]|nil -- The files of key scheme `name`, yours before ned's unless `shipped`, its main file first; `user` is true for yours. ned's own files carry `compiled`, the chunk loaded from the bytecode built into ned. What `ned.layouts` reads.
"#;
