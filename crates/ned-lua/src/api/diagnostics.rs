// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Feature modules install flat namespaces, so `ned.lsp` builds this nested table
//! and includes its LuaLS stubs.

use std::sync::Arc;

use mlua::{Lua, Table, UserDataRef};
use ned_base::{BufferId, ColumnUnit, ErrorKind};
use ned_core::diagnostics::{
    self, CheckerDef, CheckerDir, CheckerInput, DiagSource, DiagTags, Diagnostic, Severity,
};

use super::buffer::Buffer;
use crate::convert::LuaPos;
use crate::error::{self, invalid};
use crate::module;

pub const STUBS: &str = r#"
fn ned.lsp.diagnostics.set(buf: ned.Buffer, source: string, list: {start: integer|table, end?: integer|table, severity?: "error"|"warning"|"info"|"hint", message: string, code?: string}[]) -- Replaces what `source` reports for `buf`; an empty list clears it.
fn ned.lsp.diagnostics.get(buf: ned.Buffer): {start: integer, end: integer, line: integer, col: integer, severity: string, message: string, source: string, code?: string}[] -- Every source's diagnostics of `buf`, in position order.
fn ned.lsp.diagnostics.checker(spec: {name: string, languages: string[], command: string[], input?: "stdin"|"file", dir?: "file"|"root", problem_exits?: integer[]}) -- Defines a command checker; `{file}` in `command` stands for the buffer's file. `problem_exits` lists the exit codes with which it reports the problems it found (any, without it); another code fails the check.
"#;

const ITEM_KEYS: [&str; 5] = ["start", "end", "severity", "message", "code"];

const CHECKER_KEYS: [&str; 6] = ["name", "languages", "command", "input", "dir", "problem_exits"];

pub fn build(lua: &Lua, table: &Table) -> mlua::Result<()> {
    table.set("set", lua.create_function(set)?)?;
    table.set("get", lua.create_function(get)?)?;
    table.set("checker", lua.create_function(checker)?)
}

fn check_keys(lua: &Lua, table: &Table, known: &[&str], what: &str) -> mlua::Result<()> {
    for pair in table.pairs::<mlua::Value, mlua::Value>() {
        let (key, _) = pair?;
        let named = key.as_string().map(|s| s.to_string_lossy());
        if !named.as_deref().is_some_and(|k| known.contains(&k)) {
            return Err(invalid(lua, format!("{what}: unknown key {key:?}")));
        }
    }
    Ok(())
}

struct Item {
    start: LuaPos,
    end: Option<LuaPos>,
    severity: Severity,
    message: String,
    code: Option<String>,
}

fn item(lua: &Lua, table: &Table) -> mlua::Result<Item> {
    check_keys(lua, table, &ITEM_KEYS, "a diagnostic")?;
    let start: LuaPos = table
        .get::<Option<LuaPos>>("start")?
        .ok_or_else(|| invalid(lua, "a diagnostic needs `start`"))?;
    let severity = match table.get::<Option<String>>("severity")? {
        Some(name) => Severity::named(&name).ok_or_else(|| {
            invalid(
                lua,
                format!("unknown severity `{name}` (error, warning, info, hint)"),
            )
        })?,
        None => Severity::Error,
    };
    let message: String = table
        .get::<Option<String>>("message")?
        .ok_or_else(|| invalid(lua, "a diagnostic needs `message`"))?;
    Ok(Item {
        start,
        end: table.get("end")?,
        severity,
        message,
        code: table.get("code")?,
    })
}

