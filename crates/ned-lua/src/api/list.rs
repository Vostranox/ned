// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! A list must reject changes during `commit`, even through `buf:with_writable`.
//! `field` is a byte offset from the item's start on input and a 1-based index in edits.

use std::cell::Cell;
use std::collections::HashSet;
use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use mlua::{Function, Lua, Table, UserData, UserDataMethods, UserDataRef};
use ned_base::{
    BufferId, CancelToken, ColumnUnit, ErrorKind, ItemKey, KeymapId, ModeId, Pos, ScriptRef, UnitId, WireId,
};
use ned_core::buffer::{BufferKind, BufferSpec};
use ned_core::cx::{AsyncCx, Cx, ReadCx};
use ned_core::diagnostics::store::Severity;
use ned_core::editor::Editor;
use ned_core::event::EventKind;
use ned_core::list::editable::{CommitReport, EditPolicy, EditTarget, FieldEdit, FieldSpec};
use ned_core::list::index::{
    FileRef, Item, ItemFlags, ItemKind, ListBehavior, LocPos, MouseButton, Target, Visit,
};
use ned_core::list::{define_behavior, target};
use ned_core::mode::{Detect, ModeDef, ModeKind, activate};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::{Handle, ScriptFn, Value};
use ned_core::view::{DisplayAction, DisplayParams, display_buffer};
use ned_core::{CmdError, CmdResult};
use ned_text::Text;

use super::buffer::Buffer;
use crate::callable::{Convention, Held, LuaFn};
use crate::convert::{self, LuaPos};
use crate::error::{raise, raise_model};
use crate::vm::Shared;

pub(crate) struct LuaData {
    pub(crate) data: Option<ScriptRef>,
    pub(crate) field: Option<Pos>,
}

pub(crate) struct Items(pub(crate) BufferId);

fn kind_name(kind: ItemKind) -> &'static str {
    match kind {
        ItemKind::Message { severity } => match severity {
            Severity::Error => "error",
            Severity::Warning => "warning",
            Severity::Info => "info",
            Severity::Hint => "hint",
        },
        ItemKind::Match => "match",
        ItemKind::File => "file",
        ItemKind::Section { .. } => "section",
        ItemKind::Entry => "entry",
        ItemKind::Button => "button",
        ItemKind::Prompt => "prompt",
    }
}

pub(crate) fn kind_named(name: &str) -> Option<ItemKind> {
    let severity = |severity| Some(ItemKind::Message { severity });
    match name {
        "error" => severity(Severity::Error),
        "warning" => severity(Severity::Warning),
        "info" => severity(Severity::Info),
        "hint" => severity(Severity::Hint),
        "match" => Some(ItemKind::Match),
        "file" => Some(ItemKind::File),
        "section" => Some(ItemKind::Section { depth: 1 }),
        "entry" => Some(ItemKind::Entry),
        "button" => Some(ItemKind::Button),
        "prompt" => Some(ItemKind::Prompt),
        _ => None,
    }
}

fn line_index(line: u32) -> u32 {
    line.saturating_sub(1)
}

/// Lua lines and byte columns start at 1. `LocPos` needs a zero-based column.
fn loc_pos(t: &Table, prefix: &str) -> mlua::Result<Option<LocPos>> {
    if let Some(pos) = t.get::<Option<Pos>>(format!("{prefix}pos"))? {
        return Ok(Some(LocPos::Byte(pos)));
    }
    let Some(line) = t.get::<Option<u32>>(format!("{prefix}line"))? else {
        return Ok(None);
    };
    let col = t.get::<Option<u32>>(format!("{prefix}col"))?.unwrap_or(1);
    Ok(Some(LocPos::LineCol {
        line,
        col: col.saturating_sub(1),
        unit: ColumnUnit::Byte,
    }))
}

fn parse_target(lua: &Lua, t: &Table) -> mlua::Result<Target> {
    let file = match t.get::<Option<String>>("file")? {
        Some(path) => FileRef::Path(PathBuf::from(path)),
        None => match t.get::<Option<UserDataRef<Buffer>>>("buffer")? {
            Some(b) => FileRef::Buffer(b.id()),
            None => {
                return Err(raise(
                    lua,
                    ErrorKind::InvalidArgument,
                    "a target needs a file or a buffer",
                ));
            }
        },
    };
    let at = loc_pos(t, "")?;
    match (file, at) {
        (FileRef::Buffer(b), None) => Ok(Target::Buffer(b)),
        (file, at) => Ok(Target::Location {
            file,
            at: at.unwrap_or(LocPos::Byte(0)),
            end: loc_pos(t, "end_")?,
        }),
    }
}

