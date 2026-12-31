// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The fresh-tree barrier can skip a parse predicted to take too long. Check the returned
//! freshness flag before relying on the tree.

use std::future::Future;
use std::sync::Arc;

use mlua::{Lua, Table};
use ned_base::{BufferId, ErrorKind};
use ned_core::command::CmdError;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::syntax::barrier::{self, BarrierStats, await_fresh};
use ned_core::syntax::decorator;
use ned_core::syntax::fontify::{self, FontifyStats};
use ned_core::syntax::matching::{MatchObjects, ShowParen};
#[cfg(feature = "test-hooks")]
use ned_core::syntax::sched::{self, HoldFlags};
use ned_core::syntax::state::{self, Blocked};

use super::view::buffer_of;
use crate::embed;
use crate::error;

const MATCH_OBJECTS: &str = "ned/lang/match_objects.lua";

fn raise(err: &CmdError) -> mlua::Error {
    match err {
        CmdError::Cancelled | CmdError::Quit => error::cancelled(),
        other => error::command_failed(other),
    }
}

fn target(lua: &Lua, buf: &mlua::Value) -> mlua::Result<BufferId> {
    let core = super::core(lua)?;
    buffer_of(lua, buf)?
        .or_else(|| super::buffer::focused(&core))
        .ok_or_else(|| error::raise(lua, ErrorKind::NotFound, "no buffer"))
}

fn fresh(lua: Lua, buf: mlua::Value) -> impl Future<Output = mlua::Result<(u64, bool)>> {
    let ready = target(&lua, &buf).and_then(|b| Ok((b, super::core(&lua)?)));
    async move {
        let (b, core) = ready?;
        let version = await_fresh(&core, b).await.map_err(|err| raise(&err))?;
        let fresh = core
            .read(|r| state::state(r.editor(), b).is_some_and(|s| s.is_fresh(version)))
            .map_err(|err| super::reentrant(&lua, err))?;
        Ok((version.0, fresh))
    }
}

fn tree_at(lua: &Lua, (buf, pos): (mlua::Value, usize)) -> mlua::Result<Option<Table>> {
    let b = target(lua, &buf)?;
    let node = super::update(lua, |cx, _| {
        let tree = state::state(cx.editor(), b)?.tree()?;
        let node = tree.root().descendant_for_byte_range(pos, pos)?;
        Some((
            node.kind().to_owned(),
            node.start_byte(),
            node.end_byte(),
            node.is_named(),
            node.parent().map(|p| p.kind().to_owned()),
        ))
    })?;
    let Some((kind, start, end, named, parent)) = node else {
        return Ok(None);
    };
    let table = lua.create_table()?;
    table.set("type", kind)?;
    table.set("start", start)?;
    table.set("end", end)?;
    table.set("named", named)?;
    table.set("parent", parent)?;
    Ok(Some(table))
}

fn state_of(lua: &Lua, buf: mlua::Value) -> mlua::Result<Option<Table>> {
    let b = target(lua, &buf)?;
    let seen = super::update(lua, |cx, _| {
        let ed = cx.editor();
        let s = state::state(ed, b)?;
        let blocked = s.blocked().map(|blocked| match blocked {
            Blocked::NoGrammar => "no grammar".to_owned(),
            Blocked::TooLarge => "too large".to_owned(),
            Blocked::Failed(why) => why.to_string(),
        });
        Some((
            s.def().name.to_string(),
            s.version().map(|v| v.0),
            s.parsing(),
            blocked,
        ))
    })?;
    let Some((language, version, parsing, blocked)) = seen else {
        return Ok(None);
    };
    let table = lua.create_table()?;
    table.set("language", language)?;
    table.set("version", version)?;
    table.set("parsing", parsing)?;
    table.set("blocked", blocked)?;
    Ok(Some(table))
}

