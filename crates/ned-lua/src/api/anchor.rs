// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Lua may only read editor-owned anchors. For Lua-owned anchors, `__gc` and `__close`
//! queue releases so neither needs to borrow the editor.

use std::cell::RefCell;

use mlua::{Lua, MetaMethod, UserData, UserDataFields, UserDataMethods};
use ned_base::{AnchorId, BufferId, ErrorKind, Pos, WireId};
use ned_core::cx::Cx;
use ned_core::registry::{RegisterError, Registrar};
use ned_text::Gravity;

use super::buffer::Buffer;
use crate::convert::LuaPos;
use crate::error;

#[derive(Debug)]
pub struct Anchor {
    buffer: BufferId,
    id: AnchorId,
    /// What keeps an owned anchor alive; `None` once released, and always for a borrowed one.
    hold: RefCell<Option<ned_text::Anchor>>,
    owned: bool,
}

impl Anchor {
    pub(crate) fn owned(buffer: BufferId, anchor: ned_text::Anchor) -> Self {
        Anchor {
            buffer,
            id: anchor.id(),
            hold: RefCell::new(Some(anchor)),
            owned: true,
        }
    }

    pub(crate) fn borrowed(buffer: BufferId, id: AnchorId) -> Self {
        Anchor {
            buffer,
            id,
            hold: RefCell::new(None),
            owned: false,
        }
    }

    pub fn buffer(&self) -> BufferId {
        self.buffer
    }

    pub fn id(&self) -> AnchorId {
        self.id
    }

    fn released(&self) -> bool {
        self.owned && self.hold.borrow().is_none()
    }

    fn release(&self) {
        drop(self.hold.borrow_mut().take());
    }
}

impl UserData for Anchor {
    fn add_fields<F: UserDataFields<Self>>(fields: &mut F) {
        fields.add_field_method_get("pos", position);
        fields.add_field_method_get("buffer", |_, this| Ok(Buffer::new(this.buffer)));
        fields.add_field_method_get("id", |_, this| Ok(this.id.to_wire()));
    }

    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("set", set);
        methods.add_method("remove", |lua, this, ()| {
            owned(lua, this).map(|()| this.release())
        });
        methods.add_meta_method("__close", |_, this, _: mlua::MultiValue| {
            this.release();
            Ok(())
        });
        methods.add_meta_method(MetaMethod::Eq, |_, this, other: mlua::Value| {
            Ok(matches!(other, mlua::Value::UserData(ud)
                if ud.borrow::<Anchor>().is_ok_and(|a| a.buffer == this.buffer && a.id == this.id)))
        });
        methods.add_meta_method(MetaMethod::ToString, |_, this, ()| {
            Ok(format!("Anchor({})", this.id.to_wire()))
        });
    }
}

/// Map pending edits first so `at` refers to the current text.
pub(crate) fn hold(cx: &mut Cx<'_>, b: BufferId, at: Pos, gravity: Gravity) -> Option<ned_text::Anchor> {
    let ed = cx.editor();
    ed.flush(b);
    let buffer = ed.buffers.get_mut(b)?;
    on_boundary(buffer.text(), at).then(|| buffer.derived().anchors.hold(at, gravity))
}

fn on_boundary(text: &ned_text::Text, at: Pos) -> bool {
    text.get_slice(at..at).is_some()
}

pub(crate) fn gravity(lua: &Lua, name: Option<&str>) -> mlua::Result<Gravity> {
    match name {
        None | Some("left") => Ok(Gravity::Left),
        Some("right") => Ok(Gravity::Right),
        Some(other) => Err(error::raise(
            lua,
            ErrorKind::InvalidArgument,
            format!("unknown gravity `{other}` (left, right)"),
        )),
    }
}

fn position(lua: &Lua, this: &Anchor) -> mlua::Result<Pos> {
    if this.released() {
        return Err(released(lua));
    }
    let (b, id) = (this.buffer, this.id);
    // A read, which flushes first: pure callbacks (a binding's `when`, a mode-line segment) may read.
    super::core(lua)?
        .read(|r| r.editor().buffers.get(b)?.anchors().pos(id))
        .map_err(|err| super::reentrant(lua, err))?
        .ok_or_else(|| gone(lua))
}

fn set(lua: &Lua, this: &Anchor, at: LuaPos) -> mlua::Result<()> {
    owned(lua, this)?;
    if this.released() {
        return Err(released(lua));
    }
    let (b, id) = (this.buffer, this.id);
    let moved = super::update(lua, |cx, _| {
        let ed = cx.editor();
        ed.flush(b);
        let at = at.resolve(ed, b)?;
        let buffer = ed.buffers.get_mut(b)?;
        let fits = on_boundary(buffer.text(), at);
        if fits {
            buffer.derived().anchors.set(id, at);
        }
        Some(fits)
    })?;
    match moved {
        Some(true) => Ok(()),
        Some(false) => Err(error::raise(
            lua,
            ErrorKind::InvalidArgument,
            "the position is outside the text or inside a character",
        )),
        None => Err(gone(lua)),
    }
}

fn owned(lua: &Lua, this: &Anchor) -> mlua::Result<()> {
    if this.owned {
        return Ok(());
    }
    Err(error::raise(
        lua,
        ErrorKind::InvalidArgument,
        "this anchor belongs to the editor; Lua can only read it",
    ))
}

fn released(lua: &Lua) -> mlua::Error {
    error::raise(lua, ErrorKind::NotFound, "the anchor was released")
}

fn gone(lua: &Lua) -> mlua::Error {
    error::raise(lua, ErrorKind::NotFound, "the anchor or its buffer is gone")
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
