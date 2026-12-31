// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Where each binding comes from, and what a key scheme leaves without a key.
//! Keep the source as loaded so later edits cannot shift line numbers.
//! Index rows only when help first requests an origin.

use std::cell::OnceCell;
use std::fmt::{self, Write as _};
use std::rc::Rc;
use std::sync::Arc;

use ned_base::{KeymapId, UnitId, ViewId};
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;

use super::describe;
use super::map::{Binding, Bound, BoundSlot, Keymap, Slot};
use super::places;
use super::repeat;
use super::resolve::UNDEFINED_COMMAND;
use crate::command::{CmdFlags, CommandContext, CommandQuery};
use crate::editor::Editor;
use crate::menu::settings::{self, Row as SettingsRow};
use crate::menu::{MenuSpec, SuffixAction};
use crate::option::store;
use crate::registry::{OwnerClass, RegisterError, Registrar};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Origin {
    pub file: Arc<str>,
    /// The line of the row, from 1; 0 when unknown.
    pub line: u32,
}

impl fmt::Display for Origin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.line {
            0 => f.write_str(&self.file),
            line => write!(f, "{}:{line}", self.file),
        }
    }
}

pub struct RowSource {
    text: RowText,
    rows: OnceCell<RowIndex>,
}

enum RowText {
    Shipped(&'static str),
    Loaded(Arc<str>),
}

impl RowSource {
    pub fn shipped(text: &'static str) -> RowSource {
        RowSource {
            text: RowText::Shipped(text),
            rows: OnceCell::new(),
        }
    }

    pub fn loaded(text: Arc<str>) -> RowSource {
        RowSource {
            text: RowText::Loaded(text),
            rows: OnceCell::new(),
        }
    }

    pub fn rows(&self) -> &RowIndex {
        self.rows.get_or_init(|| {
            RowIndex::new(match &self.text {
                RowText::Shipped(text) => text,
                RowText::Loaded(text) => text,
            })
        })
    }
}

#[derive(Clone)]
pub enum Noted {
    At(Origin),
    Row(Rc<RowAt>),
    Table(Rc<TableAt>),
}

pub struct TableAt {
    pub file: Arc<str>,
    pub rows: Rc<RowSource>,
    /// The field the table is under (`repeats`).
    pub within: Box<str>,
    pub keys: Box<[Box<str>]>,
}

impl fmt::Debug for Noted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.origin().fmt(f)
    }
}

pub struct RowAt {
    pub file: Arc<str>,
    /// The line of the call that bound the table of rows.
    pub near: u32,
    pub rows: Rc<RowSource>,
    pub map: Arc<str>,
    pub keys: Box<str>,
}

impl Noted {
    pub fn row(file: Arc<str>, near: u32, rows: Rc<RowSource>, map: Arc<str>, keys: &str) -> Noted {
        Noted::Row(Rc::new(RowAt {
            file,
            near,
            rows,
            map,
            keys: Box::from(keys),
        }))
    }

    /// Missing rows fall back to the call's line. Missing tables give the file alone.
    pub fn origin(&self) -> Origin {
        match self {
            Noted::At(origin) => origin.clone(),
            Noted::Row(at) => Origin {
                file: Arc::clone(&at.file),
                line: at
                    .rows
                    .rows()
                    .line_of(&at.map, &at.keys, at.near)
                    .unwrap_or(at.near),
            },
            Noted::Table(at) => {
                let keys: Vec<&str> = at.keys.iter().map(|k| &**k).collect();
                Origin {
                    file: Arc::clone(&at.file),
                    line: at.rows.rows().table_line(&at.within, &keys).unwrap_or(0),
                }
            }
        }
    }
}

impl From<Origin> for Noted {
    fn from(origin: Origin) -> Noted {
        Noted::At(origin)
    }
}

type RowKey = (KeymapId, BoundSlot, OwnerClass, UnitId);

#[derive(Default)]
struct Origins {
    rows: FxHashMap<RowKey, Noted>,
    /// The number of rows after the last pruning: the table is pruned when it doubles.
    pruned_at: usize,
}

