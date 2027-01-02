// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! The current view can be a prompt even while a window is selected.
//! Handle equality survives closing a view. Reading its contents raises `not_found`.
//! Layout queries require `update`, so pure callbacks get `reentrant`.
//! Lines are 1-based. Byte offsets and cells are 0-based.

use mlua::{AnyUserData, Lua, MetaMethod, Table, UserData, UserDataFields, UserDataMethods};
use ned_base::{BufferId, ErrorKind, Pos, ViewId, WireId};
use ned_core::command::CmdFlags;
use ned_core::cx::Cx;
use ned_core::editor::Editor;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::view::ops::{self, Place};
use ned_core::view::view::{self as model, ViewRole};
use ned_core::view::{Axis, pointer};
use ned_text::{RegionState, Selection};

use super::buffer::Buffer;
use crate::error;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct View(ViewId);

impl View {
    pub fn new(id: ViewId) -> Self {
        View(id)
    }

    pub fn id(&self) -> ViewId {
        self.0
    }
}

impl UserData for View {
    fn add_fields<F: UserDataFields<Self>>(fields: &mut F) {
        fields.add_field_method_get("id", |_, this| Ok(this.0.to_wire()));
        fields.add_field_method_get("buffer", |lua, this| {
            read(lua, this.0, |ed, v| {
                ed.views.get(v).map(|v| Buffer::new(v.buffer))
            })
        });
        fields.add_field_method_get("role", |lua, this| {
            read(lua, this.0, |ed, v| ed.views.get(v).map(|v| role_name(v.role)))
        });
        fields.add_field_method_get("opt", |lua, this| {
            let scope = lua.create_table()?;
            scope.set("view", this.0.to_wire())?;
            super::option::proxy(lua, None, &mlua::Value::Table(scope))
        });
    }

    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("selections", |lua, this, ()| selections(lua, this.0));
        methods.add_method(
            "set_selections",
            |lua, this, (list, opts): (Table, Option<Table>)| {
                set_selections(lua, this.0, &list, opts.as_ref())
            },
        );
        methods.add_method("select", |lua, this, ()| {
            let selected = super::update(lua, |cx, _| ops::select(cx.editor(), this.0))?;
            selected.map_err(|err| error::raise_model(lua, &err))
        });
        methods.add_method(
            "split",
            |lua, this, (dir, size): (Option<String>, Option<u32>)| split(lua, this.0, dir.as_deref(), size),
        );
        methods.add_method("close", |lua, this, ()| close(lua, this.0));
        methods.add_method("set_buffer", |lua, this, buf: AnyUserData| {
            let buffer = buf.borrow::<Buffer>()?.id();
            let shown = super::update(lua, |cx, _| ops::show(cx.editor(), this.0, buffer))?;
            shown.map(drop).map_err(|err| error::raise_model(lua, &err))
        });
        methods.add_method("recenter", |lua, this, ()| layout(lua, this.0, model::recenter));
        methods.add_method("scroll", |lua, this, rows: i64| {
            super::update(lua, |cx, _| pointer::scroll(cx.editor(), this.0, rows))
        });
        methods.add_method("visible_range", |lua, this, ()| visible_range(lua, this.0));
        methods.add_method("geometry", |lua, this, ()| geometry(lua, this.0));
        methods.add_method("xy_of", |lua, this, pos: Pos| {
            let at = super::update(lua, |cx, _| model::xy_of(cx.editor(), this.0, pos))?;
            Ok(at.map_or((None, None), |(x, y)| (Some(x), Some(y))))
        });
        methods.add_method("pos_at", |lua, this, (x, y): (u32, u32)| {
            layout(lua, this.0, |ed, v| model::pos_at(ed, v, x, y))
        });
        methods.add_method("visual_line", |lua, this, pos: Pos| {
            layout(lua, this.0, |ed, v| model::visual_line(ed, v, pos))
        });
        methods.add_method("move_visual", |lua, this, (pos, n): (Pos, i32)| {
            layout(lua, this.0, |ed, v| model::move_visual(ed, v, pos, n))
        });
        methods.add_method("window_end", |lua, this, ()| {
            layout(lua, this.0, model::window_end)
        });
        methods.add_method("screen_text", |lua, this, ()| {
            layout(lua, this.0, model::screen_text)
        });
        methods.add_meta_method(MetaMethod::Eq, |_, this, other: mlua::Value| {
            Ok(matches!(other, mlua::Value::UserData(ud) if ud.borrow::<View>().is_ok_and(|v| v.0 == this.0)))
        });
        methods.add_meta_method(MetaMethod::ToString, |_, this, ()| {
            Ok(format!("View({})", this.0.to_wire()))
        });
    }
}

