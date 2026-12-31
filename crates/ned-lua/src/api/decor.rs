// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Decoration providers fill visible ranges after publication. Until a provider replies,
//! the view keeps the previous decorations. Discard replies for stale buffer versions.

use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use mlua::{AnyUserData, FromLua, Function, Lua, Table, UserData, UserDataFields, UserDataMethods};
use ned_base::{
    BufferId, CancelToken, DecorId, ErrorKind, FaceId, NamespaceId, Payload, Pos, SubId, ViewId, WireId,
};
use ned_core::AsyncCx;
use ned_core::editor::Editor;
use ned_core::event::bus::subscribe_with;
use ned_core::event::{BufferKinds, EventKind, Scope, SubOptions, Subscription};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::{Callback, ScriptError, ScriptFn, ScriptTask, SourceLoc, Value};
use ned_text::{
    CursorRel, DecorFilter, DecorKind, DecorScope, Decoration, EolStyle, FoldPlaceholder, FringeBitmap,
    FringeItem, FringeSide, Gravity, Placement, Reveal, Side, StyledText, VRow, VcsKind,
};

use super::buffer::Buffer;
use super::modal::Registration;
use super::refuse_unknown;
use crate::callable::{Convention, LuaFn};
use crate::convert::{self, LuaData, LuaPos};
use crate::error::{self, Refusal, killed};
use crate::vm::Shared;

/// Items between interrupt checks in a bulk set. The Lua hook cannot interrupt Rust code.
const INTERRUPT_EVERY: usize = 4096;

#[derive(Clone, Debug)]
pub struct Namespace {
    id: NamespaceId,
    name: Arc<str>,
}

#[derive(Debug, Default)]
struct Namespaces(HashMap<NamespaceId, NamespaceState>);

/// All handles for a namespace share the last priority supplied.
#[derive(Clone, Copy, Debug, Default)]
struct NamespaceState {
    /// Counts Lua writes, including removals that find nothing.
    epoch: u64,
    priority: i32,
}

impl UserData for Namespace {
    fn add_fields<F: UserDataFields<Self>>(fields: &mut F) {
        fields.add_field_method_get("name", |_, this| Ok(this.name.to_string()));
        fields.add_field_method_get("id", |_, this| Ok(this.id.0));
        fields.add_field_method_get("priority", |lua, this| Ok(state(lua, this.id)?.priority));
        fields.add_field_method_get("epoch", |lua, this| Ok(state(lua, this.id)?.epoch));
    }

    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method(
            "set",
            |lua, this, (buf, list, opts): (AnyUserData, Table, Option<Table>)| {
                set(lua, this, buffer_of(&buf)?, &list, opts.as_ref())
            },
        );
        methods.add_method("add", |lua, this, (buf, item): (AnyUserData, Table)| {
            add(lua, this, buffer_of(&buf)?, &item)
        });
        methods.add_method("remove", |lua, this, (buf, id): (AnyUserData, u64)| {
            remove(lua, this, buffer_of(&buf)?, id)
        });
        methods.add_method("clear", |lua, this, (buf, opts): (AnyUserData, Option<Table>)| {
            clear(lua, this, buffer_of(&buf)?, opts.as_ref())
        });
        methods.add_method("get", |lua, this, (buf, opts): (AnyUserData, Option<Table>)| {
            get(lua, this, buffer_of(&buf)?, opts.as_ref())
        });
    }
}

fn invalid(message: impl Into<String>) -> Refusal {
    (ErrorKind::InvalidArgument, message.into())
}

fn bad(lua: &Lua, message: impl std::fmt::Display) -> mlua::Error {
    error::raise(lua, ErrorKind::InvalidArgument, format!("decoration: {message}"))
}

fn buffer_of(buf: &AnyUserData) -> mlua::Result<BufferId> {
    Ok(buf.borrow::<Buffer>()?.id())
}

fn change<R>(lua: &Lua, b: BufferId, f: impl FnOnce(&mut Editor) -> Result<R, Refusal>) -> mlua::Result<R> {
    super::buffer::change(lua, b, |cx, _| {
        let ed = cx.editor();
        ed.flush(b);
        f(ed)
    })
}

fn state(lua: &Lua, ns: NamespaceId) -> mlua::Result<NamespaceState> {
    super::core(lua)?
        .read(|r| state_in(r.editor(), ns))
        .map_err(|err| super::reentrant(lua, err))
}

fn state_in(ed: &Editor, ns: NamespaceId) -> NamespaceState {
    ed.ext
        .get::<Namespaces>()
        .and_then(|n| n.0.get(&ns).copied())
        .unwrap_or_default()
}

fn bump(ed: &mut Editor, ns: NamespaceId) {
    ed.ext
        .get_or_default::<Namespaces>()
        .0
        .entry(ns)
        .or_default()
        .epoch += 1;
}

const NAMESPACE: [&str; 2] = ["rank", "priority"];