/// The full line including its terminator, if any.
fn whole_line(text: &Text, line: u32) -> Range<Pos> {
    let i = line_index(line);
    text.line_range(i).start..text.line_range(i.saturating_add(1)).start
}

fn editable_range(text: &Text, range: Range<Pos>, offset: Pos) -> Range<Pos> {
    let mut end = range.end;
    if end > range.start && text.get_slice(end - 1..end).is_some_and(|s| s.to_cow() == "\n") {
        end -= 1;
        if end > range.start && text.get_slice(end - 1..end).is_some_and(|s| s.to_cow() == "\r") {
            end -= 1;
        }
    }
    text.floor_char_boundary(range.start.saturating_add(offset).min(end))..end
}

pub(crate) fn item_from(lua: &Lua, shared: &Rc<Shared>, t: &Table) -> mlua::Result<Item> {
    let kind_name = t
        .get::<Option<String>>("severity")?
        .or(t.get::<Option<String>>("kind")?)
        .unwrap_or_else(|| "match".to_owned());
    let kind = kind_named(&kind_name).ok_or_else(|| {
        raise(
            lua,
            ErrorKind::InvalidArgument,
            format!("unknown item kind `{kind_name}`"),
        )
    })?;
    let mut item = Item::new(kind);
    if let Some(target) = t.get::<Option<Table>>("target")? {
        item.target = Some(parse_target(lua, &target)?);
    }
    let data = t.get::<mlua::Value>("data")?;
    let data = (!data.is_nil()).then(|| shared.held.insert(Held::Value(data)));
    if t.get::<Option<bool>>("skip")?.unwrap_or(false) {
        item.flags |= ItemFlags::SKIP;
    }
    // An empty range disables hover. An omitted range lets the whole item trigger it.
    if let Some(mouse) = t.get::<Option<Table>>("mouse")? {
        match (mouse.get::<Option<Pos>>(1)?, mouse.get::<Option<Pos>>(2)?) {
            (Some(from), Some(to)) if from <= to => item.mouse = Some(from..to),
            _ => {
                return Err(raise(
                    lua,
                    ErrorKind::InvalidArgument,
                    "an item's `mouse` is `{from, to}`, offsets in the item with from <= to",
                ));
            }
        }
    }
    let field = t.get::<Option<Pos>>("field")?;
    if field.is_some() {
        item.flags |= ItemFlags::EDITABLE;
    }
    if data.is_some() || field.is_some() {
        item.payload = Some(Arc::new(LuaData { data, field }));
    }
    Ok(item)
}

fn parse_item(lua: &Lua, shared: &Rc<Shared>, text: &Text, t: &Table) -> mlua::Result<Parsed> {
    let range = match t.get::<Option<u32>>("line")? {
        Some(line) => whole_line(text, line),
        None => {
            let from = t.get::<Option<Pos>>("from")?.unwrap_or(0);
            let to = t.get::<Option<Pos>>("to")?.unwrap_or(from);
            let from = text.floor_char_boundary(from);
            from..text.floor_char_boundary(to).max(from)
        }
    };
    Ok((range, item_from(lua, shared, t)?))
}

type Parsed = (Range<Pos>, Item);

fn parse_items(lua: &Lua, buf: BufferId, list: &Table) -> mlua::Result<Vec<Parsed>> {
    let shared = Shared::of(lua)?;
    let text = text_of(lua, buf)?;
    list.sequence_values::<Table>()
        .map(|t| parse_item(lua, &shared, &text, &t?))
        .collect()
}

fn text_of(lua: &Lua, buf: BufferId) -> mlua::Result<Text> {
    let core = super::core(lua)?;
    core.read(|r| r.editor().buffers.get(buf).map(|b| b.text().clone()))
        .map_err(|err| super::reentrant(lua, err))?
        .ok_or_else(|| raise(lua, ErrorKind::NotFound, "the buffer was killed"))
}

