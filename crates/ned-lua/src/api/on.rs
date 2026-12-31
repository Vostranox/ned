// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Synchronous handlers run after the editor borrow ends and cannot yield. Async handlers
//! run as detached tasks. `command.pre` runs before the command so handlers can veto it.

use std::rc::Rc;
use std::sync::Arc;

use mlua::{Function, Lua, Table, UserData, UserDataMethods};
use ned_base::{BufferId, CancelToken, ErrorKind, Kinded, SubId, UnitId};
use ned_core::AsyncCx;
use ned_core::edit::commit::BufferChange;
use ned_core::event::bus::subscribe_with;
use ned_core::event::{BufferKinds, EventKind, Scope, SubOptions, Subscription};
use ned_core::keymap::places::Wanted;
use ned_core::registry::{OwnerClass, RegisterError, Registrar};
use ned_core::value::{Callback, Handle, ScriptError, ScriptFn, ScriptTask, SourceLoc, Value};

use crate::callable::{Convention, Held, LuaFn};
use crate::module::mention;
use crate::vm::Shared;
use crate::{convert, error, unit};

const MAX_PRIORITY: i16 = 100;

const OPTIONS: [&str; 6] = ["priority", "buffer", "mode", "once", "async", "texts"];

pub(crate) struct SubscriptionHandle(SubId);

impl UserData for SubscriptionHandle {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("remove", |lua, this, ()| {
            let id = this.0;
            super::update(lua, |cx, _| cx.editor().reg.subscriptions.remove(id))
        });
    }
}

struct OnOptions {
    priority: i16,
    buffer: Option<BufferId>,
    mode: Option<String>,
    once: bool,
    is_async: bool,
    texts: Option<BufferKinds>,
}

impl OnOptions {
    fn read(lua: &Lua, opts: Option<Table>) -> mlua::Result<OnOptions> {
        let Some(opts) = opts else {
            return Ok(OnOptions {
                priority: 0,
                buffer: None,
                mode: None,
                once: false,
                is_async: false,
                texts: None,
            });
        };
        super::refuse_unknown(lua, &opts, &OPTIONS, "ned.on")?;
        let invalid =
            |message: &str| error::raise(lua, ErrorKind::InvalidArgument, format!("ned.on: {message}"));
        let priority = opts.get::<Option<i64>>("priority")?.unwrap_or(0);
        let priority = i16::try_from(priority)
            .ok()
            .filter(|p| (-MAX_PRIORITY..=MAX_PRIORITY).contains(p))
            .ok_or_else(|| invalid(&format!("priority {priority} is not in -100 … 100")))?;
        let buffer = opts
            .get::<Option<mlua::AnyUserData>>("buffer")?
            .map(|b| b.borrow::<super::buffer::Buffer>().map(|b| b.id()))
            .transpose()?;
        let mode: Option<String> = opts.get("mode")?;
        let texts = opts
            .get::<Option<Vec<String>>>("texts")?
            .map(|names| named_texts(lua, &names))
            .transpose()?;
        if buffer.is_some() && mode.is_some() {
            return Err(invalid("give `buffer` or `mode`, not both"));
        }
        if texts.is_some() && (buffer.is_some() || mode.is_some()) {
            return Err(invalid(
                "`texts` selects buffer kinds for a global handler; a `buffer` or `mode` one hears its own",
            ));
        }
        Ok(OnOptions {
            priority,
            buffer,
            mode,
            once: opts.get::<Option<bool>>("once")?.unwrap_or(false),
            is_async: opts.get::<Option<bool>>("async")?.unwrap_or(false),
            texts,
        })
    }
}

/// `texts` matches the underlying text type, which can differ from `buf.kind`.
fn named_texts(lua: &Lua, names: &[String]) -> mlua::Result<BufferKinds> {
    names.iter().try_fold(BufferKinds::empty(), |all, name| {
        BufferKinds::named(name).map(|kind| all | kind).ok_or_else(|| {
            error::raise(
                lua,
                ErrorKind::InvalidArgument,
                format!("unknown text `{name}` (file, scratch, special, prompt, log, terminal)"),
            )
        })
    })
}

