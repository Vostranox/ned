// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Multi-value prompts fetch candidates once, so a picker that queries as you type
//! cannot complete individual values.
//! Built-in settings menus call `columns` while the editor is borrowed. The callback must
//! use only the scheme names it receives.

use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;

use mlua::{Function, Lua, Table};
use ned_base::ErrorKind;
use ned_core::keymap::places::Wanted;
use ned_core::menu::edit::{self, Change, Edit, GroupRef};
use ned_core::menu::settings::{self, Column, Row, SettingsMenu};
use ned_core::menu::{self, Group, MenuOption, MenuSpec, OptionKind, Suffix, SuffixAction, Switch};
use ned_core::option::def::option_label;
use ned_core::registry::{OwnerClass, RegisterError, Registrar};
use ned_core::value::Callback;

use crate::callable::{Convention, LuaFn};
use crate::error;
use crate::vm::Shared;

fn nth(lua: &Lua, t: &Table, i: usize, what: &str) -> mlua::Result<Arc<str>> {
    t.raw_get::<Option<String>>(i)?.map(Arc::from).ok_or_else(|| {
        error::raise(
            lua,
            ErrorKind::InvalidArgument,
            format!("a menu {what} needs entry {i}"),
        )
    })
}

/// Detail 0 hides an item. The menu's detail is the highest level shown.
fn detail(t: &Table) -> mlua::Result<u8> {
    Ok(t.get::<Option<u8>>("detail")?.unwrap_or(menu::DEFAULT_DETAIL))
}

fn switch(lua: &Lua, t: &Table) -> mlua::Result<Switch> {
    let arg = nth(lua, t, 2, "switch")?;
    Ok(Switch {
        id: string_field(t, "id")?.unwrap_or_else(|| Arc::clone(&arg)),
        key: nth(lua, t, 1, "switch")?,
        arg,
        stored_as: None,
        exclusive: string_field(t, "exclusive")?,
        desc: nth(lua, t, 3, "switch")?,
        detail: detail(t)?,
    })
}

fn strings(t: &Table, field: &str) -> mlua::Result<Vec<Arc<str>>> {
    Ok(t.get::<Option<Vec<String>>>(field)?
        .unwrap_or_default()
        .into_iter()
        .map(Arc::from)
        .collect())
}

fn option(lua: &Lua, t: &Table) -> mlua::Result<MenuOption> {
    let flag = |name: &str| t.get::<Option<bool>>(name).map(|b| b.unwrap_or(false));
    let (switches, choices) = (strings(t, "switches")?, strings(t, "choices")?);
    let kind = OptionKind::of(flag("attached")?, flag("files")?, &switches, &choices)
        .map_err(|why| error::raise(lua, ErrorKind::InvalidArgument, why))?;
    let key = nth(lua, t, 1, "option")?;
    // Switches supply their own flags, so the description moves to slot 2.
    let (arg, desc, choices) = if kind == OptionKind::Switches {
        (Arc::from(""), nth(lua, t, 2, "option")?, switches)
    } else {
        (nth(lua, t, 2, "option")?, nth(lua, t, 3, "option")?, choices)
    };
    Ok(MenuOption {
        id: string_field(t, "id")?.unwrap_or_else(|| Arc::clone(&arg)),
        key,
        arg,
        desc,
        choices,
        source: t.get::<Option<String>>("source")?.map(Arc::from),
        multi: flag("multi")?,
        exclusive: string_field(t, "exclusive")?,
        kind,
        detail: detail(t)?,
    })
}

fn string_field(t: &Table, name: &str) -> mlua::Result<Option<Arc<str>>> {
    Ok(t.get::<Option<String>>(name)?.map(Arc::from))
}

