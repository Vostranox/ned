// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! A global minor mode's hooks run once without a buffer.
//! Only detection follows remaps, and only once. Explicit mode changes bypass them.

use std::rc::Rc;
use std::sync::Arc;

use mlua::{AnyUserData, Lua, Table};
use ned_base::{BufferId, ErrorKind, KeymapId, Kinded, ModeId, OptionId, UnitId};
use ned_core::buffer::lifecycle::PLAIN;
use ned_core::editor::Editor;
use ned_core::event::HookErrors;
use ned_core::keymap::places::Wanted;
use ned_core::mode::activate;
use ned_core::mode::def::{derived_p, unregister};
use ned_core::mode::{self, Detect, ModeDef, ModeError, ModeKind, ModePredicate};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::syntax::languages::languages;
use ned_core::value::Value;

use super::buffer::Buffer;
use super::modal::{Registration, buffer_arg, callback, raise_hook_error, with_keys};
use super::refuse_unknown;
use crate::convert;
use crate::error::{self, Refusal, raise_refusal, refusal};
use crate::module::{mention, mention_in_doc};
use crate::vm::Shared;

const MAJOR_FIELDS: [&str; 13] = [
    "parent",
    "extra_parents",
    "lighter",
    "doc",
    "files",
    "interpreters",
    "first_line",
    "options",
    "keymap",
    "setup",
    "teardown",
    "initial_state",
    "language",
];

const MINOR_FIELDS: [&str; 6] = ["lighter", "doc", "global", "keymap", "enable", "disable"];

fn define_major(lua: &Lua, (name, spec): (String, Table)) -> mlua::Result<Registration> {
    refuse_unknown(lua, &spec, &MAJOR_FIELDS, &format!("mode `{name}`"))?;
    let language = spec.get::<Option<String>>("language")?;
    let shared = Shared::of(lua)?;
    let parent = spec.get::<Option<String>>("parent")?;
    let extra = spec
        .get::<Option<Vec<String>>>("extra_parents")?
        .unwrap_or_default();
    let initial = spec.get::<Option<String>>("initial_state")?;
    let options = options(&shared, spec.get::<Option<Table>>("options")?)?;
    let detect = Detect {
        files: names(spec.get("files")?),
        interpreters: names(spec.get("interpreters")?),
        first_line: spec.get::<Option<String>>("first_line")?.map(Arc::from),
        sniff: None,
    };
    let lighter = spec.get::<Option<String>>("lighter")?.map(Arc::from);
    let doc = spec.get::<Option<String>>("doc")?.unwrap_or_default();
    mention_in_doc(lua, &doc)?;
    let setup = callback(&shared, spec.get("setup")?)?;
    let teardown = callback(&shared, spec.get("teardown")?)?;
    let keys = spec.get::<Option<Table>>("keymap")?;
    let site = keys.as_ref().and_then(|_| super::keymap::Site::table(lua));
    let mut needs: Vec<_> = parent
        .iter()
        .chain(&extra)
        .map(|m| (Wanted::Mode, m.clone()))
        .collect();
    needs.extend(initial.clone().map(|s| (Wanted::State, s)));
    needs.extend(language.clone().map(|l| (Wanted::Language, l)));
    let handle = crate::unit::after_names(lua, needs, None, move |lua| {
        let defined = super::update(lua, |cx, shared| {
            let ed = cx.editor();
            let parent = match &parent {
                Some(parent) => mode_id(ed, parent)?,
                None => PLAIN,
            };
            let extra_parents = extra.iter().map(|m| mode_id(ed, m)).collect::<Result<_, _>>()?;
            let initial_state = initial
                .as_deref()
                .map(|s| {
                    ed.reg
                        .states
                        .id(s)
                        .ok_or_else(|| (ErrorKind::NotFound, format!("unknown modal state `{s}`")))
                })
                .transpose()?;
            let language = language
                .as_deref()
                .map(|l| {
                    languages(ed)
                        .by_name(l)
                        .ok_or_else(|| (ErrorKind::InvalidArgument, format!("unknown language `{l}`")))
                })
                .transpose()?;
            let options = options
                .into_iter()
                .map(|(option, value)| Ok((option_id(ed, &option)?, value)))
                .collect::<Result<_, Refusal>>()?;
            let (unit, class) = shared.units.owner(ed);
            let def = ModeDef {
                parent: Some(parent),
                extra_parents,
                options,
                detect,
                language,
                initial_state,
                setup,
                teardown,
                ..mode_def(&name, ModeKind::Major, lighter, &doc, unit)
            };
            Registrar::new(ed, unit, class)
                .mode(def)
                .map_err(|err| refusal(&err))
        })?;
        let id = defined.map_err(|r| raise_refusal(lua, r))?;
        with_keys(lua, &name, keys, site, removal(id))
    })?;
    crate::unit::resolve_names(lua)?;
    Ok(handle)
}