fn target_value(target: &Target) -> Value {
    let mut map = std::collections::BTreeMap::new();
    let mut put = |k: &str, v: Value| {
        map.insert(Arc::<str>::from(k), v);
    };
    match target {
        Target::Location { file, at, .. } => {
            match file {
                FileRef::Path(p) => put(
                    "file",
                    Value::Str(Arc::from(ned_platform::path::shown(p).as_ref())),
                ),
                FileRef::Buffer(b) => put("buffer", Value::Handle(Handle::Buffer(*b))),
            }
            match at {
                LocPos::Byte(p) => put("pos", Value::Int(i64::try_from(*p).unwrap_or(i64::MAX))),
                LocPos::LineCol { line, col, .. } | LocPos::Server { line, col, .. } => {
                    put("line", Value::Int(i64::from(*line)));
                    put("col", Value::Int(i64::from(*col) + 1));
                }
            }
        }
        Target::Buffer(b) => put("buffer", Value::Handle(Handle::Buffer(*b))),
        Target::Dir(d) => put("dir", Value::Str(Arc::from(d.to_string_lossy().as_ref()))),
        Target::Commit { oid, .. } => put("commit", Value::Str(Arc::clone(oid))),
        Target::Url(u) => put("url", Value::Str(Arc::clone(u))),
        // Help and custom targets have no fields in the Lua target table.
        Target::Help(_) | Target::Custom(_) => {}
    }
    Value::Map(Rc::new(map))
}

pub(crate) fn item_value(ed: &Editor, buf: BufferId, key: ItemKey) -> Option<Value> {
    let items = &ed.buffers.get(buf)?.items;
    let item = items.get(key)?;
    let range = items.range(key)?;
    let int = |p: Pos| Value::Int(i64::try_from(p).unwrap_or(i64::MAX));
    let mut map = std::collections::BTreeMap::new();
    map.insert(
        Arc::from("id"),
        Value::Int(i64::try_from(key.to_wire()).unwrap_or(i64::MAX)),
    );
    map.insert(Arc::from("from"), int(range.start));
    map.insert(Arc::from("to"), int(range.end));
    map.insert(Arc::from("kind"), Value::Str(Arc::from(kind_name(item.kind))));
    map.insert(
        Arc::from("visited"),
        Value::Bool(item.flags.contains(ItemFlags::VISITED)),
    );
    map.insert(
        Arc::from("skip"),
        Value::Bool(item.flags.contains(ItemFlags::SKIP)),
    );
    if let Some(data) = item
        .payload
        .as_ref()
        .and_then(|p| p.downcast_ref::<LuaData>())
        .and_then(|d| d.data.as_ref())
    {
        map.insert(Arc::from("data"), Value::Script(data.clone()));
    }
    if let Some(target) = &item.target {
        map.insert(Arc::from("target"), target_value(target));
    }
    Some(Value::Map(Rc::new(map)))
}

fn item_key(id: i64) -> Option<ItemKey> {
    u64::try_from(id).ok().and_then(ItemKey::from_wire)
}

fn to_lua(lua: &Lua, value: &Value) -> mlua::Result<mlua::Value> {
    let shared = Shared::of(lua)?;
    convert::to_lua(lua, &shared, value)
}

impl Items {
    fn set(&self, lua: &Lua, list: &Table) -> mlua::Result<()> {
        let parsed = parse_items(lua, self.0, list)?;
        let buf = self.0;
        super::update(lua, |cx, _| {
            let ed = cx.editor();
            ed.flush(buf);
            let Some(buffer) = ed.buffers.get_mut(buf) else {
                return;
            };
            buffer.items.replace_all(parsed);
        })
    }

    fn add(&self, lua: &Lua, t: &Table) -> mlua::Result<i64> {
        let shared = Shared::of(lua)?;
        let text = text_of(lua, self.0)?;
        let (range, item) = parse_item(lua, &shared, &text, t)?;
        let buf = self.0;
        let key = super::update(lua, |cx, _| {
            let ed = cx.editor();
            ed.flush(buf);
            let buffer = ed.buffers.get_mut(buf)?;
            let key = buffer.items.insert(range, item);
            Some(key)
        })?;
        key.map(|k| i64::try_from(k.to_wire()).unwrap_or(i64::MAX))
            .ok_or_else(|| raise(lua, ErrorKind::NotFound, "the buffer was killed"))
    }