/// The fewest rows a pruning waits for: the built-in key files alone bind a few thousand.
const PRUNE_FLOOR: usize = 8192;

/// Implicit prefixes take the first available origin in their class and unit.
pub fn note(ed: &mut Editor, bound: &Bound, origin: impl Into<Noted>) {
    let origin = origin.into();
    let (class, unit) = (bound.class(), bound.unit());
    let origins = ed.ext.get_or_default::<Origins>();
    for (map, key, first_for_unit) in bound.prefix_slots() {
        let row = (map, BoundSlot::Key(key), class, unit);
        if first_for_unit {
            origins.rows.insert(row, origin.clone());
        } else {
            origins.rows.entry(row).or_insert_with(|| origin.clone());
        }
    }
    if origins.rows.len() > origins.pruned_at.saturating_mul(2).max(PRUNE_FLOOR) {
        prune(ed);
    }
    bound.note(ed, origin);
}

/// Prune rolled-back units to bound growth across reloads.
fn prune(ed: &mut Editor) {
    let live: FxHashSet<UnitId> = ed.units.iter().map(|(id, _)| id).collect();
    let origins = ed.ext.get_or_default::<Origins>();
    origins.rows.retain(|(_, _, _, unit), _| live.contains(unit));
    origins.pruned_at = origins.rows.len();
}