fn removal(id: ModeId) -> Registration {
    Registration::new(move |cx| {
        unregister(cx.editor(), id);
    })
}

fn define_minor(lua: &Lua, (name, spec): (String, Table)) -> mlua::Result<Registration> {
    refuse_unknown(lua, &spec, &MINOR_FIELDS, &format!("minor mode `{name}`"))?;
    let shared = Shared::of(lua)?;
    let global = spec.get::<Option<bool>>("global")?.unwrap_or(false);
    let lighter = spec.get::<Option<String>>("lighter")?.map(Arc::from);
    let doc = spec.get::<Option<String>>("doc")?.unwrap_or_default();
    mention_in_doc(lua, &doc)?;
    let setup = callback(&shared, spec.get("enable")?)?;
    let teardown = callback(&shared, spec.get("disable")?)?;
    let keys = spec.get::<Option<Table>>("keymap")?;
    let defined = super::update(lua, |cx, shared| {
        let (unit, class) = shared.units.owner(cx.editor());
        let def = ModeDef {
            setup,
            teardown,
            ..mode_def(&name, ModeKind::Minor { global }, lighter, &doc, unit)
        };
        Registrar::new(cx.editor(), unit, class).mode(def)
    })?;
    let id = defined.map_err(|err| super::refused(lua, err))?;
    let handle = with_keys(lua, &name, keys, super::keymap::Site::table(lua), removal(id))?;
    crate::unit::resolve_names(lua)?;
    Ok(handle)
}

fn mode_def(name: &str, kind: ModeKind, lighter: Option<Arc<str>>, doc: &str, owner: UnitId) -> ModeDef {
    ModeDef {
        id: ModeId(0),
        name: Arc::from(name),
        kind,
        parent: None,
        extra_parents: Default::default(),
        lighter,
        keymap: KeymapId(0),
        options: Vec::new(),
        detect: Detect::default(),
        language: None,
        initial_state: None,
        setup: None,
        teardown: None,
        globalize: None,
        owner,
        doc: Arc::from(doc),
    }
}

fn names(list: Option<Vec<String>>) -> Vec<Arc<str>> {
    list.unwrap_or_default().into_iter().map(Arc::from).collect()
}

fn options(shared: &Rc<Shared>, table: Option<Table>) -> mlua::Result<Vec<(String, Value)>> {
    let Some(table) = table else {
        return Ok(Vec::new());
    };
    table
        .pairs::<String, mlua::Value>()
        .map(|pair| {
            let (name, value) = pair?;
            Ok((name, convert::from_lua(shared, value)?))
        })
        .collect()
}

/// Mode registration checks the option's scope and value.
fn option_id(ed: &Editor, name: &str) -> Result<OptionId, Refusal> {
    ed.reg
        .options
        .id(name)
        .ok_or_else(|| (ErrorKind::NotFound, format!("unknown option `{name}`")))
}

fn mode_id(ed: &Editor, name: &str) -> Result<ModeId, Refusal> {
    mode::named(ed, name).ok_or_else(|| (ErrorKind::NotFound, format!("unknown mode `{name}`")))
}