/// A namespace is shared by name and survives rollback of the unit that created it.
fn namespace(lua: &Lua, (name, opts): (String, Option<Table>)) -> mlua::Result<Namespace> {
    let (rank, priority) = match &opts {
        Some(opts) => {
            refuse_unknown(lua, opts, &NAMESPACE, "ned.decor.namespace")?;
            (
                opts.get::<Option<i32>>("rank")?,
                opts.get::<Option<i32>>("priority")?,
            )
        }
        None => (None, None),
    };
    let id = super::update(lua, |cx, _| {
        let ed = cx.editor();
        let id = ned_core::decor::namespace(ed, &name);
        // Exhausted IDs leave no registry slot.
        ed.reg.namespaces.get(id)?;
        if let Some(rank) = rank {
            ned_core::decor::set_rank(ed, id, rank);
        }
        if let Some(priority) = priority {
            ed.ext
                .get_or_default::<Namespaces>()
                .0
                .entry(id)
                .or_default()
                .priority = priority;
        }
        Some(id)
    })?
    .ok_or_else(|| error::raise(lua, ErrorKind::TooLarge, "no more decoration namespaces"))?;
    Ok(Namespace {
        id,
        name: Arc::from(name),
    })
}

/// Lua line ranges are one-based and inclusive.
#[derive(Clone, Copy, Debug)]
enum Within {
    Range(LuaPos, LuaPos),
    Lines(u32, u32),
}

const SET: [&str; 3] = ["within", "lines", "version"];

fn within(lua: &Lua, opts: Option<&Table>) -> mlua::Result<Option<Within>> {
    let Some(opts) = opts else {
        return Ok(None);
    };
    if let Some((a, b)) = pair::<LuaPos>(opts, "within")? {
        return Ok(Some(Within::Range(a, b)));
    }
    let Some((first, last)) = pair::<i64>(opts, "lines")? else {
        return Ok(None);
    };
    let line = |l: i64| {
        convert::line_index(l).ok_or_else(|| {
            error::raise(
                lua,
                ErrorKind::InvalidArgument,
                format!("line {l} (lines count from 1)"),
            )
        })
    };
    Ok(Some(Within::Lines(line(first)?, line(last)?)))
}

fn pair<T: mlua::FromLua>(t: &Table, field: &str) -> mlua::Result<Option<(T, T)>> {
    match t.get::<Option<Table>>(field)? {
        Some(pair) => Ok(Some((pair.get(1)?, pair.get(2)?))),
        None => Ok(None),
    }
}

impl Within {
    /// The byte range: lines from the first's start through the last's line break.
    fn resolve(self, ed: &Editor, b: BufferId) -> Result<Range<Pos>, Refusal> {
        let text = ed.buffers.get(b).ok_or_else(killed)?.text();
        match self {
            Within::Range(a, z) => match (a.resolve(ed, b), z.resolve(ed, b)) {
                (Some(a), Some(z)) if a <= z && z <= text.len() => Ok(a..z),
                _ => Err(invalid("the range is outside the text")),
            },
            Within::Lines(first, last) => {
                let start = text.line_range(first).start;
                let end = text
                    .line_range(last.saturating_add(1))
                    .start
                    .max(text.line_range(last).end);
                Ok(start..end.max(start))
            }
        }
    }
}

/// Reject stale replies before reading any items, since field access can run Lua.
fn set(lua: &Lua, ns: &Namespace, b: BufferId, list: &Table, opts: Option<&Table>) -> mlua::Result<bool> {
    if let Some(opts) = opts {
        refuse_unknown(lua, opts, &SET, "ns:set")?;
    }
    let range = within(lua, opts)?;
    let version = super::field::<u64>(opts, "version")?;
    if let Some(v) = version
        && !at_version(lua, b, v)?
    {
        return Ok(false);
    }
    let mut faces = FaceRefs::default();
    let items = read_items(lua, list, &mut faces)?;
    let id = ns.id;
    change(lua, b, |ed| {
        // Reading the items may have run Lua (an `__index`), which may have edited the buffer.
        if version.is_some_and(|v| ed.buffers.get(b).is_some_and(|buffer| buffer.version().0 != v)) {
            return Ok(false);
        }
        let range = range.map(|w| w.resolve(ed, b)).transpose()?;
        let faces = faces.resolve(ed)?;
        let priority = state_in(ed, id).priority;
        let decorations = items
            .into_iter()
            .map(|item| item.resolve(ed, b, priority, &faces))
            .collect::<Result<Vec<_>, _>>()?;
        if let Some(buffer) = ed.buffers.get_mut(b) {
            buffer.derived().decor.replace(id, range, decorations);
        }
        bump(ed, id);
        Ok(true)
    })
}

fn at_version(lua: &Lua, b: BufferId, v: u64) -> mlua::Result<bool> {
    super::core(lua)?
        .read(|r| r.editor().buffers.get(b).map(|buffer| buffer.version().0 == v))
        .map_err(|err| super::reentrant(lua, err))?
        .ok_or_else(|| error::raise_refusal(lua, killed()))
}

