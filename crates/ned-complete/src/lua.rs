// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Lua completion bindings. The newest picker definition whose load unit is open wins.

use std::ffi::OsString;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use ned_base::{ColumnUnit, ErrorKind, Kinded};
use ned_core::list::index::{FileRef, LocPos, Target};
use ned_core::prompt::Asker;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{AsyncCx, CmdError};
use ned_lua::LuaModule;
use ned_lua::error::ApiError;
use ned_lua::mlua::{self, AnyUserData, Lua, Table, UserData};

use crate::presenter::Layout;
use crate::session::{self, Choice, PickerDef, SessionSpec, SortOrder};
use crate::source::fixed::StaticSource;
use crate::source::multi::{MultiPart, MultiSource};
use crate::source::process::{ProcessCommand, ProcessSource};
use crate::source::{Candidate, CandidateSink, Category, Source, SourceRequest};
use crate::{export, pivot, preview};

#[derive(Clone)]
pub struct LuaSource(pub Rc<dyn Source>);

impl UserData for LuaSource {
    fn add_fields<F: mlua::UserDataFields<Self>>(fields: &mut F) {
        fields.add_field_method_get("name", |_, this| Ok(this.0.name().to_owned()));
    }
}

struct SourceModule;

impl LuaModule for SourceModule {
    fn name(&self) -> &'static str {
        "source"
    }

    fn build(&self, lua: &Lua, table: &Table) -> mlua::Result<()> {
        table.set("static", lua.create_function(static_source)?)?;
        table.set("process", lua.create_function(process_source)?)?;
        table.set("multi", lua.create_function(multi_source)?)?;
        Ok(())
    }

    fn stubs(&self) -> &'static str {
        r#"
class ned.Source -- A completion source.
field ned.Source.name: string
fn ned.source.static(spec: {name: string, items: (string|{text: string, annotation?: string, group?: string, file?: string, line?: integer, col?: integer, end_col?: integer})[], category?: string, key?: string}): ned.Source -- A fixed list; `key` narrows to it in a multi source. An item's `file` is where it leads: its `line` (from 1), and on it the match from byte `col` to `end_col` (from 0), as rg's matches do.
fn ned.source.process(spec: {name: string, command: string[], category?: string, async?: boolean, key?: string}): ned.Source -- A command's output lines; `{}` in `command` is the asynchronous input.
fn ned.source.multi(spec: {name: string, parts: {source: ned.Source, hidden?: boolean}[]}): ned.Source -- Several sources, grouped and narrowable.
"#
    }
}

struct PickerModule;

impl LuaModule for PickerModule {
    fn name(&self) -> &'static str {
        "picker"
    }

    fn build(&self, lua: &Lua, table: &Table) -> mlua::Result<()> {
        table.set(
            "define",
            lua.create_function(|lua, spec: Table| define(lua, &spec))?,
        )?;
        table.set("open", lua.create_async_function(open)?)?;
        table.set("session", lua.create_function(current_session)?)?;
        table.set("narrow", lua.create_function(narrow)?)?;
        table.set("export", lua.create_function(export_session)?)?;
        table.set("pivot", lua.create_async_function(pivot_session)?)?;
        Ok(())
    }

    fn stubs(&self) -> &'static str {
        r#"
fn ned.picker.define(spec: {name: string, prompt: string, source: ned.Source, layout?: "inline"|"list"|"picker"|"float", sort?: "store"|"history"|"depth", history?: string, require_match?: boolean, default?: string}) -- Defines a named picker; `layout = "picker"` opens it in the square picker layer, `"float"` in the `float` layout's card.
afn ned.picker.open(picker: string|{prompt: string, source: ned.Source, layout?: string, sort?: string, initial?: string}): string -- Opens a picker and returns the chosen text.
fn ned.picker.session(): {picker?: string, input: string, frozen?: string, current?: string, dir: string, category: string, narrow?: string, inline?: string, layout: "inline"|"list"|"picker"|"float"}? -- The focused prompt's session; `frozen` is a search's query that `prompt.refine` froze, its `input` then the filter; `inline` is what the `inline` layout shows after the input (`alpha   beta`), `layout` how it shows its candidates (`picker` a spec's square picker layer, `float` the `float` layout's card).
fn ned.picker.narrow(key?: string) -- Narrows the focused prompt's session to a source (nil widens).
fn ned.picker.export() -- Exports the focused prompt's candidates to a buffer.
fn ned.picker.pivot(spec: {cmd: string, input?: string, carry?: "verbatim"|"async_terms"}) -- Turns the focused prompt into a command's picker; in a task, returns once the command holds the keyboard.
"#
    }
}