fn globalize(lua: &Lua, (name, opts): (String, Option<Table>)) -> mlua::Result<Registration> {
    let predicate = match &opts {
        Some(opts) => {
            refuse_unknown(lua, opts, &["predicate"], "ned.mode.globalize")?;
            opts.get::<mlua::Value>("predicate")?
        }
        None => mlua::Nil,
    };
    let shared = Shared::of(lua)?;
    let script = match &predicate {
        mlua::Value::Function(f) => callback(&shared, Some(f.clone()))?,
        _ => None,
    };
    let rules = match predicate {
        mlua::Value::Table(rules) => Some(Rules::read(lua, &rules)?),
        mlua::Value::Nil | mlua::Value::Function(_) => None,
        other => {
            return Err(error::raise(
                lua,
                ErrorKind::InvalidArgument,
                format!(
                    "a predicate is a list of rules or a function, not a {}",
                    other.type_name()
                ),
            ));
        }
    };
    if let Some(rules) = &rules {
        mention(lua, Wanted::Mode, &rules.modes())?;
    }
    crate::unit::after_names(lua, vec![(Wanted::Mode, name.clone())], None, move |lua| {
        let errors = HookErrors::collect();
        let done = super::update(lua, |cx, shared| {
            let ed = cx.editor();
            let mode = mode_id(ed, &name)?;
            let predicate = match (script, rules) {
                (Some(script), _) => ModePredicate::Script(script),
                (None, Some(rules)) => rules.compile(),
                (None, None) => always(),
            };
            let owner = shared.units.owner(ed);
            activate::globalize(cx, owner, mode, predicate, errors.clone()).map_err(|err| refusal(&err))
        })?;
        let id = done.map_err(|r| raise_refusal(lua, r))?;
        raise_hook_error(&errors)?;
        Ok(Registration::new(move |cx| activate::unglobalize(cx, id)))
    })
}

/// Both positive and negative mode rules also match descendants.
enum Rule {
    Mode(String),
    Not(Vec<String>),
    All,
}

struct Rules(Vec<Rule>);

impl Rules {
    fn read(lua: &Lua, rules: &Table) -> mlua::Result<Rules> {
        rules
            .sequence_values::<mlua::Value>()
            .map(|rule| match rule? {
                mlua::Value::String(mode) => Ok(Rule::Mode(mode.to_str()?.to_string())),
                mlua::Value::Boolean(true) => Ok(Rule::All),
                mlua::Value::Table(not) => {
                    refuse_unknown(lua, &not, &["not"], "a predicate rule")?;
                    Ok(Rule::Not(not.get::<Vec<String>>("not")?))
                }
                other => Err(error::raise(
                    lua,
                    ErrorKind::InvalidArgument,
                    format!(
                        "a predicate rule is a mode name, {{ [\"not\"] = {{…}} }} or true, not a {}",
                        other.type_name()
                    ),
                )),
            })
            .collect::<mlua::Result<_>>()
            .map(Rules)
    }

    fn modes(&self) -> Vec<&str> {
        self.0
            .iter()
            .flat_map(|rule| match rule {
                Rule::Mode(mode) => std::slice::from_ref(mode),
                Rule::Not(modes) => modes,
                Rule::All => &[],
            })
            .map(String::as_str)
            .collect()
    }

    /// The first matching rule wins. No match means off. Resolve mode names late so rules
    /// can refer to modes defined later.
    fn compile(&self) -> ModePredicate {
        self.0.iter().rev().fold(never(), |rest, rule| match rule {
            Rule::All => always(),
            Rule::Mode(m) => ModePredicate::Any(vec![ModePredicate::Named(Arc::from(m.as_str())), rest]),
            Rule::Not(modes) => {
                let excluded = modes
                    .iter()
                    .map(|m| ModePredicate::Named(Arc::from(m.as_str())))
                    .collect();
                let off_or_rest_off = ModePredicate::Any(vec![
                    ModePredicate::Any(excluded),
                    ModePredicate::Not(Box::new(rest)),
                ]);
                ModePredicate::Not(Box::new(off_or_rest_off))
            }
        })
    }
}

fn never() -> ModePredicate {
    ModePredicate::Any(Vec::new())
}

fn always() -> ModePredicate {
    ModePredicate::Not(Box::new(never()))
}