pub fn origin(
    ed: &Editor,
    map: KeymapId,
    slot: BoundSlot,
    class: OwnerClass,
    unit: UnitId,
) -> Option<Origin> {
    if let Some(origin) = super::map::binding_origin(ed, map, slot, class, unit) {
        return Some(origin.origin());
    }
    ed.ext
        .get::<Origins>()?
        .rows
        .get(&(map, slot, class, unit))
        .map(Noted::origin)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OriginFile {
    Disk(std::path::PathBuf),
    /// Paths are relative to `runtime/lua/`.
    Shipped {
        path: Arc<str>,
        text: &'static str,
    },
}

struct OriginFiles(fn(&Editor, &str) -> Option<OriginFile>);

pub fn set_origin_files(reg: &mut Registrar<'_>, find: fn(&Editor, &str) -> Option<OriginFile>) {
    reg.editor().ext.insert(OriginFiles(find));
}

pub fn origin_file(ed: &Editor, origin: &Origin) -> Option<OriginFile> {
    (ed.ext.get::<OriginFiles>()?.0)(ed, &origin.file)
}

#[derive(Debug)]
struct Row {
    line: u32,
    /// Innermost named table, even through anonymous tables.
    table: Option<Arc<str>>,
    /// Which table the row sits right in, named or not, by the order the tables open in the file.
    inner: u32,
}

#[derive(Debug, Default)]
pub struct RowIndex {
    rows: FxHashMap<String, SmallVec<[Row; 2]>>,
}

impl RowIndex {
    pub fn new(source: &str) -> RowIndex {
        let mut index = RowIndex::default();
        let mut tables: Vec<Option<Arc<str>>> = Vec::new();
        let (mut opened, mut inner): (u32, Vec<u32>) = (0, Vec::new());
        let mut long = None;
        for (n, text) in source.lines().enumerate() {
            let line = u32::try_from(n + 1).unwrap_or(u32::MAX);
            let code = lua_code(text, &mut long);
            let mut strings = Strings::default();
            for (at, c) in code.char_indices() {
                if !strings.code(c) {
                    continue;
                }
                let keys = match c {
                    '{' => {
                        tables.push(opener(&code[..at]).map(Arc::from));
                        opened += 1;
                        inner.push(opened);
                        continue;
                    }
                    '}' => {
                        tables.pop();
                        inner.pop();
                        continue;
                    }
                    '[' => row_keys(&code[at..]),
                    // Lua also accepts bare fields such as `RET = ...` or a misspelled `Enter = ...`.
                    '=' if !tables.is_empty() && !code[at..].starts_with("==") => {
                        let name = code[..at]
                            .rsplit(['{', ',', ';'])
                            .next()
                            .unwrap_or_default()
                            .trim();
                        crate::lua_syntax::is_identifier(name).then(|| name.to_owned())
                    }
                    _ => continue,
                };
                if let Some(keys) = keys {
                    let table = tables.iter().rev().find_map(Clone::clone);
                    let inner = inner.last().copied().unwrap_or(0);
                    index
                        .rows
                        .entry(keys)
                        .or_default()
                        .push(Row { line, table, inner });
                }
            }
        }
        index
    }

    /// Prefer tables named after the map. A table usually precedes the call that binds it,
    /// so prefer the last match at or before `near`, then the first one after it.
    pub fn line_of(&self, map: &str, keys: &str, near: u32) -> Option<u32> {
        let rows = self.rows.get(keys)?;
        if let [row] = rows.as_slice() {
            return Some(row.line);
        }
        let local = local_name(map);
        let named: SmallVec<[&Row; 2]> = rows
            .iter()
            .filter(|row| row.table.as_deref().is_some_and(|t| t == map || t == local))
            .collect();
        let pool: SmallVec<[&Row; 2]> = if named.is_empty() {
            rows.iter().collect()
        } else {
            named
        };
        let before = pool
            .iter()
            .filter(|row| row.line <= near)
            .map(|row| row.line)
            .max();
        before.or_else(|| pool.iter().map(|row| row.line).min())
    }

    /// A repeat group must match the table's entire set of keys.
    pub fn table_line(&self, within: &str, keys: &[&str]) -> Option<u32> {
        let mut tables: FxHashMap<u32, (SmallVec<[&str; 8]>, u32)> = FxHashMap::default();
        for (row_keys, rows) in &self.rows {
            // The scheme passes the group's timeout separately from its bindings.
            if row_keys == "timeout" {
                continue;
            }
            for row in rows.iter().filter(|row| row.table.as_deref() == Some(within)) {
                let (held, first) = tables
                    .entry(row.inner)
                    .or_insert_with(|| (SmallVec::new(), row.line));
                held.push(row_keys.as_str());
                *first = (*first).min(row.line);
            }
        }
        let mut wanted: SmallVec<[&str; 8]> = keys.iter().copied().collect();
        wanted.sort_unstable();
        wanted.dedup();
        tables
            .into_iter()
            .filter_map(|(inner, (mut held, first))| {
                held.sort_unstable();
                (held == wanted).then_some((inner, first))
            })
            .min()
            .map(|(_, first)| first)
    }
}

/// A key file can name the table of `picker:live` with the Lua local `picker_live`.
fn local_name(map: &str) -> String {
    map.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

#[derive(Default)]
struct Strings {
    quote: Option<char>,
    escaped: bool,
}

impl Strings {
    fn code(&mut self, c: char) -> bool {
        match self.quote {
            Some(quote) => {
                if self.escaped {
                    self.escaped = false;
                } else if c == '\\' {
                    self.escaped = true;
                } else if c == quote {
                    self.quote = None;
                }
                false
            }
            None if c == '"' || c == '\'' => {
                self.quote = Some(c);
                false
            }
            None => true,
        }
    }
}

// Mask long strings and comments while preserving byte offsets into each line.
fn lua_code<'a>(text: &'a str, long: &mut Option<String>) -> std::borrow::Cow<'a, str> {
    let mut code = std::borrow::Cow::Borrowed(text);
    let mut strings = Strings::default();
    let mut i = 0;
    while i < text.len() {
        let tail = &text[i..];
        if let Some(end) = long.as_deref() {
            let next = tail.find(end).map(|at| i + at + end.len());
            let stop = next.unwrap_or(text.len());
            code.to_mut().replace_range(i..stop, &" ".repeat(stop - i));
            if next.is_some() {
                *long = None;
            }
            i = stop;
            continue;
        }
        let Some(c) = tail.chars().next() else { break };
        if strings.code(c) {
            let bracket = tail.strip_prefix("--").unwrap_or(tail);
            if let Some(rest) = bracket.strip_prefix('[') {
                let equals = rest.len() - rest.trim_start_matches('=').len();
                if rest[equals..].starts_with('[') {
                    *long = Some(format!("]{}]", &rest[..equals]));
                    continue;
                }
            }
            if tail.starts_with("--") {
                code.to_mut().truncate(i);
                break;
            }
        }
        i += c.len_utf8();
    }
    code
}