pub(crate) fn on(
    lua: &Lua,
    (event, func, opts): (String, Function, Option<Table>),
) -> mlua::Result<SubscriptionHandle> {
    let opts = OnOptions::read(lua, opts)?;
    let shared = Shared::of(lua)?;
    let func = LuaFn::new(&shared, func, Convention::Plain);
    let name = EventKind::parse(&event).map_err(|err| error::raise(lua, err.kind(), err))?;
    if let (EventKind::ModeEnabled(_) | EventKind::ModeDisabled(_), Some(mode)) = (&name.kind, &name.about) {
        mention(lua, Wanted::Mode, &[mode])?;
    }
    let scope = match (opts.buffer, opts.mode) {
        (Some(buffer), _) => Scope::Buffer(buffer),
        (None, Some(mode)) => {
            mention(lua, Wanted::Mode, &[&mode])?;
            Scope::ModeNamed(Arc::from(mode))
        }
        (None, None) => Scope::Global,
    };
    let id = super::update(lua, |cx, _| {
        let ed = cx.editor();
        let (unit, class) = shared.units.owner(ed);
        let handler = EventHandler {
            func,
            kind: name.kind.clone(),
            name: Arc::from(name.to_string()),
            shared: Rc::clone(&shared),
            owner: (unit, class),
        };
        let subscription = Subscription {
            id: SubId::default(),
            kind: name.kind,
            priority: opts.priority,
            scope,
            once: opts.once,
            is_async: opts.is_async,
            callback: Callback::Script(Rc::new(handler)),
            owner: unit,
        };
        let options = SubOptions {
            kinds: opts.texts,
            about: name.about,
        };
        subscribe_with(&mut Registrar::new(ed, unit, class), subscription, options)
    })?;
    shared.units.count(|r| r.hooks += 1);
    Ok(SubscriptionHandle(id))
}

fn emit(lua: &Lua, (name, payload, opts): (String, mlua::Value, Option<Table>)) -> mlua::Result<()> {
    let kind = EventKind::custom(&name).map_err(|err| error::raise(lua, err.kind(), err))?;
    let buffer = match &opts {
        Some(opts) => {
            super::refuse_unknown(lua, opts, &["buffer"], "ned.emit")?;
            opts.get::<Option<mlua::AnyUserData>>("buffer")?
                .map(|b| b.borrow::<super::buffer::Buffer>().map(|b| b.id()))
                .transpose()?
        }
        None => None,
    };
    let shared = Shared::of(lua)?;
    let payload = convert::from_lua(&shared, payload)?;
    super::update(lua, |cx, _| cx.emit(kind, buffer, vec![payload]))
}

/// With no load in progress, the subscribing unit owns the handler's registrations
/// while it remains open, so they roll back with it.
struct EventHandler {
    func: LuaFn,
    kind: EventKind,
    name: Arc<str>,
    shared: Rc<Shared>,
    owner: (UnitId, OwnerClass),
}

impl EventHandler {
    fn event(&self, args: &[Value]) -> Result<Value, ScriptError> {
        let origin = self.func.origin();
        let lua = self
            .shared
            .lua()
            .map_err(|err| error::script_error(&err, &origin))?;
        let table = self
            .table(&lua, args)
            .map_err(|err| error::script_error(&err, &origin))?;
        Ok(Value::Script(
            self.shared.held.insert(Held::Value(mlua::Value::Table(table))),
        ))
    }

    fn table(&self, lua: &Lua, args: &[Value]) -> mlua::Result<Table> {
        let ev = lua.create_table()?;
        ev.set("name", &*self.name)?;
        let (buffer, own) = args
            .split_first()
            .map_or((&Value::Nil, args), |(b, rest)| (b, rest));
        ev.set("buffer", convert::to_lua(lua, &self.shared, buffer)?)?;
        let list = lua.create_table_with_capacity(own.len(), 0)?;
        for (i, value) in own.iter().enumerate() {
            list.raw_set(i + 1, convert::to_lua(lua, &self.shared, value)?)?;
        }
        ev.set("args", list)?;
        let first = || convert::to_lua(lua, &self.shared, own.first().unwrap_or(&Value::Nil));
        match &self.kind {
            EventKind::BufferChanged => changed(&ev, own)?,
            EventKind::CommandPost => ev.set("command", first()?)?,
            EventKind::ModeEnabled(_) | EventKind::ModeDisabled(_) | EventKind::ModeLeaving => {
                ev.set("mode", first()?)?;
            }
            EventKind::BufferModeChanged => {
                ev.set("mode", first()?)?;
                ev.set(
                    "previous",
                    convert::to_lua(lua, &self.shared, own.get(1).unwrap_or(&Value::Nil))?,
                )?;
            }
            EventKind::BufferRenamed | EventKind::Custom(_) | EventKind::Feature(_) => {
                ev.set("data", first()?)?
            }
            _ => {}
        }
        Ok(ev)
    }
}