fn read_items(lua: &Lua, list: &Table, faces: &mut FaceRefs) -> mlua::Result<Vec<ItemSpec>> {
    let core = super::core(lua)?;
    let interrupt = &core.services().interrupt;
    let mut items = Vec::with_capacity(list.raw_len());
    for (i, item) in list.sequence_values::<Table>().enumerate() {
        if (i + 1) % INTERRUPT_EVERY == 0 && interrupt.fired() {
            return Err(error::interrupted());
        }
        items.push(ItemSpec::read(lua, &item?, faces)?);
    }
    Ok(items)
}

fn add(lua: &Lua, ns: &Namespace, b: BufferId, item: &Table) -> mlua::Result<u64> {
    let mut faces = FaceRefs::default();
    let item = ItemSpec::read(lua, item, &mut faces)?;
    let id = ns.id;
    change(lua, b, |ed| {
        let faces = faces.resolve(ed)?;
        let priority = state_in(ed, id).priority;
        let decoration = item.resolve(ed, b, priority, &faces)?;
        let added = ed
            .buffers
            .get_mut(b)
            .map(|buffer| buffer.derived().decor.add(id, decoration))
            .ok_or_else(killed)?;
        bump(ed, id);
        Ok(added.to_wire())
    })
}

fn remove(lua: &Lua, ns: &Namespace, b: BufferId, id: u64) -> mlua::Result<()> {
    let decoration = DecorId::from_wire(id).ok_or_else(|| {
        error::raise(
            lua,
            ErrorKind::InvalidArgument,
            format!("{id} is not a decoration id"),
        )
    })?;
    let ns = ns.id;
    change(lua, b, |ed| {
        if let Some(buffer) = ed.buffers.get_mut(b) {
            buffer.derived().decor.remove(ns, decoration);
        }
        bump(ed, ns);
        Ok(())
    })
}

fn clear(lua: &Lua, ns: &Namespace, b: BufferId, opts: Option<&Table>) -> mlua::Result<()> {
    if let Some(opts) = opts {
        refuse_unknown(lua, opts, &SET[..2], "ns:clear")?;
    }
    let range = within(lua, opts)?;
    let ns = ns.id;
    change(lua, b, |ed| {
        let range = range.map(|w| w.resolve(ed, b)).transpose()?;
        if let Some(buffer) = ed.buffers.get_mut(b) {
            buffer.derived().decor.replace(ns, range, Vec::new());
        }
        bump(ed, ns);
        Ok(())
    })
}

const GET: [&str; 3] = ["within", "lines", "view"];

fn get(lua: &Lua, ns: &Namespace, b: BufferId, opts: Option<&Table>) -> mlua::Result<Vec<Table>> {
    if let Some(opts) = opts {
        refuse_unknown(lua, opts, &GET, "ns:get")?;
    }
    let range = within(lua, opts)?;
    let view =
        match super::field::<mlua::Value>(opts, "view")? {
            None => None,
            Some(value) => Some(convert::view_id(&value).ok_or_else(|| {
                error::raise(lua, ErrorKind::InvalidArgument, "ns:get: `view` is not a view")
            })?),
        };
    let ns = ns.id;
    // A read, which flushes first: pure callbacks (a binding's `when`, a mode-line segment) may read.
    let found = super::core(lua)?
        .read(|r| {
            let ed = r.editor();
            let buffer = ed.buffers.get(b).ok_or_else(killed)?;
            let range = match range {
                Some(w) => w.resolve(ed, b)?,
                None => 0..buffer.text().len(),
            };
            let filter = DecorFilter {
                view,
                namespaces: Some(vec![ns]),
                ..DecorFilter::default()
            };
            Ok(buffer
                .decor()
                .query(range.start..range.end.max(range.start + 1), &filter)
                .map(|(r, _, d)| Found::of(r, d).named(ed))
                .collect::<Vec<_>>())
        })
        .map_err(|err| super::reentrant(lua, err))?
        .map_err(|r| error::raise_refusal(lua, r))?;
    found.into_iter().map(|f| f.into_lua(lua)).collect()
}

struct Found {
    range: Range<Pos>,
    kind: &'static str,
    priority: i32,
    face: Option<FaceId>,
    face_name: Option<Arc<str>>,
    text: Option<Arc<str>>,
    view: Option<ViewId>,
    data: Option<Payload>,
}

impl Found {
    fn of(range: Range<Pos>, d: &Decoration) -> Found {
        let (kind, face, text) = describe(&d.kind);
        Found {
            range,
            kind,
            priority: d.priority,
            face,
            face_name: None,
            text,
            view: match d.scope {
                DecorScope::View(v) => Some(v),
                DecorScope::Buffer => None,
            },
            data: d.data.clone(),
        }
    }

    fn named(mut self, ed: &Editor) -> Found {
        self.face_name = self.face.and_then(|f| convert::face_name(ed, f));
        self
    }