fn lua_string(text: &str) -> Option<(String, &str)> {
    let mut chars = text.char_indices();
    let (_, quote) = chars.next().filter(|(_, c)| *c == '"' || *c == '\'')?;
    let mut out = String::new();
    while let Some((i, c)) = chars.next() {
        match c {
            '\\' => {
                let (_, escaped) = chars.next()?;
                out.push(match escaped {
                    'n' => '\n',
                    't' => '\t',
                    other => other,
                });
            }
            c if c == quote => return Some((out, &text[i + c.len_utf8()..])),
            c => out.push(c),
        }
    }
    None
}

fn row_keys(code: &str) -> Option<String> {
    let (keys, rest) = lua_string(code.strip_prefix('[')?)?;
    rest.trim_start()
        .strip_prefix(']')?
        .trim_start()
        .strip_prefix('=')
        .filter(|rest| !rest.starts_with('='))
        .map(|_| keys)
}

/// A table can also take its name from a call's first argument, as in `set_many("NAME", {`.
fn opener(before: &str) -> Option<String> {
    let before = before.trim_end();
    if let Some(head) = before.strip_suffix('=') {
        let head = head.trim_end();
        if let Some(quoted) = head.strip_suffix(']') {
            let start = quoted.rfind('[')?;
            return lua_string(&quoted[start + 1..]).map(|(name, _)| name);
        }
        let start = head
            .rfind(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .map_or(0, |i| i + head[i..].chars().next().map_or(0, char::len_utf8));
        return Some(head[start..].to_owned()).filter(|name| !name.is_empty());
    }
    let head = before.strip_suffix(',')?.trim_end();
    let quote = head.chars().last().filter(|c| *c == '"' || *c == '\'')?;
    let open = head[..head.len() - 1].rfind(quote)?;
    if !head[..open].trim_end().ends_with('(') {
        return None;
    }
    lua_string(&head[open..]).map(|(name, _)| name)
}

/// All slots in this map, including remaps, the default and the printable fallback.
pub fn slots(map: &Keymap) -> impl Iterator<Item = (BoundSlot, &Slot)> {
    map.bindings()
        .map(|(&key, slot)| (BoundSlot::Key(key), slot))
        .chain(map.remaps().map(|(&cmd, slot)| (BoundSlot::Remap(cmd), slot)))
        .chain([
            (BoundSlot::Default, map.default_slot()),
            (BoundSlot::Printable, map.printable_slot()),
        ])
}

pub type UnknownMaps = Vec<(Arc<str>, Option<Origin>)>;

pub fn unknown_keymaps(ed: &mut Editor, unit: UnitId, class: OwnerClass) -> UnknownMaps {
    unknown_keymaps_in(ed, &[(unit, class)])
        .remove(&(unit, class))
        .unwrap_or_default()
}

/// Check prefixes together before inspecting the surviving rows of each unit.
pub fn unknown_keymaps_in(
    ed: &mut Editor,
    units: &[(UnitId, OwnerClass)],
) -> FxHashMap<(UnitId, OwnerClass), UnknownMaps> {
    let mut unknown = super::map::check_prefixes(ed, units);
    for &(unit, class) in units {
        if ed.units.is_open(unit) {
            unknown_rows(ed, unit, class, unknown.entry((unit, class)).or_default());
        }
    }
    unknown
}

/// Maps the unit's rows write that nothing defines, each with the first such row.
fn unknown_rows(ed: &Editor, unit: UnitId, class: OwnerClass, unknown: &mut UnknownMaps) {
    let first = |id: KeymapId, rows: &mut dyn Iterator<Item = BoundSlot>| {
        rows.filter_map(|at| origin(ed, id, at, class, unit))
            .min_by_key(|o| (o.line == 0, Arc::clone(&o.file), o.line))
    };
    for (id, map) in ed.reg.keymaps.iter() {
        if map.implicit_prefix
            || ed.reg.keymaps.name_of(id).is_none()
            || (places::instead_of(&map.name).is_none() && places::Wanted::Place.exists(ed, &map.name))
        {
            continue;
        }
        let mut rows = slots(map)
            .filter(|(at, slot)| {
                slot.held_by(class, unit)
                    || matches!((at, slot.get(class)),
                        (BoundSlot::Key(key), Some((Binding::Prefix(sub), _)))
                            if super::map::uses_prefix(ed, (id, *key, *sub), class, unit))
            })
            .map(|(at, _)| at)
            .peekable();
        if rows.peek().is_some() {
            unknown.push((Arc::clone(&map.name), first(id, &mut rows)));
        }
    }
}

/// The command prompt's local candidates without an effective key in this window.
pub fn unbound(r: &crate::ReadCx<'_>, core: &crate::AsyncCx, view: ViewId) -> Vec<Arc<str>> {
    let mut here = CommandContext::capture(r, core, view, &CommandQuery::Here);
    if let Some(completer) = &r.editor().reg.hooks.prompt_completer {
        completer.command_places(r.editor(), &mut here);
    }
    let mut keys = describe::KeyNames::live(r, core, view);
    let mut names = Vec::new();
    for (_, def) in r.editor().reg.commands.iter() {
        if here.accepts(def) && !def.name.contains('@') && keys.bound_sequence(&def.name).is_none() {
            names.push(Arc::clone(&def.name));
        }
    }
    names.sort();
    names
}

/// The scheme reference includes repeat groups and menus, even those built only when opened.
fn all_unbound(ed: &Editor, menus: &[Rc<MenuSpec>]) -> Vec<Arc<str>> {
    let settings_menus: Vec<_> = settings::menus(ed).collect();
    let mut bound: FxHashSet<&str> = FxHashSet::default();
    for (_, km) in ed.reg.keymaps.iter() {
        for (_, slot) in slots(km) {
            for (_, binding) in slot.applicable() {
                commands_of(binding, &mut bound);
            }
        }
    }
    for group in repeat::groups(ed) {
        for (_, binding) in &group.def.rows {
            commands_of(binding, &mut bound);
        }
    }
    let suffixes = menus
        .iter()
        .flat_map(|menu| &menu.groups)
        .flat_map(|group| &group.suffixes);
    for suffix in suffixes {
        if let SuffixAction::Command(name) = &suffix.action {
            bound.insert(name);
        }
    }
    for menu in &settings_menus {
        for row in menu.rows() {
            if let SettingsRow::Command { command, .. } = row {
                bound.insert(command);
            }
        }
    }
    bound.insert(UNDEFINED_COMMAND);
    let mut out: Vec<Arc<str>> = ed
        .reg
        .commands
        .iter()
        .map(|(_, def)| def)
        .filter(|def| {
            !def.flags.contains(CmdFlags::PLACEHOLDER)
                && def.place != crate::command::CommandPlace::Internal
                && !def.name.contains('@')
        })
        .filter(|def| !bound.contains(&*def.name))
        .map(|def| Arc::clone(&def.name))
        .collect();
    out.sort();
    out
}

fn commands_of<'b>(binding: &'b Binding, into: &mut FxHashSet<&'b str>) {
    match binding {
        Binding::Command(call) => {
            into.insert(&call.name);
        }
        Binding::When(inner, _) => commands_of(inner, into),
        _ => {}
    }
}