fn tags(lua: Lua, buf: mlua::Value) -> impl Future<Output = mlua::Result<Vec<Table>>> {
    let ready = target(&lua, &buf).and_then(|b| Ok((b, super::core(&lua)?)));
    async move {
        let (b, core) = ready?;
        let found = state::tags(&core, b).await.map_err(|err| raise(&err))?;
        found
            .iter()
            .map(|tag| {
                let table = lua.create_table()?;
                table.set("name", &*tag.name)?;
                table.set("kind", &*tag.kind)?;
                table.set("start", tag.range.start)?;
                table.set("end", tag.range.end)?;
                table.set("name_start", tag.name_range.start)?;
                table.set("name_end", tag.name_range.end)?;
                table.set("path", tag.path.iter().map(|p| p.to_string()).collect::<Vec<_>>())?;
                Ok(table)
            })
            .collect()
    }
}

fn stats(lua: &Lua, (): ()) -> mlua::Result<Table> {
    let (counters, fontify) = super::update(lua, |cx, _| {
        (barrier::stats(cx.editor()), fontify::stats(cx.editor()))
    })?;
    let table = barrier_table(lua, &counters)?;
    fontify_counters(&table, &fontify)?;
    Ok(table)
}

fn fontify_counters(table: &Table, c: &FontifyStats) -> mlua::Result<()> {
    for (name, value) in [
        ("checkpoint_builds", c.builds),
        ("checkpoint_builds_landed", c.builds_landed),
        ("checkpoint_bytes", c.checkpoint_bytes),
        ("checkpoints_kept", c.checkpoints_kept),
        ("checkpoints_dropped", c.checkpoints_dropped),
        ("chunk_requests", c.chunk_requests),
        ("chunk_window_bytes", c.chunk_window_bytes),
        ("chunks_landed", c.chunks_landed),
        ("chunks_rejected", c.chunks_rejected),
        ("chunks_cancelled", c.chunks_cancelled),
        ("chunks_stopped", c.chunks_stopped),
        ("full_jobs", c.full_jobs),
        ("full_landed", c.full_landed),
        ("full_incremental", c.full_incremental),
        ("synthetic", c.synthetic),
    ] {
        table.set(name, value)?;
    }
    Ok(())
}

/// Scenarios hold results to inspect frames before they land. `hold{}` releases all.
#[cfg(feature = "test-hooks")]
fn hold(lua: &Lua, flags: Table) -> mlua::Result<()> {
    let flag = |name: &str| flags.get::<Option<bool>>(name).map(Option::unwrap_or_default);
    let flags = HoldFlags {
        full: flag("full")?,
        chunks: flag("chunks")?,
        checkpoints: flag("checkpoints")?,
    };
    super::update(lua, |cx, _| sched::hold(cx, flags))
}

#[cfg(feature = "test-hooks")]
fn views_settled(lua: &Lua, buf: mlua::Value) -> mlua::Result<bool> {
    let b = target(lua, &buf)?;
    super::update(lua, |cx, _| {
        let now = cx.services().clock.now();
        ned_core::syntax::chunks::views_settled(cx.editor(), b, now)
    })
}

pub(crate) fn barrier_table(lua: &Lua, counters: &BarrierStats) -> mlua::Result<Table> {
    let table = lua.create_table()?;
    table.set("calls", counters.calls)?;
    table.set("fresh", counters.fresh)?;
    table.set("waited", counters.waited)?;
    table.set("timeouts", counters.timeouts)?;
    table.set("skipped", counters.skipped)?;
    table.set("wait_us", counters.wait_us)?;
    Ok(table)
}

fn highlights(lua: &Lua, (buf, from, to): (mlua::Value, usize, usize)) -> mlua::Result<Vec<Table>> {
    let b = target(lua, &buf)?;
    let spans = super::update(lua, |cx, _| decorator::highlights(cx.editor(), b, from..to))?;
    spans
        .into_iter()
        .map(|(range, face)| {
            let table = lua.create_table()?;
            table.set("start", range.start)?;
            table.set("end", range.end)?;
            table.set("face", face)?;
            Ok(table)
        })
        .collect()
}