fn suffix(lua: &Lua, shared: &Rc<Shared>, t: &Table) -> mlua::Result<Suffix> {
    let action = if let Some(command) = t.get::<Option<String>>("command")? {
        SuffixAction::Command(Arc::from(command))
    } else if let Some(run) = t.get::<Option<Function>>("run")? {
        SuffixAction::Call(Callback::Script(Rc::new(LuaFn::new(
            shared,
            run,
            Convention::Plain,
        ))))
    } else if let Some(menu) = t.get::<Option<String>>("menu")? {
        SuffixAction::Menu(Arc::from(menu))
    } else {
        return Err(error::raise(
            lua,
            ErrorKind::InvalidArgument,
            "a menu suffix needs a command, a run function or a menu",
        ));
    };
    let id = string_field(t, "id")?.unwrap_or_else(|| match &action {
        SuffixAction::Command(name) | SuffixAction::Menu(name) => Arc::clone(name),
        SuffixAction::Call(_) => Arc::from(""),
    });
    Ok(Suffix {
        id,
        key: nth(lua, t, 1, "suffix")?,
        desc: nth(lua, t, 2, "suffix")?,
        action,
        detail: detail(t)?,
        stay: t.get::<Option<bool>>("stay")?.unwrap_or(false),
        when: string_field(t, "when")?,
        inapt: string_field(t, "inapt")?,
    })
}

fn entries<T>(t: &Table, name: &str, parse: impl FnMut(&Table) -> mlua::Result<T>) -> mlua::Result<Vec<T>> {
    parse_entries(t.get(name)?, parse)
}

fn parse_entries<T>(
    entries: Option<Table>,
    mut parse: impl FnMut(&Table) -> mlua::Result<T>,
) -> mlua::Result<Vec<T>> {
    match entries {
        Some(list) => list.sequence_values::<Table>().map(|e| parse(&e?)).collect(),
        None => Ok(Vec::new()),
    }
}

fn spec(lua: &Lua, t: &Table) -> mlua::Result<MenuSpec> {
    let shared = Shared::of(lua)?;
    let name: String = t.get("name")?;
    let title = t.get::<Option<String>>("title")?;
    let mut spec = MenuSpec::new(&name, title.as_deref().unwrap_or(&name));
    spec.source = source(lua);
    spec.detail = detail(t)?;
    spec.value = strings(t, "value")?;
    spec.switches = entries(t, "switches", |e| switch(lua, e))?;
    spec.options = entries(t, "options", |e| option(lua, e))?;
    spec.groups = entries(t, "groups", |g| {
        Ok(Group {
            title: Arc::from(g.get::<Option<String>>("title")?.unwrap_or_default()),
            suffixes: g
                .sequence_values::<Table>()
                .map(|s| suffix(lua, &shared, &s?))
                .collect::<mlua::Result<_>>()?,
            when: string_field(g, "when")?,
            inapt: string_field(g, "inapt")?,
        })
    })?;
    Ok(spec)
}

fn define(lua: &Lua, t: Table) -> mlua::Result<()> {
    let spec = spec(lua, &t)?;
    let name = Arc::clone(&spec.name);
    let defined = super::update(lua, |cx, shared| {
        let (unit, class) = shared.units.owner(cx.editor());
        let defined = menu::define(&mut Registrar::new(cx.editor(), unit, class), spec);
        if defined.is_ok() {
            menu::engine::refresh_open(cx, &name);
        }
        defined
    })?;
    defined.map_err(|err| super::refused(lua, err))?;
    crate::unit::resolve_names(lua)
}

fn settings_row(lua: &Lua, t: &Table) -> mlua::Result<Row> {
    let key = nth(lua, t, 1, "settings row")?;
    let label = || nth(lua, t, 2, "settings row");
    let option = t.get::<Option<String>>("option")?;
    let value = t.get::<Option<String>>("value")?;
    let menu = t.get::<Option<String>>("menu")?;
    let command = t.get::<Option<String>>("command")?;
    let row = match (option, value, menu, command) {
        (Some(option), None, None, None) => {
            let label = t
                .raw_get::<Option<String>>(2)?
                .unwrap_or_else(|| option_label(&option));
            Row::option(&key, &option, &label)
        }
        (Some(option), Some(value), None, None) => {
            let label = t.raw_get::<Option<String>>(2)?;
            Row::choice(&key, &option, &value, label.as_deref().unwrap_or(&value))
        }
        (None, None, Some(menu), None) => Row::menu(&key, &menu, label()?.as_ref()),
        (None, None, None, Some(command)) if t.get::<Option<bool>>("stay")? == Some(false) => {
            Row::closing(&key, &command, label()?.as_ref())
        }
        (None, None, None, Some(command)) => Row::command(&key, &command, label()?.as_ref()),
        _ => {
            return Err(error::raise(
                lua,
                ErrorKind::InvalidArgument,
                "a settings row needs an option (with or without a value), a menu or a command",
            ));
        }
    };
    Ok(row.identify(string_field(t, "id")?, detail(t)?))
}