fn set(lua: &Lua, (name, buf): (String, Option<AnyUserData>)) -> mlua::Result<()> {
    let buffer = buffer_arg(lua, buf)?;
    let errors = HookErrors::collect();
    let done = super::update(lua, |cx, _| {
        let mode = mode_id(cx.editor(), &name)?;
        activate::set_major_with(cx, buffer, mode, errors.clone()).map_err(|err| refusal(&err))
    })?;
    done.map_err(|r| raise_refusal(lua, r))?;
    raise_hook_error(&errors)
}

fn minor(lua: &Lua, (name, on, buf): (String, bool, Option<AnyUserData>)) -> mlua::Result<()> {
    let errors = HookErrors::collect();
    let global = super::core(lua)?
        .read(|r| {
            let ed = r.editor();
            let def = ed.reg.modes.get(mode::named(ed, &name)?)?;
            Some(def.kind == ModeKind::Minor { global: true })
        })
        .map_err(|err| super::reentrant(lua, err))?;
    let buffer = match global {
        Some(false) => Some(buffer_arg(lua, buf)?),
        _ => None,
    };
    let done = super::update(lua, |cx, _| {
        let mode = mode_id(cx.editor(), &name)?;
        let switched = match buffer {
            Some(buffer) => activate::set_minor(cx, buffer, mode, on, errors.clone()),
            None => activate::set_global_minor(cx, mode, on, errors.clone()),
        };
        switched.map_err(|err: ModeError| refusal(&err))
    })?;
    done.map_err(|r| raise_refusal(lua, r))?;
    raise_hook_error(&errors)
}

fn current(lua: &Lua, buf: Option<AnyUserData>) -> mlua::Result<Option<String>> {
    let buffer = buffer_arg(lua, buf)?;
    read(lua, |ed| {
        let major = ed.buffers.get(buffer)?.major;
        ed.reg.modes.get(major).map(|d| d.name.to_string())
    })
}

fn minors(lua: &Lua, buf: Option<AnyUserData>) -> mlua::Result<Vec<String>> {
    let buffer = buffer_arg(lua, buf)?;
    read(lua, |ed| {
        activate::active_minors(ed, buffer)
            .into_iter()
            .filter_map(|m| ed.reg.modes.get(m).map(|d| d.name.to_string()))
            .collect()
    })
}

fn derived(lua: &Lua, (subject, ancestor): (mlua::Value, String)) -> mlua::Result<bool> {
    let subject = match subject {
        mlua::Value::UserData(buf) => Subject::Buffer(buf.borrow::<Buffer>()?.id()),
        mlua::Value::String(name) => Subject::Mode(name.to_str()?.to_string()),
        other => {
            return Err(error::raise(
                lua,
                ErrorKind::InvalidArgument,
                format!(
                    "derived_p takes a mode name or a buffer, not a {}",
                    other.type_name()
                ),
            ));
        }
    };
    read(lua, |ed| {
        let mode = match &subject {
            Subject::Buffer(b) => ed.buffers.get(*b).map(|b| b.major),
            Subject::Mode(name) => mode::named(ed, name),
        };
        let ancestor = mode::named(ed, &ancestor);
        matches!((mode, ancestor), (Some(m), Some(a)) if derived_p(&ed.reg.modes, m, a))
    })
}

enum Subject {
    Buffer(BufferId),
    Mode(String),
}

fn list(lua: &Lua, (): ()) -> mlua::Result<Vec<String>> {
    read(lua, |ed| {
        ed.reg
            .modes
            .iter()
            .filter(|(id, d)| mode::named(ed, &d.name) == Some(*id))
            .map(|(_, d)| d.name.to_string())
            .collect()
    })
}

fn opt(lua: &Lua, name: String) -> mlua::Result<Table> {
    let scope = lua.create_table()?;
    scope.set("mode", name)?;
    super::option::proxy(lua, None, &mlua::Value::Table(scope))
}

fn read<R>(lua: &Lua, f: impl FnOnce(&Editor) -> R) -> mlua::Result<R> {
    super::core(lua)?
        .read(|r| f(r.editor()))
        .map_err(|err| super::reentrant(lua, err))
}