    fn at(&self, lua: &Lua, pos: LuaPos) -> mlua::Result<mlua::Value> {
        let buf = self.0;
        let value = super::update(lua, |cx, _| {
            let ed = cx.editor();
            ed.flush(buf);
            let pos = pos.resolve(ed, buf)?;
            let key = ed.buffers.get(buf)?.items.at(pos)?;
            item_value(ed, buf, key)
        })?;
        value.map_or(Ok(mlua::Nil), |v| to_lua(lua, &v))
    }

    fn next(&self, lua: &Lua, after: Option<ItemKey>) -> mlua::Result<Option<(ItemKey, Value)>> {
        let buf = self.0;
        super::core(lua)?
            .read(|r| {
                let ed = r.editor();
                let items = &ed.buffers.get(buf)?.items;
                let key = match after {
                    Some(k) => items.iter_after(k).next().map(|(k, _, _)| k),
                    None => items.first(|_, _| true),
                }?;
                item_value(ed, buf, key).map(|v| (key, v))
            })
            .map_err(|err| super::reentrant(lua, err))
    }
}

impl UserData for Items {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("set", |lua, this, list: Table| this.set(lua, &list));
        methods.add_method("add", |lua, this, item: Table| this.add(lua, &item));
        methods.add_method("at", |lua, this, pos: LuaPos| this.at(lua, pos));
        methods.add_method("count", |lua, this, ()| {
            let buf = this.0;
            super::core(lua)?
                .read(|r| r.editor().buffers.get(buf).map_or(0, |b| b.items.len()))
                .map_err(|err| super::reentrant(lua, err))
        });
        methods.add_method("iter", |lua, this, ()| {
            let items = Items(this.0);
            // Where the walk is: not started (`Some(None)`), after an item, or done (`None`).
            let at: Cell<Option<Option<ItemKey>>> = Cell::new(Some(None));
            lua.create_function(move |lua, ()| {
                let Some(after) = at.get() else {
                    return Ok(mlua::Nil);
                };
                match items.next(lua, after)? {
                    Some((key, value)) => {
                        at.set(Some(Some(key)));
                        to_lua(lua, &value)
                    }
                    None => {
                        at.set(None);
                        Ok(mlua::Nil)
                    }
                }
            })
        });
    }
}

struct LuaBehavior {
    visit: Option<Rc<dyn ScriptFn>>,
    up: Option<Rc<dyn ScriptFn>>,
    refine: Option<Rc<dyn ScriptFn>>,
    click: Option<Rc<dyn ScriptFn>>,
    skip: Vec<String>,
    editable: Option<EditSpec>,
}

async fn call(core: &AsyncCx, f: &Rc<dyn ScriptFn>, args: Vec<Value>) -> Result<Value, CmdError> {
    let cancel = core
        .invocation()
        .map_or_else(CancelToken::detached, |inv| inv.cancel);
    f.start(core, args, cancel).await.map_err(CmdError::from)
}