/// Defer built-in menus to save startup work. Other units need validation errors immediately.
fn define_settings(lua: &Lua, t: Table) -> mlua::Result<()> {
    let name: String = t.get("name")?;
    let origin = source(lua);
    let (unit, class) = super::update(lua, |cx, shared| shared.units.owner(cx.editor()))?;
    if class == OwnerClass::Base {
        let weak = lua.weak();
        let data = lua.create_registry_value(&t)?;
        let menu_name = name.clone();
        let build: settings::Build = Box::new(move |ed| {
            let refused = |err: mlua::Error| RegisterError::Invalid(Arc::from(err.to_string()));
            let lua = weak
                .try_upgrade()
                .ok_or_else(|| RegisterError::Invalid(Arc::from("the Lua runtime is gone")))?;
            let t: Table = lua.registry_value(&data).map_err(refused)?;
            let names = || Ok(super::keymap::scheme_names(ed));
            let mut menu = settings_menu(&lua, &menu_name, &t, &names).map_err(refused)?;
            menu.source = Arc::clone(&origin);
            Ok(menu)
        });
        return super::update(lua, |cx, _| {
            settings::define_lazy(&mut Registrar::new(cx.editor(), unit, class), &name, build);
        });
    }
    let names = || super::keymap::schemes(lua, ());
    let mut menu = settings_menu(lua, &name, &t, &names)?;
    menu.source = origin;
    let defined = super::update(lua, |cx, shared| {
        let (unit, class) = shared.units.owner(cx.editor());
        settings::define(&mut Registrar::new(cx.editor(), unit, class), menu)
    })?;
    defined.map_err(|err| super::refused(lua, err))?;
    crate::unit::resolve_names(lua)
}

fn settings_menu(
    lua: &Lua,
    name: &str,
    t: &Table,
    schemes: &dyn Fn() -> mlua::Result<Vec<String>>,
) -> mlua::Result<SettingsMenu> {
    let title = t.get::<Option<String>>("title")?;
    let columns = t.get::<mlua::Value>("columns")?;
    let computed = columns.is_function();
    let columns = match columns {
        mlua::Value::Function(columns) => Some(columns.call::<Table>(lua.create_sequence_from(schemes()?)?)?),
        value => lua.unpack::<Option<Table>>(value)?,
    };
    let columns = parse_entries(columns, |c| {
        Ok(Column {
            title: Arc::from(c.get::<Option<String>>("title")?.unwrap_or_default()),
            rows: c
                .sequence_values::<Table>()
                .map(|row| settings_row(lua, &row?))
                .collect::<mlua::Result<_>>()?,
        })
    })?;
    let mut menu = SettingsMenu::new(name, title.as_deref().unwrap_or(name), columns);
    menu.detail = detail(t)?;
    menu.computed = computed;
    Ok(menu)
}

fn open(lua: &Lua, name: String) -> mlua::Result<()> {
    let opened = super::update(lua, |cx, _| menu::open(cx, &name))?;
    opened.map_err(|err| error::raise_model(lua, &err))
}

fn close(lua: &Lua, (): ()) -> mlua::Result<()> {
    super::update(lua, |cx, _| menu::close(cx))
}

fn args(lua: &Lua, name: Option<String>) -> mlua::Result<Vec<String>> {
    let core = super::core(lua)?;
    let args = core
        .read(|r| match &name {
            Some(name) => menu::last_args(r.editor(), name),
            None => menu::args(r.editor()),
        })
        .map_err(|err| super::reentrant(lua, err))?;
    Ok(args.iter().map(|a| a.to_string()).collect())
}