fn set(lua: &Lua, (buf, source, list): (UserDataRef<Buffer>, String, Vec<Table>)) -> mlua::Result<()> {
    let items = list
        .iter()
        .map(|table| item(lua, table))
        .collect::<mlua::Result<Vec<Item>>>()?;
    let b = buf.id();
    let source: Arc<str> = Arc::from(source);
    let stored = super::update(lua, move |cx, _| {
        let ed = cx.editor();
        let len = ed.buffers.get(b)?.text().len();
        let mut set: Vec<Diagnostic> = items
            .into_iter()
            .filter_map(|item| {
                let start = item.start.resolve(ed, b)?.min(len);
                let end = match item.end {
                    Some(end) => end.resolve(ed, b)?.min(len).max(start),
                    None => start,
                };
                Some(Diagnostic {
                    code: item.code.as_deref().map(Arc::from),
                    tags: DiagTags::empty(),
                    ..Diagnostic::new(start..end, item.severity, &item.message, &source)
                })
            })
            .collect();
        set.sort_by_key(|d| (d.range.start, d.range.end));
        Some(diagnostics::map::publish(
            cx,
            b,
            DiagSource::Checker(source),
            None,
            set,
        ))
    })?;
    match stored {
        Some(_) => Ok(()),
        None => Err(error::raise(lua, ErrorKind::NotFound, "the buffer was killed")),
    }
}

fn diagnostic_table(lua: &Lua, text: &ned_text::Text, d: &Diagnostic) -> mlua::Result<Table> {
    let table = lua.create_table_with_capacity(0, 8)?;
    let (line, col) = text.to_line_col(d.range.start, ColumnUnit::Char);
    table.raw_set("start", d.range.start)?;
    table.raw_set("end", d.range.end)?;
    table.raw_set("line", line + 1)?;
    table.raw_set("col", col)?;
    table.raw_set("severity", d.severity.name())?;
    table.raw_set("message", &*d.message)?;
    table.raw_set("source", &*d.source)?;
    if let Some(code) = &d.code {
        table.raw_set("code", &**code)?;
    }
    Ok(table)
}

fn get(lua: &Lua, buf: UserDataRef<Buffer>) -> mlua::Result<Vec<Table>> {
    let b: BufferId = buf.id();
    let found = module::core(lua)?
        .read(|r| {
            let ed = r.editor();
            let text = ed.buffers.get(b)?.text().clone();
            Some((text, ed.diagnostics.snapshot()))
        })
        .map_err(|err| super::reentrant(lua, err))?;
    let (text, snapshot) =
        found.ok_or_else(|| error::raise(lua, ErrorKind::NotFound, "the buffer was killed"))?;
    snapshot
        .of(b)
        .iter()
        .map(|d| diagnostic_table(lua, &text, d))
        .collect()
}

/// Without `problem_exits`, any nonzero exit can accompany diagnostics.
fn checker(lua: &Lua, spec: Table) -> mlua::Result<()> {
    check_keys(lua, &spec, &CHECKER_KEYS, "diagnostics.checker")?;
    let name: String = spec
        .get::<Option<String>>("name")?
        .ok_or_else(|| invalid(lua, "diagnostics.checker needs `name`"))?;
    let languages: Vec<String> = spec
        .get::<Option<Vec<String>>>("languages")?
        .filter(|l| !l.is_empty())
        .ok_or_else(|| invalid(lua, "diagnostics.checker needs `languages`"))?;
    let command: Vec<String> = spec.get::<Option<Vec<String>>>("command")?.unwrap_or_default();
    let (program, args) = command
        .split_first()
        .ok_or_else(|| invalid(lua, "diagnostics.checker needs a `command`"))?;
    let input = match spec.get::<Option<String>>("input")?.as_deref() {
        None | Some("stdin") => CheckerInput::Stdin,
        Some("file") => CheckerInput::File,
        Some(other) => return Err(invalid(lua, format!("unknown input `{other}` (stdin, file)"))),
    };
    let dir = match spec.get::<Option<String>>("dir")?.as_deref() {
        None | Some("file") => CheckerDir::File,
        Some("root") => CheckerDir::Root,
        Some(other) => return Err(invalid(lua, format!("unknown dir `{other}` (file, root)"))),
    };
    let def = CheckerDef {
        name: Arc::from(name),
        languages: languages.iter().map(|l| Arc::from(l.as_str())).collect(),
        program: Arc::from(program.as_str()),
        args: args.iter().map(|a| Arc::from(a.as_str())).collect(),
        input,
        dir,
        problem_exits: spec.get::<Option<Vec<i32>>>("problem_exits")?.map(Arc::from),
        owner: Default::default(),
    };
    module::registrar(lua, |reg| diagnostics::define_checker(reg, def))
}
