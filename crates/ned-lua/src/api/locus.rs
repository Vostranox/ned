// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Showing a title again refreshes its list and keeps its mode.

use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;

use mlua::{Lua, Table};
use ned_base::{BufferId, ColumnUnit, ErrorKind, ViewId};
use ned_core::list::index::{FileRef, Item, ItemKind, LocPos, Target};
use ned_core::list::locus;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::section::SectionDoc;

use super::buffer::Buffer;
use super::list::{LuaData, create_in, kind_named, show_in};
use super::section::render_built_doc;
use crate::callable::Held;
use crate::error;
use crate::vm::Shared;

const LOCUS_KIND: &str = "locus";

fn selected(lua: &Lua) -> mlua::Result<Option<ViewId>> {
    super::core(lua)?
        .read(|r| ned_core::list::target::selected_window(r.editor()))
        .map_err(|err| super::reentrant(lua, err))
}

fn next(lua: Lua, n: Option<i64>) -> impl Future<Output = mlua::Result<()>> {
    let prepared = (|| {
        let task = super::calling_task(&lua)?;
        let view = selected(&lua)?.ok_or_else(|| error::raise(&lua, ErrorKind::NotFound, "no window"))?;
        Ok::<_, mlua::Error>((task.core, view))
    })();
    async move {
        let (core, view) = prepared?;
        locus::walk(&core, view, n.unwrap_or(1), false, true)
            .await
            .map_err(|err| error::raise_model(&lua, &err))
    }
}

fn find(lua: &Lua, (): ()) -> mlua::Result<Option<Buffer>> {
    let found = super::core(lua)?
        .read(|r| {
            let ed = r.editor();
            let current = ned_core::list::target::selected_window(ed)
                .and_then(|v| ed.views.get(v))
                .map(|v| v.buffer);
            locus::find_buffer(ed, current)
        })
        .map_err(|err| super::reentrant(lua, err))?;
    Ok(found.map(Buffer::new))
}

fn row(lua: &Lua, shared: &std::rc::Rc<Shared>, t: &Table) -> mlua::Result<(String, Item)> {
    let file: String = t.get("file")?;
    let line = t.get::<Option<u32>>("line")?.unwrap_or(1);
    let col = t.get::<Option<u32>>("col")?.unwrap_or(1);
    let text = t.get::<Option<String>>("text")?.unwrap_or_default();
    let kind = match t.get::<Option<String>>("severity")? {
        None => ItemKind::Match,
        Some(name) => kind_named(&name)
            .filter(|k| matches!(k, ItemKind::Message { .. }))
            .ok_or_else(|| {
                error::raise(
                    lua,
                    ErrorKind::InvalidArgument,
                    format!("unknown severity `{name}`"),
                )
            })?,
    };
    let mut item = Item::new(kind).with_target(Target::Location {
        file: FileRef::Path(PathBuf::from(&file)),
        at: LocPos::LineCol {
            line,
            col: col.saturating_sub(1),
            unit: ColumnUnit::Byte,
        },
        end: None,
    });
    let data = t.get::<mlua::Value>("data")?;
    if !data.is_nil() {
        item.payload = Some(Arc::new(LuaData {
            data: Some(shared.held.insert(Held::Value(data))),
            field: None,
        }));
    }
    Ok((format!("{file}:{line}:{col}: {text}"), item))
}

fn show(lua: &Lua, spec: Table) -> mlua::Result<Buffer> {
    let shared = Shared::of(lua)?;
    let title: String = spec.get("title")?;
    let mode = spec
        .get::<Option<String>>("mode")?
        .unwrap_or_else(|| "list".to_owned());
    let display = spec
        .get::<Option<String>>("display")?
        .unwrap_or_else(|| "popup".to_owned());
    let display = super::list::placement(lua, &display)?;
    let rows = spec
        .get::<Table>("items")?
        .sequence_values::<Table>()
        .map(|t| row(lua, &shared, &t?))
        .collect::<mlua::Result<Vec<_>>>()?;
    let doc = SectionDoc::build(|w| {
        for (text, item) in rows {
            w.item(&text, None, item);
        }
    });
    let made = super::update(lua, |cx, _| -> Result<BufferId, String> {
        match cx.editor().buffers.find(LOCUS_KIND, &title) {
            Some(buf) => Ok(buf),
            None => create_in(cx, &title, LOCUS_KIND, &mode, None, "", true),
        }
    })?;
    let buf = made.map_err(|message| error::raise(lua, ErrorKind::InvalidArgument, message))?;
    let core = super::core(lua)?;
    render_built_doc(&core, buf, doc).map_err(|err| error::raise_model(lua, &err))?;
    let shown = super::update(lua, |cx, _| {
        if let Some(b) = cx.editor().buffers.get_mut(buf) {
            b.items.set_locus(true);
        }
        show_in(cx, buf, display)
    })?;
    shown
        .map(|()| Buffer::new(buf))
        .map_err(|message| error::raise(lua, ErrorKind::InvalidArgument, message))
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    super::install_with(reg, "locus", |vm| {
        let locus = vm.namespace("locus")?;
        let lua = vm.lua();
        locus.set("next", lua.create_async_function(next)?)?;
        locus.set("find", lua.create_function(find)?)?;
        locus.set("show", lua.create_function(show)?)
    })
}

pub(crate) const STUBS: &str = r#"
afn ned.locus.next(n?: integer) -- Walks `n` locations of the list the locus service picks.
fn ned.locus.show(spec: {title: string, items: table[], mode?: string, display?: "here"|"other"|"popup"}): ned.Buffer -- Shows a locus list.
fn ned.locus.find(): ned.Buffer|nil -- The list a walk would use.
"#;