fn source(lua: &Lua) -> Arc<str> {
    super::keymap::call_site(lua).map_or_else(
        || Arc::from("init.lua"),
        |(file, line)| Arc::from(format!("{}:{line}", super::keymap::shown_file(&file))),
    )
}

fn invalid(lua: &Lua, message: impl std::fmt::Display) -> mlua::Error {
    error::raise(lua, ErrorKind::InvalidArgument, message)
}

fn parse_edit(
    lua: &Lua,
    menu: &str,
    entries: Table,
    settings: Option<&Table>,
    source: Arc<str>,
) -> mlua::Result<Edit> {
    let mut edit = Edit {
        source,
        detail: super::field(settings, "detail")?,
        ..Edit::default()
    };
    for pair in entries.pairs::<String, mlua::Value>() {
        let (id, value) = pair?;
        let change = match value {
            mlua::Value::Boolean(false) => None,
            mlua::Value::Table(row) => {
                super::refuse_unknown(
                    lua,
                    &row,
                    &["key", "text", "command", "menu", "group", "after", "detail"],
                    &format!("menu {menu}: {id}"),
                )?;
                let field = |name| string_field(&row, name);
                let action = match (field("command")?, field("menu")?) {
                    (Some(cmd), None) => Some(SuffixAction::Command(cmd)),
                    (None, Some(name)) => Some(SuffixAction::Menu(name)),
                    (None, None) => None,
                    _ => {
                        return Err(invalid(
                            lua,
                            format!("menu {menu}: {id} takes either command or menu"),
                        ));
                    }
                };
                let group = match row.get::<mlua::Value>("group")? {
                    mlua::Value::Nil => None,
                    mlua::Value::Integer(n) => Some(GroupRef::Number(usize::try_from(n).unwrap_or(0))),
                    value => Some(GroupRef::Title(Arc::from(lua.unpack::<String>(value)?))),
                };
                Some(Change {
                    key: field("key")?,
                    text: field("text")?,
                    action,
                    detail: row.get("detail")?,
                    group,
                    after: field("after")?,
                })
            }
            _ => {
                return Err(invalid(
                    lua,
                    format!("menu {menu}: entry {id} needs a table or false"),
                ));
            }
        };
        edit.entries.insert(Arc::from(id), change);
    }
    Ok(edit)
}

fn install_edits(
    lua: &Lua,
    edits: BTreeMap<Arc<str>, Edit>,
    bases: &BTreeMap<Arc<str>, Rc<MenuSpec>>,
    scheme: bool,
) -> mlua::Result<edit::Registration> {
    super::update(lua, |cx, shared| {
        let (unit, class) = shared.units.owner(cx.editor());
        let class = if scheme { OwnerClass::Scheme } else { class };
        edit::install_edits(cx, unit, class, bases, edits)
    })?
    .map_err(|why| invalid(lua, why))
}

// A package can define the menu or one of its submenus later in this load.
fn edit_menu(lua: &Lua, (name, rows, settings): (String, Table, Option<Table>)) -> mlua::Result<()> {
    if let Some(t) = &settings {
        super::refuse_unknown(lua, t, &["detail"], &format!("{name} options"))?;
    }
    let edit = parse_edit(lua, &name, rows, settings.as_ref(), source(lua))?;
    let core = super::core(lua)?;
    let mut bases = edit::templates(&core, Some(&name)).map_err(|e| error::raise_model(lua, &e))?;
    let targets = edit
        .entries
        .values()
        .flatten()
        .filter_map(|change| match &change.action {
            Some(SuffixAction::Menu(target)) => Some(target.as_ref()),
            _ => None,
        });
    let mut needs = Vec::new();
    if bases.is_empty() {
        needs.push((Wanted::Menu, name.clone()));
    }
    for target in targets {
        if edit::templates(&core, Some(target))
            .map_err(|e| error::raise_model(lua, &e))?
            .is_empty()
        {
            needs.push((Wanted::Menu, target.to_owned()));
        }
    }
    crate::unit::after_names(lua, needs, Some(Arc::clone(&edit.source)), move |lua| {
        let core = super::core(lua)?;
        if bases.is_empty() {
            bases = edit::templates(&core, Some(&name)).map_err(|e| error::raise_model(lua, &e))?;
        }
        // Checking an added command requires reading every menu with switches.
        if bases
            .get(name.as_str())
            .is_some_and(|base| edit.adds_commands(base))
        {
            edit::templates(&core, None).map_err(|e| error::raise_model(lua, &e))?;
        }
        let registered = install_edits(lua, BTreeMap::from([(Arc::from(name), edit)]), &bases, false)?;
        Ok(super::modal::Registration::new(move |cx| registered.remove(cx)))
    })
    .map(drop)
}