fn role_name(role: ViewRole) -> &'static str {
    match role {
        ViewRole::Window => "window",
        ViewRole::Popup { .. } => "popup",
        ViewRole::Float(_) => "float",
        ViewRole::Prompt => "prompt",
        ViewRole::Preview => "preview",
    }
}

pub(crate) fn dead(lua: &Lua) -> mlua::Error {
    error::raise(lua, ErrorKind::NotFound, "the view was closed")
}

fn read<R>(lua: &Lua, v: ViewId, f: impl FnOnce(&Editor, ViewId) -> Option<R>) -> mlua::Result<R> {
    let core = super::core(lua)?;
    core.read(|r| f(r.editor(), v))
        .map_err(|err| super::reentrant(lua, err))?
        .ok_or_else(|| dead(lua))
}

fn layout<R>(lua: &Lua, v: ViewId, f: impl FnOnce(&mut Editor, ViewId) -> Option<R>) -> mlua::Result<R> {
    super::update(lua, |cx, _| f(cx.editor(), v))?.ok_or_else(|| dead(lua))
}

pub(crate) fn view_of(lua: &Lua, value: &mlua::Value) -> mlua::Result<Option<ViewId>> {
    if let mlua::Value::UserData(ud) = value
        && let Ok(view) = ud.borrow::<View>()
    {
        return Ok(Some(view.0));
    }
    super::option::view_arg(lua, value)
}

pub(crate) fn view_or_current(lua: &Lua, value: &mlua::Value) -> mlua::Result<ViewId> {
    if let Some(view) = view_of(lua, value)? {
        return Ok(view);
    }
    let core = super::core(lua)?;
    core.read(|r| focused(r.editor()))
        .map_err(|err| super::reentrant(lua, err))?
        .ok_or_else(|| error::raise(lua, ErrorKind::NotFound, "no view has focus"))
}

pub(crate) fn focused(ed: &Editor) -> Option<ViewId> {
    ed.focused_view(ed.focused_frame()?)
}

fn selections(lua: &Lua, v: ViewId) -> mlua::Result<Table> {
    // `read` flushes pending edits first, so the selections are mapped through them.
    let sels = read(lua, v, |ed, v| ed.views.get(v).map(|view| view.sels.clone()))?;
    let list = lua.create_table()?;
    for (i, sel) in sels.as_slice().iter().enumerate() {
        let entry = lua.create_table()?;
        entry.set("head", sel.head)?;
        entry.set("mark", sel.mark)?;
        entry.set("primary", i == sels.primary_index())?;
        list.push(entry)?;
    }
    Ok(list)
}

/// `primary` is a 1-based index here, although `selections()` returns a flag per selection.
fn set_selections(lua: &Lua, v: ViewId, list: &Table, opts: Option<&Table>) -> mlua::Result<()> {
    let mut wanted = Vec::new();
    for entry in list.sequence_values::<mlua::Value>() {
        wanted.push(selection_of(lua, &entry?)?);
    }
    let primary = super::field::<usize>(opts, "primary")?.unwrap_or(1);
    let active = match super::field::<String>(opts, "region")?.as_deref() {
        None | Some("inactive") => false,
        Some("active") => true,
        Some(other) => {
            return Err(error::raise(
                lua,
                ErrorKind::InvalidArgument,
                format!("unknown region state `{other}`"),
            ));
        }
    };
    if wanted.is_empty() || primary == 0 || primary > wanted.len() {
        return Err(error::raise(
            lua,
            ErrorKind::InvalidArgument,
            "set_selections takes at least one selection and a primary index among them",
        ));
    }
    let set = super::update(lua, |cx, _| apply_selections(cx, v, &wanted, primary - 1, active))?;
    set.map_err(|r| error::raise_refusal(lua, r))
}