struct PreviewModule;

impl LuaModule for PreviewModule {
    fn name(&self) -> &'static str {
        "preview"
    }

    fn build(&self, lua: &Lua, table: &Table) -> mlua::Result<()> {
        table.set("max_bytes", preview::MAX_BYTES)?;
        table.set(
            "delay_ms",
            u64::try_from(preview::DELAY.as_millis()).unwrap_or(u64::MAX),
        )?;
        table.set("cached", preview::CACHED)?;
        table.set("head", lua.create_async_function(head)?)?;
        Ok(())
    }

    fn stubs(&self) -> &'static str {
        r#"
field ned.preview.max_bytes: integer -- The most bytes of a file a preview shows.
field ned.preview.delay_ms: integer -- The wait before a slow preview.
field ned.preview.cached: integer -- How many file previews are kept.
afn ned.preview.head(path: string): string -- A file's head as its preview shows it (`Binary file` for binary files).
"#
    }
}

fn raise(kind: ErrorKind, message: impl std::fmt::Display) -> mlua::Error {
    mlua::Error::external(ApiError::new(kind, message.to_string()))
}

pub(crate) fn invalid(message: impl std::fmt::Display) -> mlua::Error {
    raise(ErrorKind::InvalidArgument, message)
}

pub(crate) fn failed(err: impl Kinded + std::fmt::Display) -> mlua::Error {
    raise(err.kind(), err)
}

fn category(name: Option<String>) -> Category {
    match name.as_deref() {
        None | Some("text") => Category::Text,
        Some("file") => Category::File,
        Some("directory") => Category::Directory,
        Some("buffer") => Category::Buffer,
        Some("command") => Category::Command,
        Some("location") => Category::Location,
        Some("kill-ring") => Category::KillRing,
        Some("bookmark") => Category::Bookmark,
        Some("repository") => Category::Repository,
        Some(other) => Category::Custom(Arc::from(other)),
    }
}

fn candidate(value: mlua::Value) -> mlua::Result<Option<Candidate>> {
    Ok(match value {
        mlua::Value::String(s) => Some(Candidate::new(s.to_str()?.to_string())),
        mlua::Value::Table(t) => {
            let mut c = Candidate::new(t.get::<String>("text")?);
            c.annotation = t.get::<Option<String>>("annotation")?.map(Arc::from);
            c.group = t.get::<Option<String>>("group")?.map(Arc::from);
            if let Some(file) = t.get::<Option<String>>("file")? {
                let line = t.get::<Option<u32>>("line")?.filter(|&line| line > 0);
                let at = |col: u32| LocPos::LineCol {
                    line: line.unwrap_or(1),
                    col,
                    unit: ColumnUnit::Byte,
                };
                let (at, end) = match line {
                    Some(_) => (
                        at(t.get::<Option<u32>>("col")?.unwrap_or(0)),
                        t.get::<Option<u32>>("end_col")?.map(at),
                    ),
                    None => (LocPos::Byte(0), None),
                };
                c.target = Some(Target::Location {
                    file: FileRef::Path(ned_platform::path::into_shown(PathBuf::from(file))),
                    at,
                    end,
                });
            }
            Some(c)
        }
        _ => None,
    })
}

struct Keyed {
    inner: Rc<dyn Source>,
    key: char,
}

impl Source for Keyed {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn category(&self) -> Category {
        self.inner.category()
    }

    fn choice_count(&self) -> Option<usize> {
        self.inner.choice_count()
    }

    fn narrow_key(&self) -> Option<char> {
        Some(self.key)
    }

    fn is_async(&self) -> bool {
        self.inner.is_async()
    }

    fn start(
        &self,
        cx: &mut ned_core::Cx<'_>,
        req: SourceRequest,
        sink: CandidateSink,
    ) -> Result<(), CmdError> {
        self.inner.start(cx, req, sink)
    }
}

fn keyed(spec: &Table, source: Rc<dyn Source>) -> mlua::Result<LuaSource> {
    let key = spec.get::<Option<String>>("key")?.and_then(|k| k.chars().next());
    Ok(LuaSource(match key {
        Some(key) => Rc::new(Keyed { inner: source, key }),
        None => source,
    }))
}

fn static_source(_: &Lua, spec: Table) -> mlua::Result<LuaSource> {
    let name: String = spec.get("name")?;
    let items: Table = spec.get("items")?;
    let candidates = items
        .sequence_values::<mlua::Value>()
        .filter_map(|v| v.and_then(candidate).transpose())
        .collect::<mlua::Result<Vec<_>>>()?;
    let category = category(spec.get("category")?);
    keyed(&spec, Rc::new(StaticSource::choices(name, category, candidates)))
}

