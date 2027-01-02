// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

use std::ops::Range;
use std::path::Path;

use ned_base::BufferId;
use ned_core::AsyncCx;
use ned_core::registry::{RegisterError, Registrar};
use ned_lua::LuaModule;
use ned_lua::api::buffer::Buffer;
use ned_lua::error::from_kinded;
use ned_lua::mlua::{self, AnyUserData, Lua, Table};
use ned_platform::fs::{FileType, mode_string};

use crate::buffer;

const STUBS: &str = r#"
fn ned.dir.open(dir: string): ned.Buffer -- Lists directory `dir` (relative to the current buffer's directory, `~` for the home directory) in the selected window (its dir buffer, made if needed) and returns the buffer.
fn ned.dir.marked(buf?: ned.Buffer): string[] -- The paths of the visible entries marked `*` in a dir buffer (the current one by default), in listing order.
afn ned.dir.refresh(buf?: ned.Buffer) -- Lists the directory of a dir buffer (the current one by default) again; returns once the buffer shows it.
fn ned.dir.entries(buf: ned.Buffer, first: integer, last: integer): ned.ListingEntry[] -- The files a dir buffer lists on lines `first` to `last` (from 1, as `ned.decor.provider`'s `on_visible` gives them), in listing order.
fn ned.dir.entry_at(buf: ned.Buffer, pos: integer): ned.ListingEntry? -- The file whose line holds byte `pos` (from 0) of a dir buffer, if any.
class ned.ListingEntry -- A file of a listing. `cols` holds the byte ranges of its columns as `{s, e}` (from the line's start, `e` excluded): `from = entry.start + cols.name[1]` and `to = entry.start + cols.name[2]` cover its name in a decoration. `mode`, `size` and `date` are missing while the details are hidden (`dir.details_toggle`), `target` for a file that is no link.
field ned.ListingEntry.line: integer -- Its line, from 1.
field ned.ListingEntry.start: integer -- The byte position where its line starts (from 0).
field ned.ListingEntry.name: string -- Its name as shown (a path relative to the listing in a file list).
field ned.ListingEntry.path: string -- Its absolute path.
field ned.ListingEntry.kind: "dir"|"file"|"symlink"|"other" -- What it is (a link itself, not its target).
field ned.ListingEntry.ext?: string -- Its name's extension, without the dot.
field ned.ListingEntry.mode: string -- Its mode as `ls -l` shows it (`-rw-r--r--`).
field ned.ListingEntry.size: integer -- Its size in bytes.
field ned.ListingEntry.mtime?: integer -- Its last modification, in seconds since 1970-01-01 UTC; nil when unknown.
field ned.ListingEntry.executable: boolean -- Whether it is a file someone may run.
field ned.ListingEntry.target?: string -- A symbolic link's target.
field ned.ListingEntry.marked: boolean -- Whether it is marked `*`.
field ned.ListingEntry.mark?: string -- Its mark (`*`, `D`, …), if any.
field ned.ListingEntry.cols: {mode?: integer[], size?: integer[], date?: integer[], name: integer[], target?: integer[]} -- Its columns' byte ranges in the line.
"#;

struct DirModule;

impl LuaModule for DirModule {
    fn name(&self) -> &'static str {
        "dir"
    }

    fn build(&self, lua: &Lua, table: &Table) -> mlua::Result<()> {
        table.set("open", lua.create_function(open)?)?;
        table.set("marked", lua.create_function(marked)?)?;
        table.set("refresh", lua.create_async_function(refresh)?)?;
        table.set("entries", lua.create_function(entries)?)?;
        table.set("entry_at", lua.create_function(entry_at)?)
    }

    fn stubs(&self) -> &'static str {
        STUBS
    }
}

fn door(lua: &Lua) -> mlua::Result<AsyncCx> {
    ned_lua::module::core(lua)
}

fn listing_of(core: &AsyncCx, buf: Option<AnyUserData>) -> mlua::Result<BufferId> {
    let id = match buf {
        Some(buf) => buf.borrow::<Buffer>()?.id(),
        None => core
            .read(|r| {
                let ed = r.editor();
                ned_core::list::target::selected_window(ed).and_then(|v| ed.views.get(v).map(|v| v.buffer))
            })
            .map_err(from_kinded)?
            .ok_or_else(|| mlua::Error::runtime("no current buffer"))?,
    };
    let is_listing = core
        .read(|r| buffer::state(r.editor(), id).is_some())
        .map_err(from_kinded)?;
    if !is_listing {
        return Err(from_kinded(buffer::not_listing()));
    }
    Ok(id)
}

fn open(lua: &Lua, dir: String) -> mlua::Result<Buffer> {
    door(lua)?
        .update(|cx| {
            let ed = cx.editor();
            let here = ned_core::list::target::selected_window(ed)
                .and_then(|v| ed.views.get(v))
                .and_then(|v| ed.buffers.get(v.buffer))
                .map(|b| b.dir.clone())
                .unwrap_or_default();
            buffer::open_dir(cx, &buffer::expand(&here, &dir))
        })
        .map_err(from_kinded)?
        .map(Buffer::new)
        .map_err(from_kinded)
}

fn marked(lua: &Lua, buf: Option<AnyUserData>) -> mlua::Result<Vec<String>> {
    let core = door(lua)?;
    let id = listing_of(&core, buf)?;
    core.read(|r| {
        buffer::marked(r.editor(), id)
            .iter()
            .map(|p| ned_platform::path::shown(p).into_owned())
            .collect()
    })
    .map_err(from_kinded)
}

async fn refresh(lua: Lua, buf: Option<AnyUserData>) -> mlua::Result<()> {
    let core = door(&lua)?;
    let id = listing_of(&core, buf)?;
    buffer::refresh(&core, id).await.map_err(from_kinded)
}

fn entries(lua: &Lua, (buf, first, last): (AnyUserData, u32, u32)) -> mlua::Result<Vec<Table>> {
    let core = door(lua)?;
    let id = listing_of(&core, Some(buf))?;
    let found = core
        .read(|r| buffer::entries_on(r.editor(), id, first, last))
        .map_err(from_kinded)?;
    found.iter().map(|e| entry_table(lua, e)).collect()
}

fn entry_at(lua: &Lua, (buf, pos): (AnyUserData, usize)) -> mlua::Result<Option<Table>> {
    let core = door(lua)?;
    let id = listing_of(&core, Some(buf))?;
    let found = core
        .read(|r| buffer::entry_line_at(r.editor(), id, pos))
        .map_err(from_kinded)?;
    found.as_ref().map(|e| entry_table(lua, e)).transpose()
}

fn entry_table(lua: &Lua, e: &buffer::EntryLine) -> mlua::Result<Table> {
    let entry = &e.tag.entry;
    let ls = &entry.ls;
    let t = lua.create_table()?;
    t.set("line", e.line)?;
    t.set("start", e.start)?;
    t.set("name", ls.name.as_str())?;
    t.set("path", ned_platform::path::shown(&entry.path).as_ref())?;
    let kind = match ls.kind {
        FileType::Dir => "dir",
        FileType::Regular => "file",
        FileType::Symlink => "symlink",
        _ => "other",
    };
    t.set("kind", kind)?;
    let ext = Path::new(&ls.name)
        .extension()
        .map(|x| x.to_string_lossy().into_owned());
    t.set("ext", ext)?;
    t.set("mode", mode_string(ls.kind, ls.mode))?;
    t.set("size", ls.size)?;
    t.set("mtime", ls.mtime.map(|t| t.secs))?;
    t.set("executable", ls.kind == FileType::Regular && ls.mode & 0o111 != 0)?;
    t.set("target", ls.link.as_deref())?;
    t.set("marked", e.mark == Some('*'))?;
    t.set("mark", e.mark.map(String::from))?;
    let cols = lua.create_table()?;
    let range = |r: &Range<usize>| [r.start, r.end];
    if let Some(mode) = &e.tag.mode {
        // The displayed mode includes the type and either Unix permissions or Windows attributes.
        cols.set("mode", range(mode))?;
    }
    if let Some(size) = &e.tag.size {
        cols.set("size", range(size))?;
    }
    if let Some(date) = &e.tag.date {
        cols.set("date", range(date))?;
    }
    cols.set("name", range(&e.tag.name))?;
    if let Some(link) = &e.tag.link {
        cols.set("target", range(link))?;
    }
    t.set("cols", cols)?;
    Ok(t)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    ned_lua::module::register(reg, DirModule)
}