    fn into_lua(self, lua: &Lua) -> mlua::Result<Table> {
        let t = lua.create_table()?;
        t.set("from", self.range.start)?;
        t.set("to", self.range.end)?;
        t.set("kind", self.kind)?;
        t.set("priority", self.priority)?;
        t.set("face", self.face_name.as_deref())?;
        t.set("text", self.text.as_deref())?;
        t.set("view", self.view.map(super::view::View::new))?;
        if let Some(data) = &self.data {
            t.set("data", LuaData::value(lua, data)?)?;
        }
        Ok(t)
    }
}

fn describe(kind: &DecorKind) -> (&'static str, Option<FaceId>, Option<Arc<str>>) {
    match kind {
        DecorKind::Highlight { face } => ("highlight", Some(*face), None),
        DecorKind::LineFade => ("line_fade", None, None),
        DecorKind::LineFace { face } => ("line_face", Some(*face), None),
        DecorKind::LineBand { face } => ("line_band", Some(*face), None),
        DecorKind::LineShape { face } => ("line_shape", Some(*face), None),
        DecorKind::Underlay { face } => ("underlay", Some(*face), None),
        DecorKind::Gutter { text } => ("gutter", None, Some(Arc::clone(&text.text))),
        DecorKind::Fringe { item, .. } => ("fringe", Some(item.face), None),
        DecorKind::Sized { face, .. } => ("sized", Some(*face), None),
        DecorKind::Inline { text, .. } => ("inline", None, Some(Arc::clone(&text.text))),
        DecorKind::Conceal { replacement } => {
            ("conceal", None, replacement.as_ref().map(|t| Arc::clone(&t.text)))
        }
        DecorKind::Overlay { text } => ("overlay", None, Some(Arc::clone(&text.text))),
        DecorKind::Eol { text, .. } => ("eol", None, Some(Arc::clone(&text.text))),
        DecorKind::VirtualLines { rows, .. } => {
            let text: Vec<&str> = rows.iter().map(|row| &*row.text.text).collect();
            ("virtual_lines", None, Some(Arc::from(text.join("\n"))))
        }
        DecorKind::Button { command, .. } => ("button", None, Some(Arc::clone(command))),
        DecorKind::Fold { placeholder, .. } => match placeholder {
            FoldPlaceholder::Row(text) => ("fold", None, Some(Arc::clone(&text.text))),
            FoldPlaceholder::None => ("fold", None, None),
        },
    }
}

/// Resolve each distinct face once. A bulk set can repeat a name thousands of times.
#[derive(Debug, Default)]
struct FaceRefs {
    names: Vec<String>,
    index: HashMap<Box<[u8]>, FaceRef>,
}

#[derive(Clone, Copy, Debug)]
struct FaceRef(usize);

struct Faces(Vec<FaceId>);

impl FaceRefs {
    fn name(&mut self, lua: &Lua, name: &mlua::LuaString) -> mlua::Result<FaceRef> {
        let bytes = name.as_bytes();
        if let Some(&known) = self.index.get(&*bytes) {
            return Ok(known);
        }
        let text = std::str::from_utf8(&bytes).map_err(|_| bad(lua, "a face name is not UTF-8"))?;
        let face = FaceRef(self.names.len());
        self.names.push(text.to_owned());
        self.index.insert(Box::from(&*bytes), face);
        Ok(face)
    }

    fn resolve(&self, ed: &Editor) -> Result<Faces, Refusal> {
        self.names
            .iter()
            .map(|name| face_id(ed, name))
            .collect::<Result<_, _>>()
            .map(Faces)
    }
}

impl Faces {
    fn get(&self, face: FaceRef) -> FaceId {
        // Every `FaceRef` comes from the `FaceRefs` these faces were looked up from.
        self.0[face.0]
    }
}

#[derive(Clone, Debug, Default)]
struct TextSpec {
    text: String,
    faces: Vec<(Range<u32>, FaceRef)>,
}

impl TextSpec {
    fn read(lua: &Lua, value: mlua::Value, faces: &mut FaceRefs) -> mlua::Result<TextSpec> {
        let mut spec = TextSpec::default();
        match value {
            mlua::Value::String(s) => spec.text.push_str(&s.to_str()?),
            mlua::Value::Table(chunks) => {
                for chunk in chunks.sequence_values::<mlua::Value>() {
                    match chunk? {
                        mlua::Value::String(s) => spec.text.push_str(&s.to_str()?),
                        mlua::Value::Table(t) => {
                            let text: mlua::LuaString = t.get(1)?;
                            let face = match t.get::<Option<mlua::LuaString>>(2)? {
                                Some(name) => Some(faces.name(lua, &name)?),
                                None => None,
                            };
                            spec.push(&text.to_str()?, face);
                        }
                        other => {
                            return Err(bad(
                                lua,
                                format!(
                                    "a text chunk is a string or {{text, face}}, not a {}",
                                    other.type_name()
                                ),
                            ));
                        }
                    }
                }
            }
            other => {
                return Err(bad(
                    lua,
                    format!(
                        "a text is a string or a list of chunks, not a {}",
                        other.type_name()
                    ),
                ));
            }
        }
        Ok(spec)
    }