fn selection_of(lua: &Lua, value: &mlua::Value) -> mlua::Result<Selection> {
    match value {
        mlua::Value::Integer(_) | mlua::Value::Number(_) => Ok(Selection::at(lua.unpack(value.clone())?)),
        mlua::Value::Table(t) => Ok(Selection {
            mark: t.get("mark")?,
            ..Selection::at(t.get("head")?)
        }),
        _ => Err(error::raise(
            lua,
            ErrorKind::InvalidArgument,
            "a selection is {head = pos, mark = pos} or a position",
        )),
    }
}

fn apply_selections(
    cx: &mut Cx<'_>,
    v: ViewId,
    wanted: &[Selection],
    primary: usize,
    active: bool,
) -> Result<(), error::Refusal> {
    let inv = cx.core().invocation();
    let ed = cx.editor();
    let buffer = ed
        .views
        .get(v)
        .map(|view| view.buffer)
        .ok_or_else(|| (ErrorKind::NotFound, "the view was closed".to_owned()))?;
    ed.flush(buffer);
    let text = ed
        .buffers
        .get(buffer)
        .map(|b| b.text())
        .ok_or_else(|| (ErrorKind::NotFound, "the view's buffer was killed".to_owned()))?;
    let fits = |p: Pos| text.get_slice(0..p).is_some();
    if let Some(bad) = wanted
        .iter()
        .flat_map(|s| std::iter::once(s.head).chain(s.mark))
        .find(|p| !fits(*p))
    {
        return Err((
            ErrorKind::InvalidArgument,
            format!("position {bad} is outside the text or not on a character boundary"),
        ));
    }
    let sels = &mut ed.views[v].sels;
    // A whole-view motion supplies one destination per cursor in buffer order. Move the
    // heads together so overlapping ranges merge with their original marks and primary.
    if sels.region.is_active()
        && sels.len() == wanted.len()
        && inv.is_some_and(|inv| {
            inv.view == v
                && inv.buffer == buffer
                && ed
                    .reg
                    .commands
                    .get(inv.command)
                    .is_some_and(|def| def.flags.contains(CmdFlags::SHIFT_SELECT))
        })
    {
        sels.update(|i, s| s.head = wanted[i].head);
        return Ok(());
    }
    // Normalize once with the requested region. Merging equal heads while
    // inactive drops one of the two marks before the ranges can be united.
    let region = if active {
        RegionState::Active
    } else {
        RegionState::Inactive
    };
    sels.assign(wanted, primary, region, false);
    Ok(())
}

fn split(lua: &Lua, v: ViewId, dir: Option<&str>, size: Option<u32>) -> mlua::Result<View> {
    let (axis, after) = match dir.unwrap_or("below") {
        "below" => (Axis::Vertical, true),
        "above" => (Axis::Vertical, false),
        "right" => (Axis::Horizontal, true),
        "left" => (Axis::Horizontal, false),
        other => {
            return Err(error::raise(
                lua,
                ErrorKind::InvalidArgument,
                format!("unknown split direction `{other}`"),
            ));
        }
    };
    let made = super::update(lua, |cx, _| ops::split(cx, v, axis, after, size))?;
    made.map(View).map_err(|err| error::raise_model(lua, &err))
}

fn close(lua: &Lua, v: ViewId) -> mlua::Result<()> {
    let closed = super::update(lua, |cx, _| {
        let ed = cx.editor();
        match ops::locate(ed, v).map(|l| l.place) {
            Some(Place::Float) => {
                ned_core::view::float::close(ed, v);
                Ok(())
            }
            _ => ops::delete(ed, v),
        }
    })?;
    closed.map_err(|err| error::raise_model(lua, &err))
}

/// The range belongs to the last snapshot, which can lag behind the buffer.
fn visible_range(lua: &Lua, v: ViewId) -> mlua::Result<Option<Table>> {
    let range = read(lua, v, |ed, v| ed.views.get(v).map(|view| view.visible))?;
    range
        .map(|r| {
            let t = lua.create_table()?;
            t.set("first_line", r.first_line + 1)?;
            t.set("last_line", r.last_line + 1)?;
            t.set("version", r.version.0)?;
            Ok(t)
        })
        .transpose()
}

fn geometry(lua: &Lua, v: ViewId) -> mlua::Result<Option<Table>> {
    let core = super::core(lua)?;
    let cells = core
        .read(|r| ops::cells_of(r.editor(), v, &r.services().metrics.load_full()))
        .map_err(|err| super::reentrant(lua, err))?;
    cells
        .map(|c| {
            let t = lua.create_table()?;
            t.set("col", c.col)?;
            t.set("row", c.row)?;
            t.set("cols", c.cols)?;
            t.set("rows", c.rows)?;
            Ok(t)
        })
        .transpose()
}