/// An argument of `{}` stands for the asynchronous input.
fn process_source(_: &Lua, spec: Table) -> mlua::Result<LuaSource> {
    let name: String = spec.get("name")?;
    let argv: Vec<String> = spec.get("command")?;
    let is_async = spec.get::<Option<bool>>("async")?.unwrap_or(false);
    let category = category(spec.get("category")?);
    let Some((program, args)) = argv.split_first() else {
        return Err(invalid("ned.source.process needs a command"));
    };
    let (program, args) = (OsString::from(program), args.to_vec());
    let command = Rc::new(move |req: &SourceRequest| {
        let args = args
            .iter()
            .map(|a| {
                if a == "{}" {
                    OsString::from(&*req.input)
                } else {
                    OsString::from(a)
                }
            })
            .collect();
        Some(ProcessCommand {
            program: program.clone(),
            args,
            cwd: req.dir.clone(),
        })
    });
    let parse = |line: &str, _: &SourceRequest| (!line.is_empty()).then(|| Candidate::new(line));
    keyed(
        &spec,
        Rc::new(ProcessSource::new(name, category, command, parse, is_async)),
    )
}

fn multi_source(_: &Lua, spec: Table) -> mlua::Result<LuaSource> {
    let name: String = spec.get("name")?;
    let parts: Table = spec.get("parts")?;
    let parts = parts
        .sequence_values::<Table>()
        .map(|part| {
            let part = part?;
            let source: AnyUserData = part.get("source")?;
            let source = source.borrow::<LuaSource>()?.0.clone();
            let hidden = part.get::<Option<bool>>("hidden")?.unwrap_or(false);
            Ok(MultiPart { source, hidden })
        })
        .collect::<mlua::Result<Vec<_>>>()?;
    Ok(LuaSource(Rc::new(MultiSource::new(name, parts))))
}

fn spec_of(spec: &Table) -> mlua::Result<SessionSpec> {
    let prompt: String = spec.get("prompt")?;
    let source: AnyUserData = spec.get("source")?;
    let source = source.borrow::<LuaSource>()?.0.clone();
    let layout = match spec.get::<Option<String>>("layout")?.as_deref() {
        None => None,
        Some("inline") => Some(Layout::Inline),
        Some("list") => Some(Layout::List),
        Some("picker") => Some(Layout::Picker),
        Some("float") => Some(Layout::Float),
        Some(other) => return Err(invalid(format!("unknown layout {other}"))),
    };
    let sort = match spec.get::<Option<String>>("sort")?.as_deref() {
        None | Some("history") => SortOrder::History,
        Some("store") => SortOrder::Store,
        Some("depth") => SortOrder::Depth,
        Some(other) => return Err(invalid(format!("unknown sort {other}"))),
    };
    let initial = spec
        .get::<Option<String>>("initial")?
        .map_or(ned_core::command::Initial::Empty, |t| {
            ned_core::command::Initial::Text(Arc::from(t))
        });
    Ok(SessionSpec {
        layout,
        sort,
        initial,
        history: spec.get::<Option<String>>("history")?.map(Arc::from),
        require_match: spec.get::<Option<bool>>("require_match")?.unwrap_or(false),
        default: spec.get::<Option<String>>("default")?.map(Arc::from),
        // Give asynchronous Lua pickers the same refinement keys as fd and rg.
        keymap: source
            .is_async()
            .then(|| Arc::from(crate::pickers::prompt::SEARCH_MAP)),
        ..SessionSpec::new(prompt, source)
    })
}

/// Register with the defining unit so reloading init.lua drops omitted pickers.
fn define(lua: &Lua, spec: &Table) -> mlua::Result<()> {
    let name: String = spec.get("name")?;
    let template = spec_of(spec)?;
    let def = PickerDef {
        name: Arc::from(name),
        build: Rc::new(move |_, context| {
            Ok(SessionSpec {
                dir: Some(context.dir.clone()),
                ..template.clone()
            })
        }),
    };
    ned_lua::module::registrar(lua, |reg| session::define_picker(reg, def))?.map_err(failed)
}

fn asker(lua: &Lua, core: &AsyncCx) -> mlua::Result<Asker> {
    Asker::for_task(core, ned_lua::module::task_cancel(lua)?)
        .map_err(failed)?
        .ok_or_else(|| raise(ErrorKind::NotFound, "no frame to open a picker in"))
}