/// The option that names the key scheme (`ned-edit` defines it).
const SCHEME_OPTION: &str = "keys.scheme";

pub(super) fn scheme_change_pending(ed: &Editor) -> bool {
    ed.reg.options.id(SCHEME_OPTION).is_some_and(|id| {
        ed.queued_events()
            .iter()
            .any(|e| e.kind == crate::event::EventKind::OptionChanged(id))
    })
}

/// A scheme can be `keys/<name>.lua` or `keys/<name>/init.lua` with a file per area.
pub const SCHEMES_DIR: &str = "keys";

/// Exports bypass buffer saves and report the path and text here.
pub const SCHEME_WRITTEN: &str = "keys.written";

/// A buffer save reports the scheme name so the active scheme can reload.
pub const SCHEME_SAVED: &str = "keys.saved";

pub fn is_scheme_name(name: &str) -> bool {
    !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '-')
}

/// The active scheme can differ from `keys.scheme` when startup falls back after a load failure.
#[derive(Default)]
pub struct SchemeInForce(pub Option<Arc<str>>);

pub fn active_scheme(ed: &Editor) -> String {
    if let Some(name) = ed.ext.get::<SchemeInForce>().and_then(|s| s.0.as_deref()) {
        return name.to_owned();
    }
    ed.reg
        .options
        .id(SCHEME_OPTION)
        .and_then(|id| store::value(ed, id, None, None).as_str().map(str::to_owned))
        .unwrap_or_default()
}