fn current(lua: &Lua, (): ()) -> mlua::Result<Option<View>> {
    let core = super::core(lua)?;
    core.read(|r| focused(r.editor()).map(View))
        .map_err(|err| super::reentrant(lua, err))
}

fn list(lua: &Lua, opts: Option<Table>) -> mlua::Result<Vec<View>> {
    let all = opts
        .map(|o| o.get::<Option<bool>>("all"))
        .transpose()?
        .flatten()
        .unwrap_or(false);
    let core = super::core(lua)?;
    core.read(|r| {
        let ed = r.editor();
        if all {
            return ed.views.keys().map(View).collect();
        }
        let Some(frame) = ed.focused_frame().and_then(|f| ed.frames.get(f)) else {
            return Vec::new();
        };
        let windows = frame.tab().map(|t| t.windows()).unwrap_or_default();
        let floats = frame.floats.iter().map(|f| f.view);
        let prompts = frame
            .echo
            .prompts
            .iter()
            .filter_map(|p| ed.prompts.get(*p).map(|p| p.view));
        windows
            .into_iter()
            .chain(floats)
            .chain(prompts)
            .map(View)
            .collect()
    })
    .map_err(|err| super::reentrant(lua, err))
}

pub(crate) fn buffer_of(lua: &Lua, value: &mlua::Value) -> mlua::Result<Option<BufferId>> {
    match value {
        mlua::Value::Nil => Ok(None),
        mlua::Value::UserData(ud) => Ok(Some(ud.borrow::<Buffer>()?.id())),
        _ => Err(error::raise(lua, ErrorKind::InvalidArgument, "expected a buffer")),
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    super::install_with(reg, "view", |vm| {
        let lua = vm.lua();
        let ns = vm.namespace("view")?;
        ns.set("current", lua.create_function(current)?)?;
        ns.set("list", lua.create_function(list)?)
    })
}

pub(crate) const STUBS: &str = r#"
class ned.View -- A window, the popup, a float, a prompt line or a preview.
field ned.View.id: integer
field ned.View.buffer: ned.Buffer
field ned.View.role: "window"|"popup"|"float"|"prompt"|"preview"
field ned.View.opt: table -- Its options.
fn ned.View:selections(): {head: integer, mark: integer|nil, primary: boolean}[] -- Its selections, in buffer order.
fn ned.View:set_selections(list: (integer|{head: integer, mark?: integer})[], opts?: {primary?: integer, region?: "active"|"inactive"}) -- Replaces its selections.
fn ned.View:select() -- Selects the window.
fn ned.View:split(dir?: "below"|"above"|"right"|"left", size?: integer): ned.View -- A new window beside it.
fn ned.View:close() -- Deletes the window or the popup, closes the float; the buffer stays.
fn ned.View:set_buffer(buf: ned.Buffer) -- Shows `buf` in it.
fn ned.View:recenter() -- Scrolls so that point's row is in the middle.
fn ned.View:scroll(rows: integer) -- Scrolls by `rows` (up for a negative count).
fn ned.View:visible_range(): {first_line: integer, last_line: integer, version: integer}|nil -- What the last snapshot showed.
fn ned.View:geometry(): {col: integer, row: integer, cols: integer, rows: integer}|nil -- Its cells in the frame.
fn ned.View:xy_of(pos: integer): integer|nil, integer|nil -- The text-area cell drawing `pos` (column after sideways scrolling, row); nil off screen.
fn ned.View:pos_at(x: integer, y: integer): integer -- The position drawn at text-area cell `x` of row `y`, as `xy_of` counts them.
fn ned.View:visual_line(pos: integer): integer, integer -- The first and last positions of `pos`'s screen row.
fn ned.View:move_visual(pos: integer, n: integer): integer, integer -- The position `n` screen rows away, and the rows moved.
fn ned.View:window_end(): integer -- The last position it shows.
fn ned.View:screen_text(): string -- The text it showed in the last snapshot, a line per row.
fn ned.view.current(): ned.View|nil -- The view keys go to.
fn ned.view.list(opts?: {all?: boolean}): ned.View[] -- The focused frame's views, or every view.
"#;