    fn push(&mut self, chunk: &str, face: Option<FaceRef>) {
        let start = u32::try_from(self.text.len()).unwrap_or(u32::MAX);
        self.text.push_str(chunk);
        if let Some(face) = face {
            let end = u32::try_from(self.text.len()).unwrap_or(u32::MAX);
            self.faces.push((start..end, face));
        }
    }

    fn resolve(self, faces: &Faces) -> StyledText {
        StyledText {
            text: Arc::from(self.text),
            faces: self
                .faces
                .into_iter()
                .map(|(r, face)| (r, faces.get(face)))
                .collect(),
        }
    }
}

fn face_id(ed: &Editor, name: &str) -> Result<FaceId, Refusal> {
    convert::face_id(ed, name).ok_or_else(|| (ErrorKind::NotFound, format!("no face `{name}`")))
}

#[derive(Clone, Copy, Debug)]
enum Place {
    Range(LuaPos, LuaPos),
    At(LuaPos),
    Line(u32),
}

#[derive(Clone, Debug)]
enum KindSpec {
    Highlight(FaceRef),
    LineFace(FaceRef),
    Underlay(FaceRef),
    Eol {
        text: TextSpec,
        right: bool,
    },
    Inline {
        text: TextSpec,
        before: bool,
    },
    Overlay(TextSpec),
    Conceal(Option<TextSpec>),
    Fold(Option<TextSpec>),
    VirtualLines {
        rows: Vec<TextSpec>,
        above: bool,
    },
    Sized {
        face: FaceRef,
        height: u16,
    },
    Fringe {
        bitmap: FringeBitmap,
        face: FaceRef,
        right: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Field {
    From,
    To,
    At,
    AtLine,
    Face,
    LineFace,
    Underlay,
    Eol,
    Align,
    Inline,
    Side,
    Overlay,
    Conceal,
    Fold,
    VirtualLines,
    Above,
    Fringe,
    FringeSide,
    Height,
    Priority,
    View,
    Gravity,
    Evaporate,
    Data,
}

impl Field {
    /// `Data` must be the last variant so the array has a slot for each field.
    const COUNT: usize = Field::Data as usize + 1;

    fn named(name: &[u8]) -> Option<Field> {
        Some(match name {
            b"from" => Field::From,
            b"to" => Field::To,
            b"at" => Field::At,
            b"at_line" => Field::AtLine,
            b"face" => Field::Face,
            b"line_face" => Field::LineFace,
            b"underlay" => Field::Underlay,
            b"eol" => Field::Eol,
            b"align" => Field::Align,
            b"inline" => Field::Inline,
            b"side" => Field::Side,
            b"overlay" => Field::Overlay,
            b"conceal" => Field::Conceal,
            b"fold" => Field::Fold,
            b"virtual_lines" => Field::VirtualLines,
            b"above" => Field::Above,
            b"fringe" => Field::Fringe,
            b"fringe_side" => Field::FringeSide,
            b"height" => Field::Height,
            b"priority" => Field::Priority,
            b"view" => Field::View,
            b"gravity" => Field::Gravity,
            b"evaporate" => Field::Evaporate,
            b"data" => Field::Data,
            _ => return None,
        })
    }
}

/// A single pass over pairs avoids probing every absent field in a bulk set.
struct Fields([mlua::Value; Field::COUNT]);

impl Fields {
    fn read(lua: &Lua, t: &Table) -> mlua::Result<Fields> {
        let mut fields = Fields(std::array::from_fn(|_| mlua::Nil));
        for pair in t.pairs::<mlua::Value, mlua::Value>() {
            let (key, value) = pair?;
            let field = match &key {
                mlua::Value::String(name) => Field::named(&name.as_bytes()),
                _ => None,
            };
            let Some(field) = field else {
                return Err(bad(lua, format!("unknown field `{}`", super::field_name(&key))));
            };
            fields.0[field as usize] = value;
        }
        Ok(fields)
    }

    fn take(&mut self, f: Field) -> mlua::Value {
        std::mem::replace(&mut self.0[f as usize], mlua::Nil)
    }

    fn get<T: FromLua>(&mut self, lua: &Lua, f: Field) -> mlua::Result<T> {
        T::from_lua(self.take(f), lua)
    }

    fn is(&mut self, lua: &Lua, f: Field, value: &str) -> mlua::Result<bool> {
        Ok(self
            .get::<Option<mlua::LuaString>>(lua, f)?
            .is_some_and(|given| *given.as_bytes() == *value.as_bytes()))
    }

    fn face(&mut self, lua: &Lua, f: Field, faces: &mut FaceRefs) -> mlua::Result<Option<FaceRef>> {
        match self.take(f) {
            mlua::Nil => Ok(None),
            mlua::Value::String(name) => faces.name(lua, &name).map(Some),
            other => Err(bad(lua, format!("a face is a name, not a {}", other.type_name()))),
        }
    }

    fn text(&mut self, lua: &Lua, f: Field, faces: &mut FaceRefs) -> mlua::Result<Option<TextSpec>> {
        match self.take(f) {
            mlua::Nil | mlua::Value::Boolean(false) => Ok(None),
            value => TextSpec::read(lua, value, faces).map(Some),
        }
    }
}

/// A decoration as Lua gives it, read before the editor is entered (no Lua runs under the borrow).
#[derive(Clone, Debug)]
struct ItemSpec {
    place: Place,
    kind: KindSpec,
    priority: Option<i32>,
    view: Option<ViewId>,
    gravity: (Gravity, Gravity),
    evaporate: bool,
    data: Option<Payload>,
}

impl ItemSpec {
    fn read(lua: &Lua, t: &Table, faces: &mut FaceRefs) -> mlua::Result<ItemSpec> {
        let mut fields = Fields::read(lua, t)?;
        let place = place(lua, &mut fields)?;
        let gravity = match fields.get::<Option<Table>>(lua, Field::Gravity)? {
            Some(pair) => (
                side_gravity(lua, &pair.get::<String>(1)?)?,
                side_gravity(lua, &pair.get::<String>(2)?)?,
            ),
            None => (Gravity::Left, Gravity::Left),
        };
        let view = match fields.take(Field::View) {
            mlua::Nil => None,
            value => Some(convert::view_id(&value).ok_or_else(|| bad(lua, "`view` is not a view"))?),
        };
        let data = match fields.take(Field::Data) {
            mlua::Nil => None,
            value => Some(LuaData::payload(lua, value)?),
        };
        Ok(ItemSpec {
            place,
            kind: kind_spec(lua, &mut fields, faces)?,
            priority: fields.get(lua, Field::Priority)?,
            view,
            gravity,
            evaporate: fields
                .get::<Option<bool>>(lua, Field::Evaporate)?
                .unwrap_or(false),
            data,
        })
    }

    fn resolve(self, ed: &Editor, b: BufferId, priority: i32, faces: &Faces) -> Result<Decoration, Refusal> {
        let text = ed.buffers.get(b).ok_or_else(killed)?.text();
        let pos = |p: LuaPos| p.resolve(ed, b).ok_or_else(killed);
        let range = match self.place {
            Place::Range(a, z) => pos(a)?..pos(z)?,
            Place::At(a) => {
                let a = pos(a)?;
                a..a
            }
            Place::Line(line) => text.line_range(line),
        };
        if range.start > range.end || text.get_slice(range.clone()).is_none() {
            return Err(invalid(format!("decoration range {range:?} is outside the text")));
        }
        Ok(Decoration {
            range,
            kind: self.kind.resolve(faces),
            priority: self.priority.unwrap_or(priority),
            scope: self.view.map_or(DecorScope::Buffer, DecorScope::View),
            gravity: self.gravity,
            evaporate: self.evaporate,
            data: self.data,
        })
    }
}

fn place(lua: &Lua, fields: &mut Fields) -> mlua::Result<Place> {
    let from: Option<LuaPos> = fields.get(lua, Field::From)?;
    let to: Option<LuaPos> = fields.get(lua, Field::To)?;
    Ok(match (from, to) {
        (Some(a), Some(b)) => Place::Range(a, b),
        (Some(a), None) => Place::At(a),
        (None, _) => match (
            fields.get::<Option<LuaPos>>(lua, Field::At)?,
            fields.get::<Option<i64>>(lua, Field::AtLine)?,
        ) {
            (Some(at), _) => Place::At(at),
            (None, Some(line)) => Place::Line(
                convert::line_index(line)
                    .ok_or_else(|| bad(lua, format!("line {line} (lines count from 1)")))?,
            ),
            (None, None) => return Err(bad(lua, "give `from`/`to`, `at` or `at_line`")),
        },
    })
}

impl KindSpec {
    fn resolve(self, faces: &Faces) -> DecorKind {
        match self {
            KindSpec::Highlight(face) => DecorKind::Highlight {
                face: faces.get(face),
            },
            KindSpec::LineFace(face) => DecorKind::LineFace {
                face: faces.get(face),
            },
            KindSpec::Underlay(face) => DecorKind::Underlay {
                face: faces.get(face),
            },
            KindSpec::Eol { text, right } => DecorKind::Eol {
                text: text.resolve(faces),
                style: if right {
                    EolStyle::RightAligned {
                        reserved: 0,
                        min_room: 0,
                    }
                } else {
                    EolStyle::Trailing { gap: 1 }
                },
            },
            KindSpec::Inline { text, before } => DecorKind::Inline {
                text: text.resolve(faces),
                side: if before { Side::Before } else { Side::After },
                cursor: CursorRel::AfterText,
            },
            KindSpec::Overlay(text) => DecorKind::Overlay {
                text: text.resolve(faces),
            },
            KindSpec::Conceal(text) => DecorKind::Conceal {
                replacement: text.map(|t| t.resolve(faces)),
            },
            KindSpec::Fold(text) => DecorKind::Fold {
                placeholder: match text {
                    Some(text) => FoldPlaceholder::Row(text.resolve(faces)),
                    None => FoldPlaceholder::None,
                },
                reveal: Reveal::Never,
            },
            KindSpec::VirtualLines { rows, above } => DecorKind::VirtualLines {
                placement: if above { Placement::Above } else { Placement::Below },
                rows: rows
                    .into_iter()
                    .map(|row| VRow {
                        indent: 0,
                        text: row.resolve(faces),
                        face: None,
                        extend: false,
                    })
                    .collect::<Vec<_>>()
                    .into(),
                wrap: false,
                embed: None,
            },
            KindSpec::Sized { face, height } => DecorKind::Sized {
                face: faces.get(face),
                height_pct: height,
                prose: None,
            },
            KindSpec::Fringe { bitmap, face, right } => DecorKind::Fringe {
                side: if right {
                    FringeSide::Right
                } else {
                    FringeSide::Left
                },
                item: FringeItem {
                    bitmap,
                    face: faces.get(face),
                    priority: 0,
                },
            },
        }
    }
}

fn side_gravity(lua: &Lua, name: &str) -> mlua::Result<Gravity> {
    super::anchor::gravity(lua, Some(name))
}

/// What an item is: exactly one kind field (`face` also goes with `height` and `fringe`).
fn kind_spec(lua: &Lua, fields: &mut Fields, faces: &mut FaceRefs) -> mlua::Result<KindSpec> {
    let face = fields.face(lua, Field::Face, faces)?;
    let mut kind = None;
    let mut found = |spec: KindSpec| match kind.replace(spec) {
        Some(_) => Err(bad(lua, "an item shows one thing; split it into several items")),
        None => Ok(()),
    };
    if let Some(line_face) = fields.face(lua, Field::LineFace, faces)? {
        found(KindSpec::LineFace(line_face))?;
    }
    if let Some(underlay) = fields.face(lua, Field::Underlay, faces)? {
        found(KindSpec::Underlay(underlay))?;
    }
    if let Some(text) = fields.text(lua, Field::Eol, faces)? {
        let right = fields.is(lua, Field::Align, "right")?;
        found(KindSpec::Eol { text, right })?;
    }
    if let Some(text) = fields.text(lua, Field::Inline, faces)? {
        let before = fields.is(lua, Field::Side, "before")?;
        found(KindSpec::Inline { text, before })?;
    }
    if let Some(text) = fields.text(lua, Field::Overlay, faces)? {
        found(KindSpec::Overlay(text))?;
    }
    for field in [Field::Conceal, Field::Fold] {
        let text = match fields.take(field) {
            mlua::Nil | mlua::Value::Boolean(false) => continue,
            mlua::Value::Boolean(true) => None,
            value => Some(TextSpec::read(lua, value, faces)?),
        };
        found(if field == Field::Fold {
            KindSpec::Fold(text)
        } else {
            KindSpec::Conceal(text)
        })?;
    }
    if let Some(rows) = fields.get::<Option<Vec<mlua::Value>>>(lua, Field::VirtualLines)? {
        let rows = rows
            .into_iter()
            .map(|row| TextSpec::read(lua, row, faces))
            .collect::<mlua::Result<Vec<_>>>()?;
        let above = fields.get::<Option<bool>>(lua, Field::Above)?.unwrap_or(false);
        found(KindSpec::VirtualLines { rows, above })?;
    }
    if let Some(bitmap) = fields.get::<Option<mlua::LuaString>>(lua, Field::Fringe)? {
        let face = face.ok_or_else(|| bad(lua, "a fringe mark needs a `face`"))?;
        let right = fields.is(lua, Field::FringeSide, "right")?;
        let name = bitmap.to_str()?;
        let bitmap =
            fringe_bitmap(&name).ok_or_else(|| bad(lua, format!("unknown fringe bitmap `{name}`")))?;
        found(KindSpec::Fringe { bitmap, face, right })?;
    } else if let Some(height) = fields.get::<Option<u16>>(lua, Field::Height)? {
        let face = face.ok_or_else(|| bad(lua, "a sized decoration needs a `face`"))?;
        found(KindSpec::Sized { face, height })?;
    } else if let Some(face) = face {
        found(KindSpec::Highlight(face))?;
    }
    kind.ok_or_else(|| bad(lua, "give what it shows (`face`, `eol`, `inline`, …)"))
}

fn fringe_bitmap(name: &str) -> Option<FringeBitmap> {
    Some(match name {
        "right_curly_arrow" => FringeBitmap::RightCurlyArrow,
        "left_curly_arrow" => FringeBitmap::LeftCurlyArrow,
        "left_arrow" => FringeBitmap::LeftArrow,
        "right_arrow" => FringeBitmap::RightArrow,
        "right_triangle" => FringeBitmap::RightTriangle,
        "double_arrow" => FringeBitmap::DoubleArrow,
        "fold_collapsed" => FringeBitmap::FoldCollapsed,
        "fold_expanded" => FringeBitmap::FoldExpanded,
        "bookmark" => FringeBitmap::Bookmark,
        "vcs_added" => FringeBitmap::Vcs(VcsKind::Added),
        "vcs_changed" => FringeBitmap::Vcs(VcsKind::Changed),
        "vcs_deleted" => FringeBitmap::Vcs(VcsKind::Deleted),
        _ => return None,
    })
}

struct Provider(LuaFn);

impl Provider {
    /// Skip the event's buffer and convert zero-based lines to Lua's one-based lines.
    fn args(args: &[Value]) -> Vec<Value> {
        let line = |v: Option<&Value>| match v {
            Some(Value::Int(l)) => Value::Int(l + 1),
            _ => Value::Nil,
        };
        vec![
            args.get(1).cloned().unwrap_or(Value::Nil),
            line(args.get(2)),
            line(args.get(3)),
            args.get(4).cloned().unwrap_or(Value::Nil),
        ]
    }
}

impl ScriptFn for Provider {
    fn call(&self, core: &AsyncCx, args: Vec<Value>) -> Result<Value, ScriptError> {
        self.0.call(core, Provider::args(&args))
    }

    fn start(&self, core: &AsyncCx, args: Vec<Value>, cancel: CancelToken) -> ScriptTask {
        self.0.start(core, Provider::args(&args), cancel)
    }

    fn origin(&self) -> SourceLoc {
        self.0.origin()
    }
}

const PROVIDER: [&str; 2] = ["namespace", "on_visible"];

fn provider(lua: &Lua, spec: Table) -> mlua::Result<Registration> {
    refuse_unknown(lua, &spec, &PROVIDER, "ned.decor.provider")?;
    let bad = |message: &str| {
        error::raise(
            lua,
            ErrorKind::InvalidArgument,
            format!("ned.decor.provider: {message}"),
        )
    };
    let named = match spec.get::<mlua::Value>("namespace")? {
        mlua::Value::UserData(ud) => ud.borrow::<Namespace>()?.name.to_string(),
        mlua::Value::String(name) => name.to_str()?.to_owned(),
        _ => return Err(bad("`namespace` (a namespace or its name) is required")),
    };
    let on_visible: Function = spec
        .get::<Option<Function>>("on_visible")?
        .ok_or_else(|| bad("`on_visible` is required"))?;
    let shared = Shared::of(lua)?;
    let func = LuaFn::new(&shared, on_visible, Convention::Plain);
    let id = super::update(lua, |cx, shared| {
        let ed = cx.editor();
        ed.reg.namespaces.id(&named)?;
        let (unit, class) = shared.units.owner(ed);
        let subscription = Subscription {
            id: SubId::default(),
            kind: EventKind::ViewVisibleRange,
            priority: 0,
            scope: Scope::Global,
            once: false,
            is_async: false,
            callback: Callback::Script(Rc::new(Provider(func))),
            owner: unit,
        };
        let options = SubOptions {
            kinds: Some(BufferKinds::all()),
            about: None,
        };
        Some(subscribe_with(
            &mut Registrar::new(ed, unit, class),
            subscription,
            options,
        ))
    })?
    .ok_or_else(|| {
        error::raise(
            lua,
            ErrorKind::NotFound,
            format!("no decoration namespace `{named}`"),
        )
    })?;
    shared.units.count(|r| r.hooks += 1);
    Ok(Registration::new(move |cx| {
        cx.editor().reg.subscriptions.remove(id);
    }))
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    super::install_with(reg, "decor", |vm| {
        let lua = vm.lua();
        let decor = vm.namespace("decor")?;
        decor.set("namespace", lua.create_function(namespace)?)?;
        decor.set("provider", lua.create_function(provider)?)
    })
}

pub(crate) const STUBS: &str = r#"
class ned.Namespace -- A decoration namespace (`ned.decor.namespace`).
field ned.Namespace.epoch: integer -- How many changes were made through it.
field ned.Namespace.priority: integer -- Its decorations' default priority.
fn ned.Namespace:set(buf: ned.Buffer, list: table[], opts?: {within?: integer[], lines?: integer[], version?: integer}): boolean -- Replaces its decorations inside the range in one bulk operation.
fn ned.Namespace:add(buf: ned.Buffer, item: table): integer -- Adds one decoration; its id.
fn ned.Namespace:remove(buf: ned.Buffer, id: integer) -- Removes a decoration.
fn ned.Namespace:clear(buf: ned.Buffer, opts?: {within?: integer[], lines?: integer[]}) -- Removes its decorations inside the range.
fn ned.Namespace:get(buf: ned.Buffer, opts?: {within?: integer[], lines?: integer[], view?: ned.View}): table[] -- Lists its decorations.
fn ned.decor.namespace(name: string, opts?: {rank?: integer, priority?: integer}): ned.Namespace -- The namespace `name`, made on first use.
fn ned.decor.provider(spec: {namespace: ned.Namespace|string, on_visible: fun(view: ned.View, first: integer, last: integer, version: integer)}): ned.Handle -- Fills a namespace for the lines a view shows (from 1).
"#;