impl ListBehavior for LuaBehavior {
    fn visit(
        &self,
        cx: AsyncCx,
        buf: BufferId,
        item: ItemKey,
        how: Visit,
    ) -> LocalBoxFuture<'static, CmdResult> {
        let f = self.visit.clone();
        Box::pin(async move {
            let Some(f) = f else {
                return target::visit_target(&cx, buf, item, how).await;
            };
            let value = cx
                .read(|r| item_value(r.editor(), buf, item))?
                .unwrap_or(Value::Nil);
            let args = vec![
                Value::Handle(Handle::Buffer(buf)),
                value,
                Value::Str(Arc::from(how.name())),
            ];
            call(&cx, &f, args).await.map(drop)
        })
    }

    fn up(&self, cx: AsyncCx, buf: BufferId) -> LocalBoxFuture<'static, CmdResult> {
        let f = self.up.clone();
        Box::pin(async move {
            let f = f.ok_or_else(|| CmdError::user("Nothing above this list"))?;
            call(&cx, &f, vec![Value::Handle(Handle::Buffer(buf))])
                .await
                .map(drop)
        })
    }

    fn refine(&self, cx: AsyncCx, buf: BufferId, item: ItemKey) -> LocalBoxFuture<'static, CmdResult> {
        let f = self.refine.clone();
        Box::pin(async move {
            let f = f.ok_or_else(|| CmdError::user("This list cannot be narrowed"))?;
            let value = cx
                .read(|r| item_value(r.editor(), buf, item))?
                .unwrap_or(Value::Nil);
            call(&cx, &f, vec![Value::Handle(Handle::Buffer(buf)), value])
                .await
                .map(drop)
        })
    }

    fn click(
        &self,
        cx: AsyncCx,
        buf: BufferId,
        item: ItemKey,
        button: MouseButton,
        clicks: u8,
    ) -> LocalBoxFuture<'static, Result<bool, CmdError>> {
        let f = self.click.clone();
        Box::pin(async move {
            let Some(f) = f else {
                return Ok(false);
            };
            let value = cx
                .read(|r| item_value(r.editor(), buf, item))?
                .unwrap_or(Value::Nil);
            let mut event = std::collections::BTreeMap::new();
            event.insert(Arc::from("button"), Value::Str(Arc::from(button_name(button))));
            event.insert(Arc::from("clicks"), Value::Int(i64::from(clicks)));
            let args = vec![
                Value::Handle(Handle::Buffer(buf)),
                value,
                Value::Map(Rc::new(event)),
            ];
            let taken = call(&cx, &f, args).await?;
            // Returning nothing handles the click. Only an explicit false requests the default action.
            Ok(!matches!(taken, Value::Bool(false)))
        })
    }

    fn skip(&self, item: &Item) -> bool {
        let name = kind_name(item.kind);
        self.skip.iter().any(|s| s == name)
    }

    fn editable(&self) -> Option<Rc<dyn EditTarget>> {
        self.editable.clone().map(|spec| {
            Rc::new(LuaTarget {
                spec,
                buffer: Cell::new(None),
            }) as Rc<dyn EditTarget>
        })
    }
}

#[derive(Clone)]
struct EditSpec {
    policy: EditPolicy,
    commit: Option<Rc<dyn ScriptFn>>,
    live: Option<Rc<dyn ScriptFn>>,
}

struct LuaTarget {
    spec: EditSpec,
    buffer: Cell<Option<BufferId>>,
}

impl LuaTarget {
    fn edit_value(&self, ed: &Editor, e: &FieldEdit) -> Value {
        let mut map = std::collections::BTreeMap::new();
        map.insert(
            Arc::from("field"),
            Value::Int(i64::try_from(e.field + 1).unwrap_or(i64::MAX)),
        );
        map.insert(Arc::from("old"), Value::Str(Arc::clone(&e.old)));
        map.insert(Arc::from("new"), Value::Str(Arc::clone(&e.new)));
        if let (Some(buf), Some(key)) = (self.buffer.get(), e.item)
            && let Some(value) = item_value(ed, buf, key)
        {
            map.insert(Arc::from("item"), value);
        }
        Value::Map(Rc::new(map))
    }
}