fn show_paren(lua: &Lua, buf: mlua::Value) -> mlua::Result<Option<Table>> {
    let b = target(lua, &buf)?;
    let shown = super::update(lua, |cx, _| {
        cx.editor().buffers.get(b)?.ext.get::<ShowParen>().cloned()
    })?;
    let Some(shown) = shown else {
        return Ok(None);
    };
    let table = lua.create_table()?;
    table.set("pos", shown.pos)?;
    table.set("scanned", shown.scanned)?;
    if let Some(found) = &shown.found {
        table.set("here", vec![found.here.start, found.here.end])?;
        table.set("there", found.there.as_ref().map(|t| vec![t.start, t.end]))?;
    }
    Ok(Some(table))
}

/// Omitted fields keep the built-in match objects.
pub fn objects_from(table: &Table) -> mlua::Result<MatchObjects> {
    let builtin = MatchObjects::builtin();
    let names = |value: Option<Vec<String>>, default: &[Arc<str>]| -> Vec<Arc<str>> {
        value.map_or_else(
            || default.to_vec(),
            |names| names.into_iter().map(Arc::from).collect(),
        )
    };
    let by_object =
        |key: &str, default: &[(char, Vec<Arc<str>>)]| -> mlua::Result<Vec<(char, Vec<Arc<str>>)>> {
            let Some(objects) = table.get::<Option<Table>>(key)? else {
                return Ok(default.to_vec());
            };
            let mut entries = Vec::new();
            for pair in objects.pairs::<String, Vec<String>>() {
                let (object, types) = pair?;
                let c = object.parse::<char>().map_err(|_| {
                    mlua::Error::runtime(format!("{key}: object {object:?} must be one character"))
                })?;
                if entries.iter().any(|(name, _)| *name == c) {
                    return Err(mlua::Error::runtime(format!(
                        "{key}: duplicate object {object:?}"
                    )));
                }
                entries.push((c, types.into_iter().map(Arc::from).collect()));
            }
            entries.sort_by_key(|(c, _)| *c);
            Ok(entries)
        };
    let text = |key: &str, default: &Arc<str>| -> mlua::Result<Arc<str>> {
        Ok(table
            .get::<Option<String>>(key)?
            .map_or_else(|| Arc::clone(default), Arc::from))
    };
    Ok(MatchObjects {
        types: by_object("types", &builtin.types)?,
        lists: by_object("lists", &builtin.lists)?,
        body_field: text("body_field", &builtin.body_field)?,
        decorated: names(table.get("decorated")?, &builtin.decorated),
        attributes: names(table.get("attributes")?, &builtin.attributes),
        test_comments: names(table.get("test_comments")?, &builtin.test_comments),
        test_name: text("test_name", &builtin.test_name)?,
        go_test_name: text("go_test_name", &builtin.go_test_name)?,
        test_attribute: text("test_attribute", &builtin.test_attribute)?,
        start_tags: names(table.get("start_tags")?, &builtin.start_tags),
        end_tag: text("end_tag", &builtin.end_tag)?,
        type_declaration: text("type_declaration", &builtin.type_declaration)?,
        entry_pair: text("entry_pair", &builtin.entry_pair)?,
        no_parser: names(table.get("no_parser")?, &builtin.no_parser),
        layer_hosts: names(table.get("layer_hosts")?, &builtin.layer_hosts),
    })
}

fn objects_to(lua: &Lua, objects: &MatchObjects) -> mlua::Result<Table> {
    let table = lua.create_table()?;
    let strings = |items: &[Arc<str>]| items.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    for (key, entries) in [("types", &objects.types), ("lists", &objects.lists)] {
        let by_object = lua.create_table()?;
        for (object, types) in entries {
            by_object.set(object.to_string(), strings(types))?;
        }
        table.set(key, by_object)?;
    }
    table.set("body_field", &*objects.body_field)?;
    table.set("decorated", strings(&objects.decorated))?;
    table.set("attributes", strings(&objects.attributes))?;
    table.set("test_comments", strings(&objects.test_comments))?;
    table.set("test_name", &*objects.test_name)?;
    table.set("go_test_name", &*objects.go_test_name)?;
    table.set("test_attribute", &*objects.test_attribute)?;
    table.set("start_tags", strings(&objects.start_tags))?;
    table.set("end_tag", &*objects.end_tag)?;
    table.set("type_declaration", &*objects.type_declaration)?;
    table.set("entry_pair", &*objects.entry_pair)?;
    table.set("no_parser", strings(&objects.no_parser))?;
    table.set("layer_hosts", strings(&objects.layer_hosts))?;
    Ok(table)
}