/// Check generated menus when built so scheme activation can skip building them.
pub(super) fn scheme_menus(
    lua: &Lua,
    (menus, chunk): (Table, String),
) -> mlua::Result<super::modal::Registration> {
    let mut edits = BTreeMap::new();
    let source = super::keymap::shown_file(chunk.trim_start_matches('@'));
    for pair in menus.pairs::<String, Table>() {
        let (name, menu) = pair?;
        super::refuse_unknown(lua, &menu, &["entries", "detail"], &name)?;
        let entries = menu
            .get::<Option<Table>>("entries")?
            .unwrap_or(lua.create_table()?);
        edits.insert(
            Arc::from(name.as_str()),
            parse_edit(lua, &name, entries, Some(&menu), Arc::clone(&source))?,
        );
    }
    let core = super::core(lua)?;
    let bases = core
        .read(|r| edit::defined_bases(r.editor(), edits.keys()))
        .map_err(|err| super::reentrant(lua, err))?;
    // Check added commands against every menu with switches.
    if bases
        .iter()
        .any(|(name, base)| edits.get(name).is_some_and(|e| e.adds_commands(base)))
    {
        edit::templates(&core, None).map_err(|e| error::raise_model(lua, &e))?;
    }
    let registration = install_edits(lua, edits, &bases, true)?;
    Ok(super::modal::Registration::new(move |cx| registration.remove(cx)))
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    super::install_with(reg, "menu", |vm| {
        let menu = vm.namespace("menu")?;
        let lua = vm.lua();
        vm.namespace("menus")?
            .set("edit", lua.create_function(edit_menu)?)?;
        menu.set("define", lua.create_function(define)?)?;
        menu.set("settings", lua.create_function(define_settings)?)?;
        menu.set("open", lua.create_function(open)?)?;
        menu.set("close", lua.create_function(close)?)?;
        menu.set("args", lua.create_function(args)?)
    })
}

pub(crate) const STUBS: &str = r#"
fn ned.menus.edit(name: string, entries: table<string, false|{key?: string, text?: string, command?: string, menu?: string, group?: string|integer, after?: string, detail?: integer}>, settings?: {detail?: integer}) -- Changes a menu by entry id. An existing id changes only the fields given; `group` or `after` moves it. A new id with `key` and `text` adds an entry that runs the command of that name unless `command` or `menu` says otherwise: in `group` (a heading, or a number where headings repeat), after the entry `after` names, else at the end of the last group. `false` removes an entry, since a Lua table cannot hold `nil`. Detail 1 is essential, 7 rarely used: raise a menu's detail to see more of its entries. A key scheme takes the same table as `menus = { [name] = { entries = {...}, detail = 5 } }`, and init.lua's edits apply after it. `\[menu.help]` then a key shows an entry's id and an edit to copy.
fn ned.menu.define(spec: {name: string, title?: string, value?: string[], switches?: table[], options?: table[], groups?: table[], detail?: integer}) -- Defines a menu as data.
fn ned.menu.settings(spec: {name: string, title?: string, detail?: integer, columns?: table[]|fun(schemes: string[]): table[]}) -- Defines a settings menu as data.
fn ned.menu.open(name: string) -- Shows a menu.
fn ned.menu.close() -- Closes the innermost menu.
fn ned.menu.args(name?: string): string[] -- What the menu's last suffix ran with.
"#;