/// Without `applied`, count the submitted edits whose fields were not rejected.
/// Rejections use 1-based field indices. A non-map result counts every edit as applied.
fn report(value: &Value, fields: &[usize]) -> CommitReport {
    let Value::Map(map) = value else {
        return CommitReport {
            applied: fields.len(),
            rejected: Vec::new(),
            unsaved: Vec::new(),
        };
    };
    let applied = map
        .get("applied")
        .and_then(Value::as_int)
        .and_then(|n| usize::try_from(n).ok());
    let rejected = match map.get("rejected") {
        Some(Value::List(list)) => list
            .iter()
            .filter_map(|r| match r {
                Value::Map(r) => {
                    let field = usize::try_from(r.get("field")?.as_int()?).ok()?.checked_sub(1)?;
                    let reason = r.get("reason").and_then(Value::as_str).unwrap_or("refused");
                    Some((field, Arc::from(reason)))
                }
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    };
    let applied = applied.unwrap_or_else(|| {
        let refused: HashSet<_> = rejected.iter().map(|(i, _)| *i).collect();
        fields.iter().filter(|i| !refused.contains(i)).count()
    });
    CommitReport {
        applied,
        rejected,
        unsaved: Vec::new(),
    }
}

impl EditTarget for LuaTarget {
    fn fields(&self, cx: &ReadCx<'_>, buf: BufferId) -> Vec<FieldSpec> {
        let Some(buffer) = cx.editor().buffers.get(buf) else {
            return Vec::new();
        };
        let text = buffer.text();
        let fields: Vec<FieldSpec> = buffer
            .items
            .iter()
            .filter(|(_, _, item)| item.flags.contains(ItemFlags::EDITABLE))
            .map(|(key, range, item)| {
                let offset = item
                    .payload
                    .as_ref()
                    .and_then(|p| p.downcast_ref::<LuaData>())
                    .and_then(|d| d.field)
                    .unwrap_or(0);
                FieldSpec::new(editable_range(text, range, offset), Some(key))
            })
            .collect();
        self.buffer.set(Some(buf));
        fields
    }

    fn policy(&self) -> EditPolicy {
        self.spec.policy
    }

    fn commit(&self, cx: AsyncCx, edits: Vec<FieldEdit>) -> LocalBoxFuture<'static, CommitReport> {
        let count = edits.len();
        let fields: Vec<usize> = edits.iter().map(|e| e.field).collect();
        let Some(f) = self.spec.commit.clone() else {
            return Box::pin(async move {
                CommitReport {
                    applied: count,
                    rejected: Vec::new(),
                    unsaved: Vec::new(),
                }
            });
        };
        let values = cx
            .read(|r| {
                edits
                    .iter()
                    .map(|e| self.edit_value(r.editor(), e))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        Box::pin(async move {
            match call(&cx, &f, vec![Value::List(Rc::from(values))]).await {
                Ok(value) => report(&value, &fields),
                Err(err) => {
                    let reason: Arc<str> = Arc::from(err.to_string());
                    CommitReport {
                        applied: 0,
                        rejected: fields.into_iter().map(|f| (f, Arc::clone(&reason))).collect(),
                        unsaved: Vec::new(),
                    }
                }
            }
        })
    }

    fn live(&self, cx: AsyncCx, e: FieldEdit) -> LocalBoxFuture<'static, Result<(), CmdError>> {
        let Some(f) = self.spec.live.clone() else {
            return Box::pin(async { Ok(()) });
        };
        let value = cx.read(|r| self.edit_value(r.editor(), &e)).unwrap_or(Value::Nil);
        Box::pin(async move { call(&cx, &f, vec![value]).await.map(drop) })
    }
}

/// Keep button names in sync with the mode line's `on_click`.
fn button_name(button: MouseButton) -> &'static str {
    match button {
        MouseButton::Left => "left",
        MouseButton::Middle => "middle",
        MouseButton::Right => "right",
        MouseButton::Back => "back",
        MouseButton::Forward => "forward",
    }
}

fn script(shared: &Rc<Shared>, f: Option<Function>) -> Option<Rc<dyn ScriptFn>> {
    f.map(|f| Rc::new(LuaFn::new(shared, f, Convention::Plain)) as Rc<dyn ScriptFn>)
}

fn behavior(lua: &Lua, spec: &Table) -> mlua::Result<LuaBehavior> {
    let shared = Shared::of(lua)?;
    let editable = match spec.get::<Option<Table>>("editable")? {
        Some(t) => {
            let policy = match t.get::<Option<String>>("policy")?.as_deref() {
                None | Some("commit") => EditPolicy::OnCommit,
                Some("live") => EditPolicy::Live,
                Some(other) => {
                    return Err(raise(
                        lua,
                        ErrorKind::InvalidArgument,
                        format!("unknown edit policy `{other}`"),
                    ));
                }
            };
            Some(EditSpec {
                policy,
                commit: script(&shared, t.get("commit")?),
                live: script(&shared, t.get("live")?),
            })
        }
        None => None,
    };
    let skip = spec.get::<Option<Vec<String>>>("skip")?.unwrap_or_default();
    if let Some(bad) = skip.iter().find(|s| kind_named(s).is_none()) {
        return Err(raise(
            lua,
            ErrorKind::InvalidArgument,
            format!("unknown item kind `{bad}`"),
        ));
    }
    Ok(LuaBehavior {
        visit: script(&shared, spec.get("visit")?),
        up: script(&shared, spec.get("up")?),
        refine: script(&shared, spec.get("refine")?),
        click: script(&shared, spec.get("click")?),
        skip,
        editable,
    })
}

fn list_mode(name: &str, parent: ModeId, unit: UnitId) -> ModeDef {
    ModeDef {
        id: ModeId(0),
        name: Arc::from(name),
        kind: ModeKind::Major,
        parent: Some(parent),
        extra_parents: Default::default(),
        lighter: None,
        keymap: KeymapId(0),
        options: Vec::new(),
        detect: Detect::default(),
        language: None,
        initial_state: None,
        setup: None,
        teardown: None,
        globalize: None,
        owner: unit,
        doc: Arc::from(format!("The {name} list.")),
    }
}

fn define(lua: &Lua, (mode, spec): (String, Table)) -> mlua::Result<()> {
    let behavior = Rc::new(behavior(lua, &spec)?);
    let defined = super::update(lua, |cx, shared| {
        let (unit, class) = shared.units.owner(cx.editor());
        let ed = cx.editor();
        let mut reg = Registrar::new(ed, unit, class);
        let id = match ned_core::mode::named(reg.editor(), &mode) {
            Some(id) => id,
            None => {
                let parent =
                    ned_core::mode::named(reg.editor(), "list").ok_or_else(|| RegisterError::Unknown {
                        what: "mode",
                        name: Arc::from("list"),
                    })?;
                reg.mode(list_mode(&mode, parent, unit))?
            }
        };
        define_behavior(&mut reg, id, behavior);
        Ok::<(), RegisterError>(())
    })?;
    defined.map_err(|err| super::refused(lua, err))
}

const LIST_KIND: &str = "list";

fn create(lua: &Lua, spec: Table) -> mlua::Result<Buffer> {
    let name = spec
        .get::<Option<String>>("name")?
        .unwrap_or_else(|| "list".to_owned());
    let kind = spec
        .get::<Option<String>>("kind")?
        .unwrap_or_else(|| LIST_KIND.to_owned());
    let mode = spec
        .get::<Option<String>>("mode")?
        .unwrap_or_else(|| "list".to_owned());
    let dir = spec.get::<Option<String>>("dir")?.map(PathBuf::from);
    let text = spec.get::<Option<String>>("text")?.unwrap_or_default();
    let locus = spec.get::<Option<bool>>("locus")?.unwrap_or(false);
    let made = super::update(lua, |cx, _| create_in(cx, &name, &kind, &mode, dir, &text, locus))?;
    made.map(Buffer::new)
        .map_err(|message| raise(lua, ErrorKind::NotFound, message))
}

pub(crate) fn create_in(
    cx: &mut Cx<'_>,
    name: &str,
    kind: &str,
    mode: &str,
    dir: Option<PathBuf>,
    text: &str,
    locus: bool,
) -> Result<BufferId, String> {
    let ed = cx.editor();
    let mode = ned_core::mode::named(ed, mode).ok_or_else(|| format!("unknown mode `{mode}`"))?;
    if let Some(def) = ed.reg.modes.get(mode)
        && !def.is_major()
    {
        return Err(ned_core::mode::ModeError::NotMajor(Arc::clone(&def.name)).to_string());
    }
    let dir = dir.unwrap_or_else(|| super::env::default_dir(ed).unwrap_or_default());
    let spec = BufferSpec::new(name, BufferKind::Special)
        .tool(kind)
        .in_dir(dir)
        .with_text(Text::from(text));
    let buf = ed.create_buffer(spec);
    if let Some(b) = ed.buffers.get_mut(buf) {
        b.items.set_locus(locus);
    }
    activate::set_major(cx, buf, mode).map_err(|err| err.to_string())?;
    cx.emit(EventKind::BufferCreated, Some(buf), Vec::new());
    Ok(buf)
}

pub(crate) enum Placement {
    Here,
    Other,
    Popup,
}

pub(crate) fn placement(lua: &Lua, how: &str) -> mlua::Result<Placement> {
    match how {
        "here" => Ok(Placement::Here),
        "other" => Ok(Placement::Other),
        "popup" => Ok(Placement::Popup),
        other => Err(raise(
            lua,
            ErrorKind::InvalidArgument,
            format!("unknown placement `{other}`"),
        )),
    }
}

pub(crate) fn show_in(cx: &mut Cx<'_>, buf: BufferId, how: Placement) -> Result<(), String> {
    match how {
        Placement::Here => target::show(cx, buf, Visit::Here)
            .map(drop)
            .map_err(|e| e.to_string()),
        Placement::Other => target::show(cx, buf, Visit::Other)
            .map(drop)
            .map_err(|e| e.to_string()),
        Placement::Popup => {
            display_buffer(cx, buf, DisplayAction::BottomPopup, DisplayParams::POPUP);
            Ok(())
        }
    }
}

fn show(lua: &Lua, (buf, how): (UserDataRef<Buffer>, Option<String>)) -> mlua::Result<()> {
    let buf = buf.id();
    let how = placement(lua, how.as_deref().unwrap_or("popup"))?;
    let shown = super::update(lua, |cx, _| show_in(cx, buf, how))?;
    shown.map_err(|message| raise(lua, ErrorKind::InvalidArgument, message))
}

pub(crate) fn visit_named(lua: &Lua, how: &str) -> mlua::Result<Visit> {
    match how {
        "here" => Ok(Visit::Here),
        "other" => Ok(Visit::Other),
        "preview" => Ok(Visit::Preview),
        other => Err(raise(
            lua,
            ErrorKind::InvalidArgument,
            format!("unknown visit `{other}`"),
        )),
    }
}

fn visit_target(
    lua: Lua,
    (buf, id, how): (UserDataRef<Buffer>, i64, Option<String>),
) -> impl std::future::Future<Output = mlua::Result<()>> {
    let buf = buf.id();
    let prepared = (|| {
        let task = super::calling_task(&lua)?;
        let how = visit_named(&lua, how.as_deref().unwrap_or("here"))?;
        let key = item_key(id).ok_or_else(|| raise(&lua, ErrorKind::InvalidArgument, "not an item id"))?;
        Ok::<_, mlua::Error>((task.core, how, key))
    })();
    async move {
        let (core, how, key) = prepared?;
        target::visit_target(&core, buf, key, how)
            .await
            .map_err(|err| raise_model(&lua, &err))
    }
}

fn items(_: &Lua, buf: UserDataRef<Buffer>) -> mlua::Result<Items> {
    Ok(Items(buf.id()))
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    super::install_with(reg, "list", |vm| {
        let list = vm.namespace("list")?;
        let lua = vm.lua();
        list.set("define", lua.create_function(define)?)?;
        list.set("create", lua.create_function(create)?)?;
        list.set("show", lua.create_function(show)?)?;
        list.set("items", lua.create_function(items)?)?;
        list.set("visit_target", lua.create_async_function(visit_target)?)
    })
}

pub(crate) const STUBS: &str = r#"
class ned.Items -- A list buffer's items.
fn ned.Items:set(items: table[]) -- Replaces the items.
fn ned.Items:add(item: table): integer -- Adds an item.
fn ned.Items:at(pos: ned.Pos): table|nil -- The item at `pos`.
fn ned.Items:iter(): fun(): table -- One item per step.
fn ned.Items:count(): integer -- How many items there are.
fn ned.list.define(mode: string, behavior: {visit?: async fun(buf: ned.Buffer, item: table, how: string), up?: async fun(buf: ned.Buffer), refine?: async fun(buf: ned.Buffer, item: table), click?: async fun(buf: ned.Buffer, item: table, ev: {button: string, clicks: integer}): boolean|nil, skip?: string[], editable?: table}) -- Gives a list mode a behaviour.
fn ned.list.create(spec: {name?: string, kind?: string, mode?: string, dir?: string, text?: string, locus?: boolean}): ned.Buffer -- Makes a list buffer, a tool's of `kind` (`list` by default).
fn ned.list.show(buf: ned.Buffer, how?: "here"|"other"|"popup") -- Shows a list buffer.
fn ned.list.items(buf: ned.Buffer): ned.Items -- A list buffer's items.
afn ned.list.visit_target(buf: ned.Buffer, id: integer, how?: string) -- The standard visit.
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whole_lines_include_terminators_but_editable_text_does_not() {
        let text = Text::from("abc\r\ndef\nend");
        for (line, all, editable) in [(1, 0..5, 0..3), (2, 5..9, 5..8), (3, 9..12, 9..12)] {
            assert_eq!(whole_line(&text, line), all);
            assert_eq!(editable_range(&text, all, 0), editable);
        }
        assert_eq!(editable_range(&text, 5..9, usize::MAX), 8..8);
    }
}