pub fn reference(rcx: &crate::cx::ReadCx<'_>, core: &crate::cx::AsyncCx, menus: &[Rc<MenuSpec>]) -> String {
    let ed = rcx.editor();
    let scheme = active_scheme(ed);
    let mut out = format!(
        "# Keys: {scheme}\n\nThe keys of the `{scheme}` key scheme, map by map, each with the file and line \
         that set it.\n"
    );
    let mut maps: Vec<(KeymapId, &str)> = places::public(ed).map(|(id, km)| (id, &*km.name)).collect();
    maps.sort_by(|a, b| a.1.cmp(b.1));
    for (map, name) in maps {
        let entries = describe::all_bindings(ed, map);
        if entries.is_empty() {
            continue;
        }
        let _ = write!(out, "\n## {name}\n\n");
        if let Some(description) = places::description(name) {
            let _ = write!(out, "{description}\n\n");
        }
        out.push_str("| Key | Binding | Set in |\n| --- | --- | --- |\n");
        for entry in entries {
            let origin = entry
                .origin
                .as_ref()
                .map_or_else(|| format!("({})", entry.class.name()), ToString::to_string);
            let _ = writeln!(
                out,
                "| {} | {} | {origin} |",
                cell(&code(&entry.at.to_string())),
                cell(&code(&describe::binding_text(ed, &entry.binding)))
            );
        }
    }
    if let Some(view) = ed.focused_frame().and_then(|f| ed.focused_view(f)) {
        let mut rows = Vec::new();
        for key in describe::continuations(rcx, core, view, &[]) {
            if key.extends_selection(ed)
                && let super::resolve::Outcome::Command(id) = key.outcome
                && let Some(def) = ed.reg.commands.get(id)
            {
                rows.push((key.keys.to_string(), def.name.as_ref()));
            }
        }
        if !rows.is_empty() {
            rows.sort_unstable();
            out.push_str("\n## Extend the selection\n\n| Key in this view | Motion |\n| --- | --- |\n");
            for (key, motion) in rows {
                let _ = writeln!(out, "| {} | {} |", cell(&code(&key)), cell(&code(motion)));
            }
        }
    }
    let mut groups = repeat::groups(ed);
    groups.sort_by(|a, b| a.commands.cmp(&b.commands));
    if !groups.is_empty() {
        out.push_str(
            "\n## Repeat groups\n\nAfter one of a group's commands ran from a key, each of the group's keys runs \
             its command alone, until another key (`ned.keys.repeats`); a row with no repeat ends it.\n",
        );
    }
    for repeat::Listed { commands, def, .. } in groups {
        let after: Vec<String> = commands.iter().map(|name| code(name)).collect();
        let _ = write!(out, "\n### After {}\n\n", after.join(", "));
        if let Some(origin) = def.origin.as_ref().map(Noted::origin) {
            let _ = write!(out, "Set in {origin}.\n\n");
        }
        out.push_str("| Key | Binding |\n| --- | --- |\n");
        let mut rows: Vec<(String, &Binding)> =
            def.rows.iter().map(|(key, b)| (key.to_string(), b)).collect();
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        for (key, binding) in rows {
            let _ = writeln!(
                out,
                "| {} | {} |",
                cell(&code(&key)),
                cell(&code(&describe::binding_text(ed, binding)))
            );
        }
    }
    let unbound = all_unbound(ed, menus);
    let _ = write!(
        out,
        "\n## Unbound\n\nThe commands no key runs here ({}): `{}` runs them, and `ned.keys.set` binds one.\n\n",
        unbound.len(),
        describe::KeyNames::here(ed).key("command.execute")
    );
    for name in unbound {
        let _ = writeln!(out, "- `{name}`");
    }
    out
}

