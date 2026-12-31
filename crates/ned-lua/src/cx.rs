// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `ned.Cx` belongs to one command invocation. `ned.Sel` is valid only during its `each` body.

use std::cell::{Cell, RefCell};
use std::ops::Range;
use std::sync::Arc;

use mlua::{AnyUserData, Lua, MultiValue, UserData, UserDataFields, UserDataMethods};
use ned_base::{BufferId, CommandId, ErrorKind, Pos, ViewId};
use ned_core::AsyncCx;
use ned_core::command::{Invocation, InvokeOrigin, Prefix};
use ned_core::cx::Cx;
use ned_core::edit::EditError;
use ned_core::editor::Editor;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::select::SelCx;
use ned_core::select::each::{ScriptSel, script_selection, with_script_selection};

use crate::api::buffer::Buffer;
use crate::api::view::View;
use crate::convert::LuaPos;
use crate::{api, error};

/// All bodies of an `each` run share the same lazy `Buffer` and `View` handles.
#[derive(Clone, Debug)]
pub struct CommandCx {
    inv: Option<Invocation>,
    buffer: Option<BufferId>,
    view: Option<ViewId>,
    buffer_handle: RefCell<Option<AnyUserData>>,
    view_handle: RefCell<Option<AnyUserData>>,
}

impl CommandCx {
    pub(crate) fn of(core: &AsyncCx) -> CommandCx {
        let (buffer, view, inv) = match core.invocation() {
            Some(inv) => (Some(inv.buffer), Some(inv.view), Some(inv)),
            None => {
                let view = core.read(|r| api::view::focused(r.editor())).ok().flatten();
                let buffer = core
                    .read(|r| view.and_then(|v| r.editor().views.get(v)).map(|v| v.buffer))
                    .ok()
                    .flatten();
                (buffer, view, None)
            }
        };
        CommandCx {
            inv,
            buffer,
            view,
            buffer_handle: RefCell::default(),
            view_handle: RefCell::default(),
        }
    }

    pub(crate) fn same_invocation(&self, other: &CommandCx) -> bool {
        let seen = |inv: &Invocation| {
            (
                inv.id,
                inv.command,
                inv.prefix,
                inv.origin,
                inv.view,
                inv.buffer,
                inv.last,
            )
        };
        match (&self.inv, &other.inv) {
            (Some(a), Some(b)) => seen(a) == seen(b) && a.keys == b.keys,
            (None, None) => (self.buffer, self.view) == (other.buffer, other.view),
            _ => false,
        }
    }
}

fn kept<T: UserData + 'static>(
    lua: &Lua,
    slot: &RefCell<Option<AnyUserData>>,
    handle: Option<T>,
) -> mlua::Result<Option<AnyUserData>> {
    let Some(handle) = handle else {
        return Ok(None);
    };
    if let Some(made) = slot.borrow().clone() {
        return Ok(Some(made));
    }
    // Made without the slot borrowed: an allocation may run finalizers, which run Lua that may read this
    // field. The first handle stored wins.
    let made = lua.create_userdata(handle)?;
    Ok(Some(slot.borrow_mut().get_or_insert(made).clone()))
}

impl UserData for CommandCx {
    fn add_fields<F: UserDataFields<Self>>(fields: &mut F) {
        fields.add_field_method_get("buffer", |lua, this| {
            kept(lua, &this.buffer_handle, this.buffer.map(Buffer::new))
        });
        fields.add_field_method_get("view", |lua, this| {
            kept(lua, &this.view_handle, this.view.map(View::new))
        });
        fields.add_field_method_get("prefix", |_, this| {
            Ok(this.inv.as_ref().map_or(1, |inv| inv.prefix.numeric()))
        });
        fields.add_field_method_get("prefix_raw", |lua, this| {
            prefix_raw(lua, this.inv.as_ref().map_or(Prefix::None, |inv| inv.prefix))
        });
        fields.add_field_method_get("region_active", |lua, this| region_active(lua, this.view));
        fields.add_field_method_get("keys", |_, this| {
            Ok(this
                .inv
                .as_ref()
                .map(|inv| inv.keys.to_string())
                .unwrap_or_default())
        });
        fields.add_field_method_get("this", |lua, this| {
            command_name(lua, this.inv.as_ref().map(|inv| inv.command))
        });
        fields.add_field_method_get("last", |lua, this| {
            command_name(lua, this.inv.as_ref().and_then(|inv| inv.last))
        });
        fields.add_field_method_get("origin", |_, this| {
            Ok(this.inv.as_ref().map_or("lua", |inv| origin_name(inv.origin)))
        });
    }
}