fn remap(lua: &Lua, (target, from): (String, mlua::Value)) -> mlua::Result<()> {
    let from: Vec<Arc<str>> = match from {
        mlua::Value::String(name) => vec![Arc::from(name.to_str()?.as_ref())],
        mlua::Value::Table(names) => names
            .sequence_values::<String>()
            .map(|name| name.map(Arc::from))
            .collect::<mlua::Result<_>>()?,
        other => {
            return Err(error::raise(
                lua,
                ErrorKind::InvalidArgument,
                format!("modes to remap are a name or a list, not a {}", other.type_name()),
            ));
        }
    };
    let names: Vec<&str> = from.iter().map(|m| &**m).chain([target.as_str()]).collect();
    mention(lua, Wanted::Mode, &names)?;
    let added = super::update(lua, |cx, shared| {
        let (unit, class) = shared.units.owner(cx.editor());
        mode::detect::add_remap(
            &mut Registrar::new(cx.editor(), unit, class),
            &from,
            Arc::from(target),
        )
    })?;
    added.map_err(|err| error::raise(lua, err.kind(), err))
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    super::install_with(reg, "mode", |vm| {
        let ns: Table = vm.namespace("mode")?;
        let lua = vm.lua();
        ns.set("define_major", lua.create_function(define_major)?)?;
        ns.set("define_minor", lua.create_function(define_minor)?)?;
        ns.set("globalize", lua.create_function(globalize)?)?;
        ns.set("set", lua.create_function(set)?)?;
        ns.set("minor", lua.create_function(minor)?)?;
        ns.set("current", lua.create_function(current)?)?;
        ns.set("minors", lua.create_function(minors)?)?;
        ns.set("derived_p", lua.create_function(derived)?)?;
        ns.set("opt", lua.create_function(opt)?)?;
        ns.set("remap", lua.create_function(remap)?)?;
        ns.set("list", lua.create_function(list)?)
    })
}

pub(crate) const STUBS: &str = r#"
class ned.ModeSpec
field ned.ModeSpec.parent?: string -- `plain` by default.
field ned.ModeSpec.extra_parents?: string[]
field ned.ModeSpec.lighter?: string
field ned.ModeSpec.doc?: string
field ned.ModeSpec.files?: string[] -- Globs (`"*.glsl"`).
field ned.ModeSpec.interpreters?: string[] -- Patterns of the `#!` interpreter's whole name (`"python[0-9.]*"`).
field ned.ModeSpec.first_line?: string
field ned.ModeSpec.language?: string -- A language's name (`ned.language.list()`): its parser, highlights and structure.
field ned.ModeSpec.options?: table<string, any> -- Values of the mode scope.
field ned.ModeSpec.keymap?: table<string, ned.Binding> -- Bindings in the mode's place, which is called like it.
field ned.ModeSpec.setup?: fun(buf: ned.Buffer)
field ned.ModeSpec.teardown?: fun(buf: ned.Buffer)
field ned.ModeSpec.initial_state?: string
fn ned.mode.define_major(name: string, spec: ned.ModeSpec): ned.Handle -- Defines a major mode.
fn ned.mode.define_minor(name: string, spec: {lighter?: string, doc?: string, global?: boolean, keymap?: table, enable?: function, disable?: function}): ned.Handle -- Defines a minor mode.
fn ned.mode.globalize(name: string, spec?: {predicate?: table|fun(buf: ned.Buffer): boolean}): ned.Handle -- Turns a minor mode on where the predicate accepts.
fn ned.mode.set(name: string, buf?: ned.Buffer) -- Activates a major mode.
fn ned.mode.minor(name: string, on: boolean, buf?: ned.Buffer) -- Turns a minor mode on or off.
fn ned.mode.current(buf?: ned.Buffer): string -- A buffer's major mode.
fn ned.mode.minors(buf?: ned.Buffer): string[] -- A buffer's minor modes.
fn ned.mode.derived_p(mode: string|ned.Buffer, ancestor: string): boolean -- Whether a mode derives from `ancestor`.
fn ned.mode.list(): string[] -- The modes.
fn ned.mode.remap(target: string, from: string|string[]) -- Opens files detected as `from` in `target` instead.
fn ned.mode.opt(name: string): table -- The options mode `name` sets (`ned.mode.opt("rust").editing.tab_width = 2`).
"#;