fn match_objects(lua: &Lua, tables: Option<Table>) -> mlua::Result<Table> {
    if let Some(tables) = tables {
        let objects = objects_from(&tables)?;
        super::update(lua, |cx, shared| {
            let ed = cx.editor();
            let (unit, class) = shared.units.owner(ed);
            Registrar::new(ed, unit, class).extension(Arc::new(objects));
        })?;
        return Ok(tables);
    }
    let objects = super::update(lua, |cx, _| {
        ned_core::syntax::matching::match_objects(cx.editor())
    })?;
    objects_to(lua, &objects)
}

fn runtime_objects(lua: &Lua) -> mlua::Result<MatchObjects> {
    let table: Table = embed::load(lua, MATCH_OBJECTS, &format!("@{MATCH_OBJECTS}"))
        .ok_or_else(|| mlua::Error::runtime(format!("{MATCH_OBJECTS} is not embedded")))??
        .call(())?;
    objects_from(&table)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let mut objects = None;
    super::install_with(reg, "syntax", |vm| {
        let lua = vm.lua();
        let ns = vm.namespace("syntax")?;
        ns.set("fresh", lua.create_async_function(fresh)?)?;
        ns.set("tree_at", lua.create_function(tree_at)?)?;
        ns.set("state", lua.create_function(state_of)?)?;
        ns.set("tags", lua.create_async_function(tags)?)?;
        ns.set("stats", lua.create_function(stats)?)?;
        ns.set("show_paren", lua.create_function(show_paren)?)?;
        ns.set("highlights", lua.create_function(highlights)?)?;
        #[cfg(feature = "test-hooks")]
        ns.set("hold", lua.create_function(hold)?)?;
        #[cfg(feature = "test-hooks")]
        ns.set("views_settled", lua.create_function(views_settled)?)?;
        ns.set("match_objects", lua.create_function(match_objects)?)?;
        objects = Some(runtime_objects(lua)?);
        Ok(())
    })?;
    if let Some(objects) = objects {
        reg.extension(Arc::new(objects));
    }
    Ok(())
}

pub const STUBS: &str = r#"
afn ned.syntax.fresh(buf?: ned.Buffer): integer, boolean -- Wait at the fresh-tree barrier; the buffer's version and whether its tree is of it.
fn ned.syntax.tree_at(buf: ned.Buffer|nil, pos: integer): table|nil -- The smallest node of the last tree at a byte position: type, start, end, named, parent.
fn ned.syntax.state(buf?: ned.Buffer): table|nil -- The syntax state: language, version (of the tree), parsing, blocked.
afn ned.syntax.tags(buf?: ned.Buffer): table[] -- The definitions of the current version: name, kind, start, end, name_start, name_end, path.
fn ned.syntax.stats(): table -- The fresh-tree barrier's counters (calls, fresh, waited, timeouts, skipped, wait_us) and the chunk trees' and fontification checkpoints' (chunk_requests, chunks_landed, chunks_rejected, chunks_cancelled, chunks_stopped, chunk_window_bytes, checkpoint_builds, checkpoint_builds_landed, checkpoint_bytes, checkpoints_kept, checkpoints_dropped, full_jobs, full_landed, full_incremental, synthetic).
fn ned.syntax.show_paren(buf?: ned.Buffer): table|nil -- The last delimiter match (`pos`, `here`, `there`, `scanned`).
fn ned.syntax.highlights(buf: ned.Buffer|nil, from: integer, to: integer): table[] -- The faces the syntax decorator paints over from..to (chunk trees, the whole-file tree and the syntax table): start, end, face.
fn ned.syntax.match_objects(tables?: table): table -- The match tree objects' node tables, or install new ones.
"#;