/// Wrap a universal prefix in a table so Lua can distinguish it from a typed number.
fn prefix_raw(lua: &Lua, prefix: Prefix) -> mlua::Result<mlua::Value> {
    use mlua::IntoLua;
    match prefix {
        Prefix::None => Ok(mlua::Nil),
        Prefix::Universal(_) => Ok(mlua::Value::Table(lua.create_sequence_from([prefix.numeric()])?)),
        Prefix::Number(n) => n.into_lua(lua),
        Prefix::Minus => "-".into_lua(lua),
    }
}

fn region_active(lua: &Lua, view: Option<ViewId>) -> mlua::Result<bool> {
    let Some(view) = view else {
        return Ok(false);
    };
    api::core(lua)?
        .read(|r| {
            r.editor()
                .views
                .get(view)
                .is_some_and(|v| v.sels.region.is_active())
        })
        .map_err(|err| api::reentrant(lua, err))
}

fn command_name(lua: &Lua, id: Option<CommandId>) -> mlua::Result<Option<String>> {
    let Some(id) = id else {
        return Ok(None);
    };
    api::core(lua)?
        .read(|r| r.editor().reg.commands.get(id).map(|d| d.name.to_string()))
        .map_err(|err| api::reentrant(lua, err))
}

pub(crate) fn origin_name(origin: InvokeOrigin) -> &'static str {
    match origin {
        InvokeOrigin::Key => "key",
        InvokeOrigin::MetaX => "meta_x",
        InvokeOrigin::Lua => "lua",
        InvokeOrigin::Api(_) => "api",
        InvokeOrigin::Macro => "macro",
        InvokeOrigin::Repeat => "repeat",
        InvokeOrigin::Menu => "menu",
        InvokeOrigin::Mouse => "mouse",
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Sel {
    body: u64,
}

/// Bump on both entry and exit to invalidate old selections. Bodies cannot yield or overlap,
/// so a VM-local counter suffices without borrowing the editor.
#[derive(Debug, Default)]
struct Bodies(Cell<u64>);

impl Sel {
    pub(crate) fn start(lua: &Lua) -> Sel {
        Sel { body: bump(lua) }
    }

    pub(crate) fn finish(lua: &Lua) {
        bump(lua);
    }

    fn live(self, lua: &Lua) -> mlua::Result<()> {
        let now = lua.app_data_ref::<Bodies>().map(|b| b.0.get());
        if now == Some(self.body) {
            Ok(())
        } else {
            Err(ended(lua))
        }
    }
}

fn bump(lua: &Lua) -> u64 {
    lua.app_data_ref::<Bodies>().map_or(0, |bodies| {
        let next = bodies.0.get() + 1;
        bodies.0.set(next);
        next
    })
}

impl UserData for Sel {
    fn add_fields<F: UserDataFields<Self>>(fields: &mut F) {
        fields.add_field_method_get("head", |lua, this| Ok(this.read(lua)?.selection.head));
        fields.add_field_method_get("mark", |lua, this| Ok(this.read(lua)?.selection.mark));
        fields.add_field_method_get("index", |lua, this| Ok(this.read(lua)?.index + 1));
        fields.add_field_method_get("primary", |lua, this| Ok(this.read(lua)?.primary));
    }

    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("region", |lua, this, ()| {
            let s = this.read(lua)?.selection;
            let region = s.mark.map(|mark| (mark.min(s.head), mark.max(s.head)));
            Ok(region.map_or_else(MultiValue::new, |(a, b)| {
                MultiValue::from_iter([mlua::Value::Integer(int(a)), mlua::Value::Integer(int(b))])
            }))
        });
        methods.add_method("insert", |lua, this, text: mlua::LuaString| {
            let text = text.to_str()?;
            this.edit(lua, None, |s, _| s.insert(&text))
        });
        methods.add_method("delete", |lua, this, (a, b): (LuaPos, LuaPos)| {
            this.edit(lua, Some((a, b)), |s, r| {
                s.delete(r).map(|removed| removed.to_string())
            })
        });
        methods.add_method(
            "replace",
            |lua, this, (a, b, text): (LuaPos, LuaPos, mlua::LuaString)| {
                let text = text.to_str()?;
                this.edit(lua, Some((a, b)), |s, r| s.replace(r, &text))
            },
        );
        methods.add_method("move", |lua, this, at: LuaPos| {
            this.move_to(lua, Some(at), |s, p| s.set_head(p))
        });
        methods.add_method("set_mark", |lua, this, at: Option<LuaPos>| match at {
            Some(at) => this.move_to(lua, Some(at), |s, p| s.set_mark(Some(p))),
            None => this.move_to(lua, None, |s, _| s.set_mark(None)),
        });
    }
}