async fn open(lua: Lua, picker: mlua::Value) -> mlua::Result<String> {
    let core = ned_lua::module::core(&lua)?;
    let asker = asker(&lua, &core)?;
    let choice = match picker {
        mlua::Value::String(name) => session::pick_named(&core, asker, &name.to_str()?).await,
        mlua::Value::Table(spec) => session::pick(&core, asker, spec_of(&spec)?).await,
        _ => return Err(invalid("ned.picker.open takes a picker's name or a spec")),
    };
    match choice {
        Ok(Choice::Candidate(c)) => Ok(c.text.to_string()),
        Ok(Choice::Input(text)) => Ok(text.to_string()),
        Err(err) => Err(failed(err)),
    }
}

fn focused_prompt(core: &AsyncCx) -> mlua::Result<Option<ned_base::PromptId>> {
    core.read(|r| {
        let ed = r.editor();
        ed.focused_frame()
            .and_then(|f| ned_core::prompt::buffer::innermost(ed, f))
    })
    .map_err(failed)
}

fn current_session(lua: &Lua, (): ()) -> mlua::Result<Option<Table>> {
    let core = ned_lua::module::core(lua)?;
    let Some(prompt) = focused_prompt(&core)? else {
        return Ok(None);
    };
    let Some((info, inline)) = core
        .read(|r| {
            let ed = r.editor();
            Some((session::session(ed, prompt)?, crate::presenter::inline::shown(ed)))
        })
        .map_err(failed)?
    else {
        return Ok(None);
    };
    let t = lua.create_table()?;
    t.set("picker", info.picker.as_deref())?;
    t.set("input", &*info.input)?;
    t.set("frozen", info.frozen.as_deref())?;
    t.set("current", info.current.map(|c| c.text.to_string()))?;
    t.set("dir", ned_platform::path::shown(&info.dir).into_owned())?;
    t.set("category", category_name(&info.category))?;
    t.set("narrow", info.narrow.map(String::from))?;
    t.set("inline", inline.as_deref())?;
    t.set("layout", info.shown_as)?;
    Ok(Some(t))
}

fn category_name(c: &Category) -> String {
    match c {
        Category::Text => "text".into(),
        Category::File => "file".into(),
        Category::Directory => "directory".into(),
        Category::Buffer => "buffer".into(),
        Category::Command => "command".into(),
        Category::Location => "location".into(),
        Category::KillRing => "kill-ring".into(),
        Category::Bookmark => "bookmark".into(),
        Category::Repository => "repository".into(),
        Category::Custom(name) => name.to_string(),
    }
}

fn on_prompt<R>(
    lua: &Lua,
    f: impl FnOnce(&mut ned_core::Cx<'_>, ned_base::PromptId) -> Result<R, CmdError>,
) -> mlua::Result<R> {
    let core = ned_lua::module::core(lua)?;
    let prompt = focused_prompt(&core)?.ok_or_else(|| raise(ErrorKind::NotFound, "No prompt is open"))?;
    core.update(|cx| f(cx, prompt)).map_err(failed)?.map_err(failed)
}

fn narrow(lua: &Lua, key: Option<String>) -> mlua::Result<()> {
    let key = key.and_then(|k| k.chars().next());
    on_prompt(lua, |cx, prompt| session::set_narrow(cx, prompt, key))
}

fn export_session(lua: &Lua, (): ()) -> mlua::Result<()> {
    on_prompt(lua, export::export_session)
}

/// Wait for dispatch inside a task so subsequent keys reach the new prompt.
async fn pivot_session(lua: Lua, spec: Table) -> mlua::Result<()> {
    let name: String = spec.get("cmd")?;
    let carry = spec.get::<Option<String>>("carry")?;
    let input = pivot::pivot_input(spec.get("input")?, carry.as_deref()).map_err(failed)?;
    let dispatched = on_prompt(&lua, |cx, prompt| {
        let command = cx
            .editor()
            .reg
            .commands
            .id(&name)
            .ok_or_else(|| CmdError::user(format!("No command named {name}")))?;
        pivot::pivot(cx, prompt, command, input)
    })?;
    if ned_lua::module::in_task(&lua)? {
        let _ = dispatched.await;
    }
    Ok(())
}

async fn head(lua: Lua, path: String) -> mlua::Result<String> {
    let core = ned_lua::module::core(&lua)?;
    let (vfs, cpu) = (Arc::clone(&core.services().vfs), core.services().cpu.clone());
    Ok(preview::head(&*vfs, &cpu, &PathBuf::from(path)).await)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    ned_lua::module::register(reg, SourceModule)?;
    ned_lua::module::register(reg, PickerModule)?;
    ned_lua::module::register(reg, PreviewModule)
}