impl ScriptFn for EventHandler {
    fn call(&self, core: &AsyncCx, args: Vec<Value>) -> Result<Value, ScriptError> {
        let ev = self.event(&args)?;
        let _adopting = self.shared.units.adopt(Some(self.owner));
        self.func.call(core, vec![ev])
    }

    fn start(&self, core: &AsyncCx, args: Vec<Value>, cancel: CancelToken) -> ScriptTask {
        match self.event(&args) {
            Ok(ev) => Box::pin(unit::adopted(
                Rc::clone(&self.shared),
                Some(self.owner),
                self.func.start(core, vec![ev], cancel),
            )),
            Err(err) => Box::pin(std::future::ready(Err(err))),
        }
    }

    fn origin(&self) -> SourceLoc {
        self.func.origin()
    }
}

/// Use the newest version and origin, but keep all changes lazy to avoid copying unread text.
fn changed(ev: &Table, own: &[Value]) -> mlua::Result<()> {
    let changes: Vec<BufferChange> = own
        .iter()
        .filter_map(|v| match v {
            Value::Handle(Handle::Payload(payload)) => payload.downcast_ref::<BufferChange>().cloned(),
            _ => None,
        })
        .collect();
    if let Some(last) = changes.last() {
        ev.set("version", last.version.0)?;
        ev.set("origin", last.origin.label())?;
    }
    ev.set("changes", Changes(changes))
}

/// Edit indices start at 1 and span all change sets. Byte ranges refer to the text just
/// after each edit's change set.
struct Changes(Vec<BufferChange>);

impl Changes {
    fn edit(&self, i: usize) -> Option<(&BufferChange, usize)> {
        let mut left = i.checked_sub(1)?;
        for change in &self.0 {
            let n = change.changes.edits().len();
            if left < n {
                return Some((change, left));
            }
            left -= n;
        }
        None
    }

    fn count(&self) -> usize {
        self.0.iter().map(|c| c.changes.edits().len()).sum()
    }
}

impl UserData for Changes {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("count", |_, this, ()| Ok(this.count()));
        methods.add_method("range", |_, this, i: usize| {
            let range = this.edit(i).map(|(change, j)| change.changes.post_range(j));
            Ok((range.as_ref().map(|r| r.start), range.map(|r| r.end)))
        });
        methods.add_method("text", |_, this, i: usize| {
            Ok(this
                .edit(i)
                .map(|(change, j)| change.changes.edits()[j].text.to_string()))
        });
        methods.add_method("replaced", |_, this, i: usize| {
            Ok(this.edit(i).map(|(change, j)| {
                let at = &change.changes.edits()[j].at;
                at.end - at.start
            }))
        });
        methods.add_method("origin", |_, this, i: usize| {
            Ok(this.edit(i).map(|(change, _)| change.origin.label()))
        });
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    super::install_with(reg, "on", |vm| {
        vm.set("on", vm.lua().create_function(on)?)?;
        vm.set("emit", vm.lua().create_function(emit)?)
    })
}

pub(crate) const STUBS: &str = r#"
class ned.Event -- What a handler gets.
field ned.Event.name: string
field ned.Event.buffer?: ned.Buffer
field ned.Event.command?: string
field ned.Event.mode?: string
field ned.Event.previous?: string
field ned.Event.data?: any
field ned.Event.version?: integer
field ned.Event.origin?: string
field ned.Event.changes?: ned.Changes
class ned.Changes -- The edits in a buffer change event.
fn ned.Changes:count(): integer -- The number of edits.
fn ned.Changes:range(i: integer): integer|nil, integer|nil -- The range after the edit.
fn ned.Changes:text(i: integer): string|nil -- The inserted text.
fn ned.Changes:replaced(i: integer): integer|nil -- The length of the replaced text in bytes.
fn ned.Changes:origin(i: integer): string|nil -- Where the edit came from.
field ned.Event.args: table -- The event's own values.
fn ned.on(event: ned.EventName, fn: fun(ev: ned.Event), opts?: {priority?: integer, buffer?: ned.Buffer, mode?: string, once?: boolean, async?: boolean, texts?: string[]}): ned.Handle -- Subscribes a handler. Timing depends on the event. `command.pre` runs before the command.
fn ned.emit(name: string, payload?: any, opts?: {buffer?: ned.Buffer}) -- Fires a custom `<package>.<name>` event. Socket clients get the buffer of `opts` as its `buffer`, in place of a payload field of that name.
"#;