fn int(p: Pos) -> i64 {
    i64::try_from(p).unwrap_or(i64::MAX)
}

impl Sel {
    fn read(self, lua: &Lua) -> mlua::Result<ScriptSel> {
        self.live(lua)?;
        api::update(lua, |cx, _| script_selection(cx))?.ok_or_else(|| ended(lua))
    }

    fn edit<R>(
        self,
        lua: &Lua,
        range: Option<(LuaPos, LuaPos)>,
        f: impl FnOnce(&mut SelCx<'_, '_>, Range<Pos>) -> Result<R, EditError>,
    ) -> mlua::Result<R> {
        self.live(lua)?;
        let done = api::update(lua, |cx, _| {
            with_script_selection(cx, |s| {
                let b = s.buffer();
                let r = match range {
                    Some((a, z)) => {
                        let ed = s.cx().editor();
                        a.resolve(ed, b)?..z.resolve(ed, b)?
                    }
                    None => 0..0,
                };
                Some(f(s, r))
            })
            .flatten()
        })?;
        match done {
            Some(Ok(r)) => Ok(r),
            Some(Err(err)) => Err(error::raise(lua, ned_base::Kinded::kind(&err), err)),
            None => Err(ended(lua)),
        }
    }

    fn move_to(
        self,
        lua: &Lua,
        at: Option<LuaPos>,
        f: impl FnOnce(&mut SelCx<'_, '_>, Pos),
    ) -> mlua::Result<()> {
        self.live(lua)?;
        let moved = api::update(lua, |cx, _| {
            with_script_selection(cx, |s| {
                let b = s.buffer();
                let p = match at {
                    Some(at) => {
                        let ed = s.cx().editor();
                        let p = at.resolve(ed, b)?;
                        if !on_boundary(ed, b, p) {
                            return Some(false);
                        }
                        p
                    }
                    None => 0,
                };
                f(s, p);
                Some(true)
            })
            .flatten()
        })?;
        match moved {
            Some(true) => Ok(()),
            Some(false) => Err(error::raise(
                lua,
                ErrorKind::InvalidArgument,
                "the position is outside the text or inside a character",
            )),
            None => Err(ended(lua)),
        }
    }
}

fn on_boundary(ed: &Editor, b: BufferId, p: Pos) -> bool {
    ed.buffers
        .get(b)
        .is_some_and(|buffer| buffer.text().get_slice(p..p).is_some())
}

fn ended(lua: &Lua) -> mlua::Error {
    error::raise(lua, ErrorKind::NotFound, "the selection's each body has ended")
}

#[derive(Clone, Debug)]
pub(crate) enum TextEdit<'t> {
    AtPoint(&'t str),
    Replace(Range<Pos>, &'t str),
    Delete(Range<Pos>),
}

/// Route buffer edits through the visited selection so the executor adjusts the others.
/// Outer `None` means no body visits `b`. Only deletions return text.
pub(crate) fn edit_visited(
    cx: &mut Cx<'_>,
    b: BufferId,
    edit: &TextEdit<'_>,
) -> Option<Result<Option<Arc<str>>, EditError>> {
    with_script_selection(cx, |s| {
        if s.buffer() != b {
            return None;
        }
        Some(match edit {
            TextEdit::AtPoint(text) => s.insert(text).map(|()| None),
            TextEdit::Replace(r, text) => s.replace(r.clone(), text).map(|()| None),
            TextEdit::Delete(r) => s.delete(r.clone()).map(Some),
        })
    })
    .flatten()
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    api::install_with(reg, "Sel", |vm| {
        vm.lua().set_app_data(Bodies::default());
        Ok(())
    })
}