/// Fence with one more backtick than the longest run and pad literal backticks at either end.
fn code(text: &str) -> String {
    let longest = text.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(longest + 1);
    let pad = if text.starts_with('`') || text.ends_with('`') {
        " "
    } else {
        ""
    };
    format!("{fence}{pad}{text}{pad}{fence}")
}

fn cell(text: &str) -> String {
    text.replace('|', "\\|")
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // Lua drops earlier copies of a repeated table key before the registry sees them.
    fn check_key_tables(path: &std::path::Path, text: &str) {
        use crate::keymap::map::SlotKey;

        let mut seen = FxHashMap::default();
        for (key, rows) in RowIndex::new(text).rows {
            let Ok(slot) = SlotKey::parse(&key) else { continue };
            for row in rows {
                if let Some(first) = seen.insert((row.inner, slot.clone()), row.line) {
                    panic!(
                        "{}: {key} bound on lines {first} and {}",
                        path.display(),
                        row.line
                    );
                }
            }
        }
    }

    #[test]
    #[allow(clippy::disallowed_methods, reason = "the test reads the shipped Lua sources")]
    fn shipped_key_tables_bind_each_key_once() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../runtime/lua/ned");
        let mut dirs = vec![root.join("keys"), root.join("schemes")];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir).expect("key files") {
                let path = entry.expect("a key file").path();
                if path.is_dir() {
                    dirs.push(path);
                } else if path.extension().is_some_and(|ext| ext == "lua") {
                    check_key_tables(&path, &std::fs::read_to_string(&path).expect("Lua source"));
                }
            }
        }
    }

    const SCHEME: &str = r#"return layouts.apply {
  name = "p",
  maps = {
    global = {
      ["C-d"] = ned.cmd.window.other,
      ["C-x {"] = { cmd = "x", args = { "}" } },
    },
    ["normal"] = {
      ["C-d"] = ned.cmd.edit.delete_char,
      ["\\"] = ned.cmd.x,
    },
  },
}
"#;

    #[test]
    fn long_lua_comments_and_strings_cannot_supply_rows() {
        assert_eq!(opener("π = "), None);
        let index = RowIndex::new(
            r#"--[=[
π = { ["x"] = "no" }
]=]
local example = [[
["x"] = "no"
]]
["y"] = "yes""#,
        );
        assert_eq!(index.line_of("global", "x", 7), None);
        assert_eq!(index.line_of("global", "y", 7), Some(7));
    }

    #[test]
    fn a_schemes_maps_are_found_by_their_names() {
        let index = RowIndex::new(SCHEME);
        assert_eq!(index.line_of("global", "C-d", 0), Some(5));
        assert_eq!(index.line_of("normal", "C-d", 0), Some(9));
        assert_eq!(index.line_of("normal", "\\", 0), Some(10), "an escaped key");
        assert_eq!(
            index.line_of("global", "C-x {", 0),
            Some(6),
            "braces inside strings"
        );
        assert_eq!(index.line_of("global", "C-a", 0), None);
    }
}
