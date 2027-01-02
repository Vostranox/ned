// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Describe current settings and bindings in the window that requested help.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, CommandId, KeymapId, ModeId, OptionId, ViewId};
use ned_core::AsyncCx;
use ned_core::command::lossage::{self, Typed};
use ned_core::command::{
    ArgSpec, ArgValue, Args, Choice, CmdError, CmdFlags, CmdResult, CommandDef, CommandPlace, Handler,
    Invocation, SourceSpec,
};
use ned_core::cx::ReadCx;
use ned_core::editor::Editor;
use ned_core::help::{
    DESCRIBE_MINOR_MODE, HelpKind, HelpTarget, buffer_notes, catalogued, command_notes, define_help_pages,
    keyed_summary,
};
use ned_core::keymap::describe::{self, Entry, KeyHelp, Placement, binding_text, scale_text};
use ned_core::keymap::layer::{Layer, LayerKind};
use ned_core::keymap::map::{self, BoundSlot, SlotKey};
use ned_core::keymap::resolve::{self, LookupOpts, Outcome, Via};
use ned_core::keymap::{Binding, Key, KeySeq, Repeat};
use ned_core::keymap::{places, repeat, source};
use ned_core::lua_syntax::string_literal as lua_string;
use ned_core::menu::{self, MenuSpec, where_is};
use ned_core::mode::activate::active_minors;
use ned_core::mode::{ModeDef, ModeKind};
use ned_core::option::IntUnit;
use ned_core::option::def::{default_of, live};
use ned_core::option::provenance::Source;
use ned_core::option::store;
use ned_core::prompt::annotation::Field;
use ned_core::prompt::{self, Asker};
use ned_core::redisplay::modeline::{Indicator, LighterDef, feature_lighter, indicators};
use ned_core::registry::{OwnerClass, RegisterError, Registrar};
use ned_core::value::Value;
use ned_display::{StyleFlags, parse_keys};

use super::annotate::{self, hex};
use super::pages::{self, Again, Button, Page, Writer, option_value_text};
use super::search::{lua_api, page};
use super::{example, guide};

fn keymap_name(ed: &Editor, map: KeymapId) -> String {
    ed.reg
        .keymaps
        .name_of(map)
        .map_or_else(|| format!("#{}", map.0), ToString::to_string)
}

fn origin(ed: &Editor, id: CommandId) -> String {
    let Some(def) = ed.reg.commands.get(id) else {
        return "a command".to_owned();
    };
    if let Handler::Script { run, .. } = &def.handler {
        let defined = ed
            .reg
            .hooks
            .script_host
            .as_ref()
            .and_then(|host| host.function(run));
        return defined.map_or_else(
            || "a Lua command".to_owned(),
            |f| format!("a Lua command defined at {}", f.origin()),
        );
    }
    match ed.units.get(def.owner) {
        Some(unit) => format!("a command of {}", unit.name),
        None => "a command".to_owned(),
    }
}

pub(crate) fn placements(rcx: &ReadCx<'_>, core: &AsyncCx, view: ViewId, id: CommandId) -> Vec<Placement> {
    describe::where_is_with(rcx, core, view, id, lookup_opts(rcx.editor())).placements
}

/// Skip suspended menus so `menu.help` reports the buffer's bindings.
fn lookup_opts(ed: &Editor) -> LookupOpts {
    LookupOpts {
        transients: !menu::engine::suspended_for_help(ed),
        ..LookupOpts::default()
    }
}

fn major_off_note(ed: &Editor, mode: Option<ModeId>) -> String {
    mode.and_then(|mode| ed.reg.modes.get(mode))
        .map(|def| format!("; the major mode {}'s map is off here (keys.mode_map)", def.name))
        .unwrap_or_default()
}

const BOUND: &str = "It is bound to ";
const ELSEWHERE: &str = "In other keymaps it is bound to ";

#[derive(Debug, Default)]
struct Bound {
    /// Each label and the byte length of its key sequence.
    here: Vec<(String, usize)>,
    elsewhere: Vec<String>,
    with_args: BTreeMap<(Arc<str>, OwnerClass), Vec<String>>,
}

struct OtherKey {
    keys: String,
    maps: BTreeMap<OwnerClass, Vec<Arc<str>>>,
}

impl OtherKey {
    fn text(&self) -> String {
        if self.maps.len() == 1
            && let Some((class, maps)) = self.maps.first_key_value()
            && let [map] = maps.as_slice()
        {
            return format!("{} ({map}, {})", self.keys, class.name());
        }
        let groups: Vec<_> = self
            .maps
            .iter()
            .map(|(class, maps)| format!("{} ({})", map_summary(maps), class.name()))
            .collect();
        format!("{} in {}", self.keys, groups.join(" / "))
    }
}

/// Map names must be sorted so families stay together.
fn map_summary(maps: &[Arc<str>]) -> String {
    let mut labels = Vec::new();
    for group in maps.chunk_by(
        |a, b| matches!((a.split_once(':'), b.split_once(':')), (Some((x, _)), Some((y, _))) if x == y),
    ) {
        if group.len() > 3
            && let Some((family, _)) = group[0].split_once(':')
        {
            labels.push(format!("{} {family}:* maps", group.len()));
        } else {
            labels.extend(group.iter().map(ToString::to_string));
        }
    }
    match labels.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} and {last}", rest.join(", ")),
        _ => labels.join(""),
    }
}

fn keys_of(rcx: &ReadCx<'_>, core: &AsyncCx, view: ViewId, id: CommandId) -> Bound {
    let ed = rcx.editor();
    let active = placements(rcx, core, view, id);
    let here = active
        .iter()
        .map(|place| {
            let layer = place
                .remap
                .and_then(|map| ed.reg.keymaps.name_of(map))
                .cloned()
                .unwrap_or_else(|| binding_layer(ed, &place.layer));
            let args = if place.args.is_some() {
                ", with arguments"
            } else {
                ""
            };
            let keys = place.keys.to_string();
            (
                format!("{keys} ({layer}, {}{args})", place.class.name()),
                keys.len(),
            )
        })
        .collect();
    let mut bound = Bound {
        here,
        ..Bound::default()
    };
    let Some(def) = ed.reg.commands.get(id) else {
        return bound;
    };
    let mut other: Vec<OtherKey> = Vec::new();
    for binding in describe::command_bindings(ed, &def.name) {
        if let SlotKey::Keys(keys) = &binding.at
            && active.iter().any(|p| {
                &p.keys == keys
                    && p.args.is_some() == binding.with_args
                    && (p.class == binding.class && binding_layer(ed, &p.layer) == binding.map
                        || p.remap.and_then(|map| ed.reg.keymaps.name_of(map)) == Some(&binding.map))
            })
        {
            continue;
        }
        let keys = binding.at.to_string();
        if binding.with_args {
            bound
                .with_args
                .entry((binding.map, binding.class))
                .or_default()
                .push(keys);
            continue;
        }
        if let Some(group) = other.iter_mut().find(|g| g.keys == keys) {
            group.maps.entry(binding.class).or_default().push(binding.map);
        } else {
            other.push(OtherKey {
                keys,
                maps: BTreeMap::from([(binding.class, vec![binding.map])]),
            });
        }
    }
    bound.elsewhere = other.iter().map(OtherKey::text).collect();
    bound
}

/// Limit the search through parent menus when a menu has no direct binding.
const MENU_DEPTH: usize = 3;
/// Show only the shortest opening sequences for each window or mode.
const OPENING_KEYS: usize = 2;

struct MenuKeys {
    title: Arc<str>,
    /// Empty for the invoking menu or when no opening was found.
    opened: String,
    keys: Vec<Arc<str>>,
}

impl MenuKeys {
    fn text(&self) -> String {
        let opened = if self.opened.is_empty() {
            String::new()
        } else {
            format!(" ({})", self.opened)
        };
        format!("the {} menu{opened}: {}", self.title, quoted(&self.keys))
    }
}

fn keys_lines(here: Option<&MenuKeys>, bound: &Bound, menus: &[MenuKeys]) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(here) = here {
        lines.push(format!("Here, in {}.", here.text()));
    }
    if !bound.here.is_empty() {
        lines.push(format!(
            "{BOUND}{}.",
            bound
                .here
                .iter()
                .map(|(s, _)| s.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if !bound.elsewhere.is_empty() {
        lines.push(format!("{ELSEWHERE}{}.", bound.elsewhere.join(", ")));
    }
    // Maps that inherit the same argument variants share a line. Keep the
    // first map's position, and keep partial overrides on their own line.
    struct Variant<'a> {
        keys: &'a [String],
        class: OwnerClass,
        maps: Vec<Arc<str>>,
    }
    let mut variants: Vec<Variant<'_>> = Vec::new();
    for ((map, class), keys) in &bound.with_args {
        if let Some(group) = variants.iter_mut().find(|v| v.keys == keys && v.class == *class) {
            group.maps.push(Arc::clone(map));
        } else {
            variants.push(Variant {
                keys,
                class: *class,
                maps: vec![Arc::clone(map)],
            });
        }
    }
    for Variant { keys, class, maps } in variants {
        lines.push(format!(
            "Keys that pass arguments in {} ({}): {}.",
            map_summary(&maps),
            class.name(),
            keys.join(", ")
        ));
    }
    lines.extend(menus.iter().map(|menu| format!("In {}.", menu.text())));
    if lines.is_empty() {
        lines.push("It is not bound to any key.".to_owned());
    }
    lines
}

fn quoted(keys: &[impl AsRef<str>]) -> String {
    keys.iter()
        .map(|key| format!("`{}`", key.as_ref()))
        .collect::<Vec<_>>()
        .join(" or ")
}

fn menu_keys(
    rcx: &ReadCx<'_>,
    core: &AsyncCx,
    view: ViewId,
    menus: &[Rc<MenuSpec>],
    name: &str,
    asked: Option<&str>,
) -> (Option<MenuKeys>, Vec<MenuKeys>) {
    let mut here = None;
    let mut others = Vec::new();
    for (menu, keys) in where_is::places(menus, name) {
        let title = Arc::clone(&menu.title);
        if here.is_none() && asked == Some(&*menu.name) {
            here = Some(MenuKeys {
                title,
                opened: String::new(),
                keys,
            });
        } else {
            let opened = opened(rcx, core, view, menus, &menu.name);
            others.push(MenuKeys { title, opened, keys });
        }
    }
    (here, others)
}

fn opened(rcx: &ReadCx<'_>, core: &AsyncCx, view: ViewId, menus: &[Rc<MenuSpec>], name: &str) -> String {
    let mut parts = Vec::new();
    if rcx.editor().reg.commands.id(name).is_some() {
        parts.push(format!("`{name}`"));
    }
    parts.extend(
        openings(rcx, core, view, menus, name, MENU_DEPTH)
            .iter()
            .map(Opening::text),
    );
    parts.join(", ")
}

struct Opening {
    keys: Vec<String>,
    /// `None` for the invoking window.
    place: Option<String>,
}

impl Opening {
    fn text(&self) -> String {
        match &self.place {
            Some(place) => format!("{} {place}", quoted(&self.keys)),
            None => quoted(&self.keys),
        }
    }
}

fn openings(
    rcx: &ReadCx<'_>,
    core: &AsyncCx,
    view: ViewId,
    menus: &[Rc<MenuSpec>],
    name: &str,
    depth: usize,
) -> Vec<Opening> {
    let ed = rcx.editor();
    if let Some(id) = ed.reg.commands.id(name) {
        let keys: Vec<String> = placements(rcx, core, view, id)
            .iter()
            .take(OPENING_KEYS)
            .map(|place| place.keys.to_string())
            .collect();
        if !keys.is_empty() {
            return vec![Opening { keys, place: None }];
        }
        let in_modes = mode_openings(ed, name);
        if !in_modes.is_empty() {
            return in_modes;
        }
    }
    if depth == 0 {
        return Vec::new();
    }
    where_is::places(menus, name)
        .into_iter()
        .filter(|(menu, _)| &*menu.name != name)
        .find_map(|(menu, keys)| {
            let outer = openings(rcx, core, view, menus, &menu.name, depth - 1)
                .into_iter()
                .next()?;
            let keys = format!("{} {}", outer.keys.first()?, keys.first()?);
            Some(Opening {
                keys: vec![keys],
                place: outer.place,
            })
        })
        .into_iter()
        .collect()
}

fn mode_openings(ed: &Editor, name: &str) -> Vec<Opening> {
    ed.reg
        .modes
        .iter()
        .filter(|(_, def)| def.is_major())
        .filter_map(|(_, def)| {
            let keys: Vec<String> = describe::bindings(ed, def.keymap)
                .into_iter()
                .filter(|entry| {
                    matches!(entry.at, SlotKey::Keys(KeySeq::Keys(_))) && runs(&entry.binding, name)
                })
                .take(OPENING_KEYS)
                .map(|entry| entry.at.to_string())
                .collect();
            (!keys.is_empty()).then(|| Opening {
                keys,
                place: Some(format!("in {}", def.name)),
            })
        })
        .collect()
}

fn runs(binding: &Binding, name: &str) -> bool {
    match binding {
        Binding::Command(call) => &*call.name == name,
        Binding::When(inner, _) => runs(inner, name),
        _ => false,
    }
}

/// List menus outside `core.read`.
fn command_page_now(core: &AsyncCx, view: ViewId, id: CommandId) -> Option<Page> {
    let menus = where_is::every(core);
    core.read(|r| {
        let page = command_page(r, core, view, id, &menus)?;
        let name = &r.editor().reg.commands.get(id)?.name;
        Some(page::extend(
            r.editor(),
            &mut describe::KeyNames::live(r, core, view),
            page,
            name,
        ))
    })
    .ok()
    .flatten()
}

fn command_page(
    rcx: &ReadCx<'_>,
    core: &AsyncCx,
    view: ViewId,
    id: CommandId,
    menus: &[Rc<MenuSpec>],
) -> Option<Page> {
    let ed = rcx.editor();
    let def = ed.reg.commands.get(id)?;
    let mut w = Writer::default();
    let placeholder = def.flags.contains(CmdFlags::PLACEHOLDER);
    if placeholder {
        if catalogued(&def.name) {
            w.line(&format!("{} is not available yet.", def.name));
        } else {
            w.line(&format!("{} is not defined.", def.name));
        }
    } else {
        w.line(&format!("{} is {}.", def.name, origin(ed, id)));
        if let Some(mut place) = def.place.description() {
            match def.place {
                CommandPlace::Modes(_) => place.push_str(" (major mode or enabled minor mode)"),
                CommandPlace::States(_) => place.push_str(" (interaction state)"),
                _ => {}
            }
            w.line(&place);
        }
    }
    w.blank();
    let asked = menu::engine::described(ed).map(|(menu, _)| menu);
    let (here, in_menus) = menu_keys(rcx, core, view, menus, &def.name, asked.as_deref());
    let bound = keys_of(rcx, core, view, id);
    for line in keys_lines(here.as_ref(), &bound, &in_menus) {
        let buttons = key_buttons(ed, &line, &bound, &def.name);
        w.line_buttons(&line, buttons);
    }
    if let Some((name, key)) = menu::engine::described(ed)
        && let Some(entry) = menu::engine::entry_for_key(rcx, core, view, &key)
    {
        let edit = menu::edit::edit_line(&name, entry.id, entry.key);
        w.blank()
            .line(&format!("Entry {} in {name}.", entry.id))
            .line(&edit);
    }
    if let Some(line) = group_line(ed, &def.name) {
        w.line(&line);
    }
    // Placeholder docs repeat the availability notice.
    if !placeholder {
        let mut keys = describe::KeyNames::live(rcx, core, view);
        w.blank().doc(&keys.substitute(&def.doc));
        for note in command_notes(rcx, &mut keys, &def.name, menus) {
            w.blank().text(&note);
        }
    }
    Some(w.page(&format!("command {}", def.name)))
}

/// Inactive maps have no current-context lookup, so their keys get no links.
fn key_buttons(ed: &Editor, line: &str, bound: &Bound, name: &str) -> Vec<Button> {
    if line.starts_with(ELSEWHERE) || line.starts_with("Keys that pass arguments in ") {
        return Vec::new();
    }
    let button = |range: Range<usize>, command: &str, args: Vec<Arc<str>>| Button {
        range,
        command: Arc::from(command),
        args,
    };
    let where_is = |range| button(range, "help.where_is", vec![Arc::from(name)]);
    let mut buttons: Vec<Button> = Vec::new();
    let mut quoted = line.match_indices('`').map(|(at, _)| at);
    while let (Some(open), Some(close)) = (quoted.next(), quoted.next()) {
        let part = &line[open + 1..close];
        buttons.push(if ed.reg.commands.id(part).is_some() {
            let args = vec![Arc::from(page::kind_arg(HelpKind::Command)), Arc::from(part)];
            button(open..close + 1, page::SHOW, args)
        } else {
            where_is(open..close + 1)
        });
    }
    buttons.extend(bound_keys(line, bound).into_iter().map(where_is));
    buttons
}

/// Keep byte offsets in sync with the prefix and separators in `keys_lines`.
fn bound_keys(line: &str, bound: &Bound) -> Vec<Range<usize>> {
    if !line.starts_with(BOUND) {
        return Vec::new();
    }
    let mut at = BOUND.len();
    bound
        .here
        .iter()
        .map(|(item, key)| {
            let range = at..at + key;
            at += item.len() + ", ".len();
            range
        })
        .collect()
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum OptionForm {
    #[default]
    Lua,
    Toml,
}

pub(crate) fn set_option_form(ed: &mut Editor, form: &str) {
    let form = if form == "toml" {
        OptionForm::Toml
    } else {
        OptionForm::Lua
    };
    ed.ext.insert(form);
}

fn setting_lines(ed: &Editor, w: &mut Writer, name: &str, lines: &[String]) {
    let form = ed.ext.get::<OptionForm>().copied().unwrap_or_default();
    let toml_at = lines.iter().position(|l| l.starts_with("or in settings.toml"));
    let scopes_at = lines
        .iter()
        .skip(2)
        .position(|l| !l.starts_with(' ') && !l.starts_with("or in"))
        .map(|at| at + 2);
    let end = scopes_at.unwrap_or(lines.len());
    let (lua, toml) = match toml_at {
        Some(at) => (&lines[..at], &lines[at..end]),
        None => (&lines[..end], &lines[end..end]),
    };
    w.push("How to set it: ");
    let kind = page::kind_arg(HelpKind::Option);
    w.button("[init.lua]", page::SHOW, &[&kind, name, "lua"]);
    if !toml.is_empty() {
        w.push(" ");
        w.button("[settings.toml]", page::SHOW, &[&kind, name, "toml"]);
    }
    w.line("");
    let shown = if form == OptionForm::Toml && !toml.is_empty() {
        toml
    } else {
        lua
    };
    if let Some(first) = shown.first() {
        match first.strip_prefix("or in ") {
            Some(rest) => w.line(&format!("In {rest}")),
            None => w.line(first),
        };
    }
    for line in shown.iter().skip(1).chain(&lines[end..]) {
        w.line(line);
    }
}

fn provenance_text(source: Option<&Source>) -> String {
    match source {
        None | Some(Source::Default) => "the default".to_owned(),
        Some(Source::Session) => "set in this session".to_owned(),
        Some(source) => match source.location() {
            Some(at) => format!("set in {at}"),
            None => format!("set by the {}", source.kind()),
        },
    }
}

fn option_page(ed: &Editor, keys: &mut describe::KeyNames<'_>, id: OptionId, view: ViewId) -> Option<Page> {
    let def = live(ed, id)?;
    let (value, scope, provenance) = store::origin(ed, id, ed.views.get(view).map(|v| v.buffer), Some(view));
    let mut w = Writer::default();
    let unit = match def.unit {
        IntUnit::Plain => "",
        IntUnit::Bytes => ", a size in bytes",
    };
    let ty = def.selectable_type();
    w.line(&format!("{} is an option: {}{unit}.", def.name, ty.describe()));
    w.blank();
    let from = provenance_text(provenance.as_ref().map(|p| &p.source));
    w.line(&format!(
        "Value: {} ({from}, scope {scope})",
        option_value_text(def, &value)
    ));
    let default = default_of(def);
    w.line(&format!("Default: {}", option_value_text(def, &default)));
    let flags: Vec<&str> = def.flags.iter_names().map(|(name, _)| name).collect();
    if !flags.is_empty() {
        w.line(&format!("Flags: {}", flags.join(", ").to_ascii_lowercase()));
    }
    for line in example::values(&ty, &default) {
        w.line(&line);
    }
    // Put the documentation before the settings example so the picker preview shows it without scrolling.
    w.blank().doc(&keys.substitute(&def.doc)).blank();
    let example = example::example_value(def, store::example(ed, id), &default);
    setting_lines(ed, &mut w, &def.name, &example::setting(def, &example));
    Some(w.page(&format!("option {}", def.name)))
}

fn mode_section(ed: &Editor, keys: &mut describe::KeyNames<'_>, w: &mut Writer, mode: ned_base::ModeId) {
    let Some(def) = ed.reg.modes.get(mode) else {
        return;
    };
    let mut chain = Vec::new();
    let mut parent = def.parent;
    while let Some(p) = parent.and_then(|p| ed.reg.modes.get(p)) {
        chain.push(p.name.to_string());
        parent = p.parent;
    }
    let lighter = def
        .lighter
        .as_deref()
        .map(|l| format!(" ({l})"))
        .unwrap_or_default();
    if chain.is_empty() {
        w.line(&format!("{}{lighter}", def.name));
    } else {
        w.line(&format!(
            "{}{lighter}, derived from {}",
            def.name,
            chain.join(", ")
        ));
    }
    w.doc(&keys.substitute(&def.doc));
    let entries = describe::bindings(ed, def.keymap);
    if !entries.is_empty() {
        w.blank();
        entries_section(ed, w, &entries);
    }
}

fn entries_section(ed: &Editor, w: &mut Writer, entries: &[Entry]) {
    entries_lines(ed, w, entries, false);
}

fn entries_lines(ed: &Editor, w: &mut Writer, entries: &[Entry], key_pages: bool) {
    let width = entries.iter().map(|e| e.at.to_string().len()).max().unwrap_or(0);
    let kind: Arc<str> = Arc::from(page::kind_arg(HelpKind::Key));
    for entry in entries {
        let at = entry.at.to_string();
        let mut line = format!(
            "  {at:width$}  {}  [{}",
            binding_text(ed, &entry.binding),
            entry.class.name()
        );
        if let Some(origin) = &entry.origin {
            let _ = write!(line, ", {origin}");
        }
        for shadowed in &entry.shadowed {
            let _ = write!(line, ", shadows {}", shadowed.name());
        }
        line.push(']');
        let buttons = match &entry.at {
            SlotKey::Keys(KeySeq::Keys(_)) if key_pages => vec![Button {
                range: 2..2 + at.len(),
                command: Arc::from(page::SHOW),
                args: vec![Arc::clone(&kind), Arc::from(at)],
            }],
            _ => Vec::new(),
        };
        w.line_buttons(&line, buttons);
    }
}

/// List only direct bindings and link parents in lookup order.
fn keymap_page(rcx: &ReadCx<'_>, core: &AsyncCx, view: ViewId, name: &str) -> Option<Page> {
    let ed = rcx.editor();
    let map = ed.reg.keymaps.get(ed.reg.keymaps.id(name)?)?;
    let mut w = Writer::default();
    let entries = describe::bindings(ed, map.id);
    if entries.is_empty() {
        w.line(&format!("The keymap {name} binds nothing."));
    } else {
        w.line(&format!("The keymap {name}:"));
    }
    let doc = annotate::keymap_doc(ed, map);
    for text in [places::description(name).unwrap_or_default(), doc] {
        if !text.is_empty() {
            w.doc(&describe::KeyNames::live(rcx, core, view).substitute(text));
        }
    }
    if !map.parents.is_empty() {
        let kind = page::kind_arg(HelpKind::Keymap);
        w.push("Also uses the keys of ");
        for (i, &parent) in map.parents.iter().enumerate() {
            if i > 0 {
                w.push(", ");
            }
            let parent = keymap_name(ed, parent);
            w.button(&format!("`{parent}`"), page::SHOW, &[&kind, &parent]);
        }
        w.line(".");
    }
    if !entries.is_empty() {
        w.blank();
        entries_section(ed, &mut w, &entries);
    }
    Some(w.page(&format!("keymap {name}")))
}

fn face_page(ed: &mut Editor, name: &str) -> Option<Page> {
    let id = ed.reg.faces.id(name)?;
    let (style, extends) = ned_core::face::face_style(ed, id)?;
    let mut w = Writer::default();
    w.line(&format!("{name} is a face.")).blank();
    w.line(&format!("Foreground: {}", hex(style.fg)));
    w.line(&format!(
        "Background: {}",
        style.bg.map_or_else(|| "none".to_owned(), hex)
    ));
    if let Some(pill) = style.pill {
        let shape = if style.flags.contains(StyleFlags::BLOCK) {
            "Block"
        } else {
            "Pill"
        };
        w.line(&format!("{shape}: {}, short of the row", hex(pill)));
    }
    w.line(&format!("Weight: {}", style.weight));
    w.line(&format!(
        "Slant: {}",
        if style.italic { "italic" } else { "normal" }
    ));
    w.line(&format!(
        "Underline: {}",
        style.underline.map_or_else(|| "none".to_owned(), |(_, c)| hex(c))
    ));
    if extends {
        w.line("Its background extends to the edge of the window.");
    }
    w.blank().line("Sample: Cwm fjord bank glyphs vext quiz.");
    Some(w.page(&format!("face {name}")))
}

fn group_line(ed: &Editor, name: &str) -> Option<String> {
    let group = repeat::group_of(ed, name)?;
    let rows: Vec<String> = group
        .rows
        .iter()
        .filter(|(_, binding)| describe::binding_offered(ed, binding))
        .map(|(key, binding)| format!("`{key}` {}", binding_text(ed, binding)))
        .collect();
    if rows.is_empty() {
        return None;
    }
    let set_in = group
        .origin
        .as_ref()
        .map_or_else(String::new, |origin| format!(", set in {}", origin.origin()));
    Some(format!(
        "After it runs from a key, its repeat group's keys work alone{set_in}: {}.",
        rows.join(", ")
    ))
}

fn binding_repeat_line(ed: &Editor, help: &KeyHelp) -> Option<String> {
    let rule = help.lookup.source.as_ref()?.repeat()?;
    let Outcome::Command(id) = help.lookup.outcome else {
        return None;
    };
    let name = &ed.reg.commands.get(id)?.name;
    let &key = help.lookup.keys.keys().last()?;
    match rule {
        Repeat::Off => Some("It starts no repeat, not even its repeat group's.".to_owned()),
        Repeat::Key { .. } => {
            let keys = repeat::keys_after(ed, Some(rule), name, key);
            let again: Vec<String> = keys.iter().map(|key| format!("`{key}`")).collect();
            Some(format!(
                "Then {} runs it again, until another key.",
                again.join(", ")
            ))
        }
        Repeat::Group(_) => None,
    }
}

fn key_summary(ed: &Editor, help: &KeyHelp) -> (String, Option<CommandId>) {
    let shown = help.lookup.keys.to_string();
    let off = major_off_note(ed, help.major_off);
    let place = key_place(ed, help).unwrap_or_default();
    match &help.lookup.outcome {
        &Outcome::Command(id) => {
            let name = match help.lookup.source.as_ref().map(|s| &s.effective().binding) {
                Some(Binding::Command(call)) => describe::command_text(call),
                _ => ed
                    .reg
                    .commands
                    .get(id)
                    .map_or_else(|| "a removed command".into(), |d| d.name.to_string()),
            };
            let scale = scale_text(ed, help.lookup.source.as_ref().and_then(|s| s.prefix_scale()));
            let selection = if help.lookup.extends_selection(ed) {
                " and extends the selection"
            } else {
                ""
            };
            (
                format!(
                    "{shown} runs the command {name}{scale}{selection}{place}{}{off}",
                    shadows_note(ed, help)
                ),
                Some(id),
            )
        }
        Outcome::Prefix => (
            format!("{shown} is a prefix key{place}{}{off}", shadows_note(ed, help)),
            None,
        ),
        Outcome::Undefined | Outcome::Aborted => (format!("{shown} is undefined{place}{off}"), None),
        Outcome::Unknown(name) => (
            format!("{shown} runs {name}, which is not defined{place}{off}"),
            None,
        ),
    }
}

/// A named prefix owns its suffix. An implicit prefix belongs to the map that bound
/// the whole sequence, which can be a parent of the active map.
fn key_map(ed: &Editor, help: &KeyHelp) -> Option<KeymapId> {
    let source = help.lookup.source.as_ref()?;
    let map = source.effective().map;
    if !ed.reg.keymaps.get(map)?.implicit_prefix {
        return Some(map);
    }
    let root = source.layer.keymap;
    let at = SlotKey::Keys(help.lookup.keys.clone());
    std::iter::once(root)
        .chain(map::ancestors(ed, root))
        .find(|&id| map::place_at(ed, id, &at).is_some_and(|(owner, _)| owner == map))
}

fn key_place(ed: &Editor, help: &KeyHelp) -> Option<String> {
    let source = help.lookup.source.as_ref()?;
    let map = ed.reg.keymaps.name_of(key_map(ed, help)?)?;
    let class = source.effective().class.name();
    let mut place = format!(" (found in {map}, {class} class)");
    if let Some(remap) = &source.remap {
        let name = &ed.reg.commands.get(remap.from)?.name;
        let _ = write!(place, " (remapped from {name})");
    }
    Some(place)
}

fn shadows_note(ed: &Editor, help: &KeyHelp) -> String {
    let Some(source) = help.shadows.as_ref().and_then(|under| under.source.as_ref()) else {
        return String::new();
    };
    let map = ed
        .reg
        .keymaps
        .name_of(source.effective().map)
        .map_or("a removed keymap", |name| &**name);
    format!(
        "; here it shadows {} ({map})",
        binding_text(ed, &source.effective().binding)
    )
}

fn key_origin(ed: &Editor, help: &KeyHelp) -> Option<source::Origin> {
    let from = help.lookup.source.as_ref()?;
    let found = from.effective();
    source::origin(ed, found.map, from.effective_slot()?, found.class, found.unit)
}

fn rebind_slot(ed: &Editor, source: &resolve::Source, sequence: &KeySeq) -> Option<(KeymapId, SlotKey)> {
    let layer = source.remap.as_ref().map_or(&source.layer, |r| &r.layer);
    if matches!(layer.kind, LayerKind::Transient(_)) {
        return None;
    }
    if let Some(remap) = &source.remap {
        // Only a single, unconditional key can be replaced directly without writing
        // through a shared prefix or losing a predicate or printable text.
        if let [key] = sequence.keys()
            && source.found.via == Via::Key
            && (remap.layer == source.layer || remap.layer.priority > source.layer.priority)
            && let Some(slot) = ed.reg.keymaps.get(source.found.map)?.slot(*key)
            && matches!(slot.get(source.found.class), Some((Binding::Command(_), _)))
        {
            return Some((remap.found.map, SlotKey::Keys(sequence.clone())));
        }
        let from = &ed.reg.commands.get(remap.from)?.name;
        return Some((remap.found.map, SlotKey::Keys(KeySeq::Remap(Arc::clone(from)))));
    }
    if source.found.via == Via::Printable {
        return Some((layer.keymap, SlotKey::Printable));
    }
    if sequence.keys().len() > 1 && !ed.reg.keymaps.get(source.found.map)?.implicit_prefix {
        // A named prefix owns its suffix, regardless of which key opened it.
        let suffix = KeySeq::Keys(smallvec::smallvec![*sequence.keys().last()?]);
        return Some((source.found.map, SlotKey::Keys(suffix)));
    }
    // An ordinary inherited key can be changed in the active child alone.
    Some((layer.keymap, SlotKey::Keys(sequence.clone())))
}

fn rebind_line(ed: &Editor, help: &KeyHelp) -> Option<String> {
    let source = help.lookup.source.as_ref()?;
    let (target, slot) = rebind_slot(ed, source, &help.lookup.keys)?;
    let scoped = matches!(slot, SlotKey::Printable | SlotKey::Keys(KeySeq::Remap(_)));
    let found = source.effective();
    // A false condition falls through to a lower class, never to another user row.
    if scoped && target == found.map && found.class == OwnerClass::User {
        return None;
    }
    let (_, row, _) = help
        .classes
        .iter()
        .find(|(class, _, unit)| *class == found.class && *unit == found.unit)?;
    let predicate = match row {
        Binding::When(_, condition) => Some(lua_string(condition.predicate.name()?)),
        _ => None,
    };
    let when = if scoped {
        let keys = lua_string(&help.lookup.keys.to_string());
        let test = predicate.map_or_else(String::new, |p| format!(" and ctx:matches({p})"));
        Some(format!("function(ctx) return ctx.keys == {keys}{test} end"))
    } else {
        predicate
    };
    let binding = match &found.binding {
        Binding::Command(call) => {
            let mut call = call.clone();
            call.prefix = source.prefix_scale();
            call.repeat = source.repeat();
            crate::keymap_export::call_expression(&call, lua_string(&call.name), when).ok()?
        }
        Binding::Prefix(sub) => {
            let name = ed.reg.keymaps.name_of(*sub)?;
            let binding = format!("ned.keymap.ref({})", lua_string(name));
            match when {
                Some(when) => format!("{{ cmd = {binding}, when = {when} }}"),
                None => binding,
            }
        }
        _ => return None,
    };
    Some(set_binding_line(
        ed.reg.keymaps.name_of(target)?,
        &slot.to_string(),
        &binding,
    ))
}

fn layer_map<'e>(ed: &'e Editor, layer: &Layer) -> Option<&'e str> {
    match layer.kind {
        LayerKind::Transient(_) => None,
        _ => ed.reg.keymaps.name_of(layer.keymap).map(|name| &**name),
    }
}

fn binding_layer(ed: &Editor, layer: &Layer) -> Arc<str> {
    if matches!(layer.kind, LayerKind::Local | LayerKind::Span)
        && let Some(name) = ed.reg.keymaps.name_of(layer.keymap)
    {
        return Arc::clone(name);
    }
    describe::layer_name(ed, layer)
}

fn set_binding_line(map: &str, keys: &str, binding: &str) -> String {
    format!(
        "ned.keys.set({}, {}, {binding})",
        lua_string(map),
        lua_string(keys)
    )
}

async fn read_keys(core: &AsyncCx, inv: &Invocation, label: &str) -> Result<KeySeq, CmdError> {
    match prompt::ask(core, Asker::of(inv), &ArgSpec::KeySeq, Some(label)).await? {
        ArgValue::Keys(keys) => Ok(keys),
        _ => Err(CmdError::user("No key was read")),
    }
}

async fn read_command(core: &AsyncCx, inv: &Invocation, label: &str) -> Result<CommandId, CmdError> {
    let spec = ArgSpec::Command {
        query: ned_core::command::CommandQuery::All,
        prompt: Arc::from(label),
    };
    match prompt::ask(core, Asker::of(inv), &spec, None).await? {
        ArgValue::Command(id) => Ok(id),
        _ => Err(CmdError::user("No command was read")),
    }
}

async fn read_choice(
    core: &AsyncCx,
    inv: &Invocation,
    label: &str,
    choices: Vec<Choice>,
) -> Result<Arc<str>, CmdError> {
    let spec = ArgSpec::Choose {
        prompt: Arc::from(label),
        source: SourceSpec::Annotated(Arc::from(choices)),
    };
    match prompt::ask(core, Asker::of(inv), &spec, None).await? {
        ArgValue::Text(name) if !name.is_empty() => Ok(name),
        _ => Err(CmdError::user("Nothing was chosen")),
    }
}

fn describe_key(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let keys = read_keys(&core, &inv, "Describe key: ").await?;
        let view = inv.view;
        // Remember the menu context so rebuilding the page still describes the menu's binding.
        let in_menu = core.read(|r| menu::top(r.editor()).is_some())?;
        let menus = where_is::every(&core);
        let page = core.read(|r| key_page(r, &core, view, &keys, &menus, in_menu))?;
        let again: Again = Rc::new(move |core| {
            let menus = where_is::every(core);
            core.read(|r| key_page(r, core, view, &keys, &menus, in_menu))
                .ok()
        });
        core.update(|cx| menu::engine::show_key_help(cx, |cx| pages::show_again(cx, inv.view, page, again)))?
    })
}

fn key_page(
    rcx: &ReadCx<'_>,
    core: &AsyncCx,
    view: ViewId,
    keys: &KeySeq,
    menus: &[Rc<MenuSpec>],
    in_menu: bool,
) -> Page {
    let ed = rcx.editor();
    let mut w = Writer::default();
    if in_menu
        && let Some(menu) = menu::engine::top_for_help(ed)
        && let Some(found) = menu::engine::binding_over_key(rcx, core, view, &keys.to_string())
        && let Binding::Command(call) = &found.binding
    {
        let name = &menu.spec.name;
        w.line(&format!(
            "{keys} runs the command {} (found in menu:{name}, {} class) in the {name} menu.",
            describe::command_text(call),
            found.class.name()
        ));
        let origin = keys
            .keys()
            .last()
            .and_then(|&key| source::origin(ed, found.map, BoundSlot::Key(key), found.class, found.unit));
        if let Some(origin) = origin {
            w.line(&format!("It is set in {origin}."));
        }
        if let Some(id) = ed.reg.commands.id(&call.name)
            && let Some(page) = command_page(rcx, core, view, id, menus)
        {
            w.blank().page_text(&page);
        }
        return w.page(&format!("key {keys}"));
    }
    if in_menu
        && let Some(menu) = menu::engine::top_for_help(ed)
        && let Some(entry) = menu::engine::entry_for_key(rcx, core, view, &keys.to_string())
    {
        let name = &menu.spec.name;
        let source = menu::edit::key_source(ed, &menu.spec, entry.id);
        w.line(&format!(
            "{keys} selects {} ({}) in the {name} menu. Its key comes from {source}.",
            entry.text, entry.id
        ));
        w.blank().line(&menu::edit::edit_line(name, entry.id, entry.key));
        if let Some(menu::SuffixAction::Command(command) | menu::SuffixAction::Menu(command)) = entry.action
            && let Some(id) = ed.reg.commands.id(command)
            && let Some(page) = command_page(rcx, core, view, id, menus)
        {
            w.blank().page_text(&page);
        }
        return w.page(&format!("key {keys}"));
    }
    let help = describe::describe_key(rcx, core, view, keys.keys());
    let (summary, command) = key_summary(ed, &help);
    // Leave the binding's source out of `key_summary` to keep the echo short.
    match key_origin(ed, &help) {
        Some(origin) => w.line(&format!("{summary}. It is set in {origin}.")),
        None => w.line(&format!("{summary}.")),
    };
    if let Some(line) = binding_repeat_line(ed, &help) {
        w.line(&line);
    }
    if let Some(line) = rebind_line(ed, &help) {
        w.blank().line(if help.lookup.outcome == Outcome::Prefix {
            "To change this prefix, copy this line into init.lua:"
        } else {
            "To bind it to another command, copy this line into init.lua:"
        });
        w.line(&format!("  {line}"));
    }
    if let Some(page) = command.and_then(|id| command_page(rcx, core, view, id, menus)) {
        w.blank().page_text(&page);
    }
    w.page(&format!("key {keys}"))
}

fn describe_key_briefly(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let keys = read_keys(&core, &inv, "Describe key briefly: ").await?;
        let (summary, _) = core.read(|r| {
            let help = describe::describe_key(r, &core, inv.view, keys.keys());
            key_summary(r.editor(), &help)
        })?;
        core.update(|cx| cx.editor().message(summary))?;
        Ok(())
    })
}

async fn command_of(
    core: &AsyncCx,
    inv: &Invocation,
    args: &Args,
    label: &str,
) -> Result<CommandId, CmdError> {
    match args.get(0) {
        Some(ArgValue::Command(id)) => Ok(*id),
        Some(ArgValue::Text(name) | ArgValue::Value(Value::Str(name))) => core
            .read(|r| r.editor().reg.commands.id(name))?
            .ok_or_else(|| CmdError::user(format!("No command {name}"))),
        _ => read_command(core, inv, label).await,
    }
}

fn describe_command(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let id = command_of(&core, &inv, &args, "Describe command: ").await?;
        let view = inv.view;
        let again: Again = Rc::new(move |core| command_page_now(core, view, id));
        pages::show_made(&core, inv.view, again, || CmdError::user("No such command"))
    })
}

fn describe_option(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let choices = core.read(|r| annotate::options(r.editor(), inv.view))?;
        let name = read_choice(&core, &inv, "Describe option: ", choices).await?;
        let id = core
            .read(|r| r.editor().reg.options.id(&name))?
            .ok_or_else(|| CmdError::user(format!("No option named {name}")))?;
        let view = inv.view;
        let again: Again = Rc::new(move |core| {
            core.read(|r| {
                let ed = r.editor();
                let page = option_page(ed, &mut describe::KeyNames::live(r, core, view), id, view)?;
                Some(page::extend(
                    ed,
                    &mut describe::KeyNames::live(r, core, view),
                    page,
                    &ed.reg.options.get(id)?.name,
                ))
            })
            .ok()
            .flatten()
        });
        pages::show_made(&core, inv.view, again, || {
            CmdError::user(format!("No option named {name}"))
        })
    })
}

fn mode_page_named(ed: &Editor, keys: &mut describe::KeyNames<'_>, view: ViewId, name: &str) -> Option<Page> {
    let id = ed.reg.modes.id(name);
    match id.and_then(|id| ed.reg.modes.get(id)) {
        Some(def) if def.is_major() => {
            let mut w = Writer::default();
            w.line(&format!("{name} is a major mode."));
            mode_section(ed, keys, &mut w, def.id);
            Some(w.page(&format!("mode {name}")))
        }
        _ => minor_mode_page(ed, keys, view, name),
    }
}

pub(crate) fn name_page(core: &AsyncCx, view: ViewId, name: &str) -> Option<Page> {
    let menus = where_is::every(core);
    let mut parts: Vec<Page> = Vec::new();
    if let Ok(Some(face)) = core.update(|cx| face_page(cx.editor(), name)) {
        parts.push(face);
    }
    core.read(|r| {
        let ed = r.editor();
        if let Some(page) = ed
            .reg
            .commands
            .id(name)
            .and_then(|id| command_page(r, core, view, id, &menus))
        {
            parts.insert(0, page);
        }
        if let Some(page) = ed
            .reg
            .options
            .id(name)
            .and_then(|id| option_page(ed, &mut describe::KeyNames::live(r, core, view), id, view))
        {
            parts.push(page);
        }
        if let Some(page) = mode_page_named(ed, &mut describe::KeyNames::live(r, core, view), view, name)
            .filter(|_| ed.reg.modes.id(name).is_some())
        {
            parts.push(page);
        }
        if let Some(page) = keymap_page(r, core, view, name) {
            parts.push(page);
        }
        if let Some(function) = lua_api::function(name) {
            let mut keys = describe::KeyNames::live(r, core, view);
            parts.push(page::function_page(&mut keys, function));
            return finish(ed, &mut keys, parts, name);
        }
        // A hyphen or leading `<` suggests a key sequence even if unbound. Other names need a binding here.
        let keys = parse_keys(name).ok().filter(|keys| {
            name.contains('-') || name.starts_with('<') || bound_here(r, core, view, keys.keys())
        });
        if let Some(keys) = keys {
            parts.push(key_page(r, core, view, &keys, &menus, false));
        }
        finish(ed, &mut describe::KeyNames::live(r, core, view), parts, name)
    })
    .ok()
    .flatten()
}

/// Printable fallback and map defaults don't count as explicit bindings.
pub(crate) fn bound_here(rcx: &ReadCx<'_>, core: &AsyncCx, view: ViewId, keys: &[Key]) -> bool {
    if keys.is_empty() {
        return false;
    }
    let lookup = resolve::lookup(rcx, core, view, keys, LookupOpts::default());
    let by_key = lookup
        .source
        .is_some_and(|source| source.found.via == resolve::Via::Key);
    by_key && matches!(lookup.outcome, Outcome::Command(_) | Outcome::Prefix)
}

/// Add guide excerpts and related links once, even when several definitions share a name.
fn finish(ed: &Editor, keys: &mut describe::KeyNames<'_>, parts: Vec<Page>, name: &str) -> Option<Page> {
    if parts.is_empty() {
        return None;
    }
    let mut w = Writer::default();
    for part in &parts {
        w.blank().page_text(part);
    }
    let title = if parts.len() == 1 {
        Arc::clone(&parts[0].title)
    } else {
        Arc::from(name)
    };
    Some(page::extend(ed, keys, w.page(&title), name))
}

fn describe_mode(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let view = inv.view;
        let buffer = core
            .read(|r| r.editor().views.get(view).map(|v| v.buffer))?
            .ok_or_else(|| CmdError::user("No window"))?;
        let again: Again = Rc::new(move |core| {
            core.read(|r| {
                mode_page(
                    r.editor(),
                    &mut describe::KeyNames::live(r, core, view),
                    buffer,
                    view,
                )
            })
            .ok()
            .flatten()
        });
        pages::show_made(&core, inv.view, again, || CmdError::user("No buffer"))
    })
}

/// A feature counts as a minor mode only if its lighter can turn it off.
enum Minor<'a> {
    Mode(&'a ModeDef),
    Feature(LighterDef, String),
}

impl Minor<'_> {
    fn name(&self) -> &str {
        match self {
            Minor::Mode(def) => &def.name,
            Minor::Feature(def, _) => def.name,
        }
    }
}

fn mode_page(ed: &Editor, keys: &mut describe::KeyNames<'_>, buffer: BufferId, view: ViewId) -> Option<Page> {
    let b = ed.buffers.get(buffer)?;
    let (mut local, mut global) = (Vec::new(), Vec::new());
    for mode in active_minors(ed, buffer) {
        let Some(def) = ed.reg.modes.get(mode) else {
            continue;
        };
        if def.kind == (ModeKind::Minor { global: true }) {
            global.push(Minor::Mode(def));
        } else {
            local.push(Minor::Mode(def));
        }
    }
    for (indicator, lighter) in indicators(ed, view) {
        if let Indicator::Feature(name) = indicator
            && let Some(def) = feature_lighter(ed, name).filter(|def| def.off.is_some())
        {
            local.push(Minor::Feature(def, lighter));
        }
    }
    local.sort_by(|a, b| a.name().cmp(b.name()));
    global.sort_by(|a, b| a.name().cmp(b.name()));
    let mut w = Writer::default();
    for note in buffer_notes(ed, buffer) {
        w.text(&note).blank();
    }
    if !local.is_empty() {
        let line = enabled_line("Minor mode", "enabled in this buffer", &local);
        w.line(&line).blank();
    }
    w.line(&format!("The major mode of {}:", b.name()));
    mode_section(ed, keys, &mut w, b.major);
    if !global.is_empty() {
        let line = enabled_line("Global minor mode", "enabled", &global);
        w.blank().line(&line);
    }
    if local.is_empty() && global.is_empty() {
        w.blank().line("No minor mode is on.");
    }
    for minor in local.iter().chain(&global) {
        w.blank();
        minor_section(ed, keys, &mut w, minor);
    }
    Some(w.page(&format!("modes of {}", b.name())))
}

fn enabled_line(what: &str, how: &str, modes: &[Minor<'_>]) -> String {
    let names: Vec<&str> = modes.iter().map(Minor::name).collect();
    let plural = if names.len() > 1 { "s" } else { "" };
    format!("{what}{plural} {how}: {}", names.join(" "))
}

fn minor_section(ed: &Editor, keys: &mut describe::KeyNames<'_>, w: &mut Writer, minor: &Minor<'_>) {
    match minor {
        Minor::Mode(def) => {
            let indicator = match def.lighter.as_deref().map(str::trim) {
                Some(lighter) if !lighter.is_empty() => format!("indicator {lighter}"),
                _ => String::from("no indicator"),
            };
            w.line(&format!("{} minor mode ({indicator}):", def.name));
            doc_text(keys, w, &def.doc);
            let entries = describe::bindings(ed, def.keymap);
            if !entries.is_empty() {
                w.blank();
                entries_section(ed, w, &entries);
            }
        }
        Minor::Feature(def, lighter) => feature_section(keys, w, *def, Some(lighter)),
    }
}

fn feature_section(
    keys: &mut describe::KeyNames<'_>,
    w: &mut Writer,
    def: LighterDef,
    lighter: Option<&str>,
) {
    let indicator = lighter.map_or_else(|| String::from("no indicator"), |l| format!("indicator {l}"));
    let what = if def.off.is_some() { " minor mode" } else { "" };
    w.line(&format!("{}{what} ({indicator}):", def.name));
    doc_text(keys, w, def.doc);
}

fn doc_text(keys: &mut describe::KeyNames<'_>, w: &mut Writer, doc: &str) {
    if doc.is_empty() {
        w.line("No documentation.");
    } else {
        w.doc(&keys.substitute(doc));
    }
}

fn describe_minor_mode(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let name = match args.get(0) {
            Some(ArgValue::Text(name) | ArgValue::Value(Value::Str(name))) => Arc::clone(name),
            _ => {
                let choices = core.read(|r| annotate::minor_modes(r.editor(), inv.view))?;
                read_choice(&core, &inv, "Minor mode: ", choices).await?
            }
        };
        let view = inv.view;
        let target = HelpTarget::new(HelpKind::MinorMode, Arc::clone(&name));
        let again: Again = Rc::new(move |core| target_page(core, &target, view));
        pages::show_made(&core, view, again, || {
            CmdError::user(format!("No minor mode named {name}"))
        })
    })
}

fn minor_mode_page(ed: &Editor, keys: &mut describe::KeyNames<'_>, view: ViewId, name: &str) -> Option<Page> {
    let mut w = Writer::default();
    let mode = ed
        .reg
        .modes
        .id(name)
        .and_then(|mode| ed.reg.modes.get(mode))
        .filter(|def| !def.is_major());
    if let Some(def) = mode {
        minor_section(ed, keys, &mut w, &Minor::Mode(def));
    } else {
        let def = feature_lighter(ed, name)?;
        let shown = indicators(ed, view)
            .into_iter()
            .find(|(indicator, _)| *indicator == Indicator::Feature(def.name))
            .map(|(_, lighter)| lighter);
        feature_section(keys, &mut w, def, shown.as_deref());
    }
    Some(w.page(&format!("minor mode {name}")))
}

fn describe_bindings(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let view = inv.view;
        let page = core.read(|r| bindings_page(r, &core, view))?;
        let again: Again = Rc::new(move |core| core.read(|r| bindings_page(r, core, view)).ok());
        core.update(|cx| pages::show_again(cx, inv.view, page, again))?
    })
}

fn bindings_page(rcx: &ReadCx<'_>, core: &AsyncCx, view: ViewId) -> Page {
    let ed = rcx.editor();
    let mut w = Writer::default();
    w.line("Key bindings here, the layer that wins a key first (a key opens its page, with the line that rebinds it):");
    for layer in resolve::layers(rcx, core, view) {
        let entries = describe::bindings(ed, layer.keymap);
        if entries.is_empty() {
            continue;
        }
        w.blank().line(&format!(
            "{} (priority {}):",
            binding_layer(ed, &layer),
            layer.priority
        ));
        if let Some(map) = layer_map(ed, &layer) {
            w.line(&format!(
                "  Rebind one in init.lua: {}",
                set_binding_line(map, "KEYS", &lua_string("COMMAND"))
            ));
        }
        entries_lines(ed, &mut w, &entries, true);
    }
    w.page("bindings")
}

fn show_unbound(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (view, page) = core.read(|r| {
            let prompt = inv.prompt.and_then(|id| r.editor().prompts.get(id));
            let view = prompt.map_or(inv.view, |p| p.view);
            (view, unbound_page(r, &core, view))
        })?;
        let again: Again = Rc::new(move |core| {
            core.read(|r| {
                r.editor().views.get(view)?;
                Some(unbound_page(r, core, view))
            })
            .ok()?
        });
        core.update(|cx| pages::show_again(cx, view, page, again))?
    })
}

fn unbound_page(r: &ReadCx<'_>, core: &AsyncCx, view: ViewId) -> Page {
    let ed = r.editor();
    let mut w = Writer::default();
    let mut keys = describe::KeyNames::live(r, core, view);
    let names = source::unbound(r, core, view);
    w.line(&format!(
        "{} commands have no key here: {} runs them, and ned.keys.set(map, keys, command) in init.lua binds one.",
        names.len(),
        keys.key("command.execute")
    ))
    .blank();
    let width = names.iter().map(|name| name.len()).max().unwrap_or(0);
    for name in &names {
        let doc = ed
            .reg
            .commands
            .id(name)
            .and_then(|id| ed.reg.commands.get(id))
            .map(|def| {
                keys.substitute(def.doc.lines().next().unwrap_or_default())
                    .into_owned()
            })
            .unwrap_or_default();
        w.line(&format!("  {name:width$}  {doc}"));
    }
    w.page("unbound keys")
}

fn show_reference(core: AsyncCx, _inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let menus = where_is::every(&core);
        let page = core.read(|r| reference_page(r, &core, &menus))?;
        let again: Again = Rc::new(|core| {
            let menus = where_is::every(core);
            core.read(|r| reference_page(r, core, &menus)).ok()
        });
        core.update(|cx| pages::show_reference(cx, page, again))?
    })
}

fn reference_page(rcx: &ReadCx<'_>, core: &AsyncCx, menus: &[Rc<MenuSpec>]) -> Page {
    let mut w = Writer::default();
    for line in source::reference(rcx, core, menus).lines() {
        w.line(line);
    }
    w.page(&format!("keys {}", source::active_scheme(rcx.editor())))
}

fn where_is(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let id = command_of(&core, &inv, &args, "Where is command: ").await?;
        let menus = where_is::every(&core);
        let message = core.read(|r| {
            let ed = r.editor();
            let name = ed.reg.commands.get(id).map_or("", |d| &d.name).to_owned();
            let found = describe::where_is_with(r, &core, inv.view, id, lookup_opts(ed));
            let keys: Vec<String> = found
                .placements
                .iter()
                .map(|place| place.keys.to_string())
                .collect();
            let (_, in_menus) = menu_keys(r, &core, inv.view, &menus, &name, None);
            where_is_message(&name, &keys, &in_menus, &major_off_note(ed, found.major_off))
        })?;
        core.update(|cx| cx.editor().message(message))?;
        Ok(())
    })
}

fn where_is_message(name: &str, keys: &[String], menus: &[MenuKeys], off: &str) -> String {
    let mut places = Vec::new();
    if !keys.is_empty() {
        places.push(format!("on {}", keys.join(", ")));
    }
    places.extend(menus.iter().map(|menu| format!("in {}", menu.text())));
    if places.is_empty() {
        format!("{name} is not on any key{off}")
    } else {
        format!("{name} is {}{off}", places.join("; "))
    }
}

fn describe_face(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let choices = core.update(|cx| annotate::faces(cx.editor()))?;
        let name = read_choice(&core, &inv, "Describe face: ", choices).await?;
        let target = HelpTarget::new(HelpKind::Face, Arc::clone(&name));
        let view = inv.view;
        let again: Again = Rc::new(move |core| target_page(core, &target, view));
        pages::show_made(&core, inv.view, again, || {
            CmdError::user(format!("No face named {name}"))
        })
    })
}

fn describe_keymap(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let view = inv.view;
        let choices = core.read(|r| {
            let mut keys = describe::KeyNames::live(r, &core, view);
            annotate::keymaps(r.editor(), &mut keys)
        })?;
        let name = read_choice(&core, &inv, "Describe keymap: ", choices).await?;
        let target = HelpTarget::new(HelpKind::Keymap, Arc::clone(&name));
        let again: Again = Rc::new(move |core| target_page(core, &target, view));
        pages::show_made(&core, view, again, || {
            CmdError::user(format!("No keymap named {name}"))
        })
    })
}

/// Only the last key carries the command. For undefined sequences, use the
/// window's prefix bindings to find where the sequence ends.
fn lossage_page(ed: &Editor, view: ViewId) -> Page {
    let mut w = Writer::default();
    w.line(&format!(
        "The last {} keys, oldest first, each sequence with the command it ran:",
        lossage::CAPACITY
    ));
    w.blank();
    let mut line = |keys: &[String], command: &str| {
        w.line(&format!(" {:<24} ;; {command}", keys.join(" ")));
    };
    let mut pending: Vec<Key> = Vec::new();
    let mut keys: Vec<String> = Vec::new();
    for stroke in lossage::recent(ed) {
        match stroke.typed {
            Typed::Key(key) => {
                keys.push(key.to_string());
                pending.push(key);
            }
            Typed::Text(text) => keys.push(text.into_string()),
        }
        let ends = match stroke.command {
            Some(id) => Some(ed.reg.commands.get(id).map_or("?", |d| &*d.name)),
            None if pending.is_empty() => Some("undefined"),
            None => {
                let found = resolve::lookup_in(ed, view, &pending, LookupOpts::default());
                (found.outcome != Outcome::Prefix).then_some("undefined")
            }
        };
        if let Some(command) = ends {
            line(&keys, command);
            keys.clear();
            pending.clear();
        }
    }
    if !keys.is_empty() {
        line(&keys, "");
    }
    w.page("lossage")
}

fn show_lossage(cx: &mut ned_core::cx::Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let page = lossage_page(cx.editor(), inv.view);
    pages::show(cx, page)
}

fn startup_page(ed: &Editor) -> Page {
    let mut w = Writer::default();
    w.line("Startup report").blank();
    w.line("The load units' reports:");
    let mut reported = false;
    for line in ed.messages.lines().filter(|line| line.starts_with("[ned][")) {
        w.line(&format!("  {line}"));
        reported = true;
    }
    if !reported {
        w.line("  (none: no configuration file ran)");
    }
    let mut units: Vec<&str> = ed.units.names().collect();
    units.sort_unstable();
    w.blank()
        .line(&format!("The load units open now: {}.", units.join(", ")));
    w.page("startup report")
}

fn startup_report(cx: &mut ned_core::cx::Cx<'_>, _inv: &Invocation, _args: &Args) -> CmdResult {
    let page = startup_page(cx.editor());
    pages::show(cx, page)
}

pub(crate) fn target_page(core: &AsyncCx, target: &HelpTarget, view: ViewId) -> Option<Page> {
    let name = &*target.name;
    let extended = |page: Option<Page>| {
        let page = page?;
        core.read(|r| {
            page::extend(
                r.editor(),
                &mut describe::KeyNames::live(r, core, view),
                page,
                name,
            )
        })
        .ok()
    };
    match target.kind {
        HelpKind::Command => {
            let id = core.read(|r| r.editor().reg.commands.id(name)).ok()??;
            command_page_now(core, view, id)
        }
        HelpKind::Option => extended(
            core.read(|r| {
                let ed = r.editor();
                option_page(
                    ed,
                    &mut describe::KeyNames::live(r, core, view),
                    ed.reg.options.id(name)?,
                    view,
                )
            })
            .ok()?,
        ),
        HelpKind::Key => {
            let keys = parse_keys(name).ok()?;
            let menus = where_is::every(core);
            core.read(|r| key_page(r, core, view, &keys, &menus, false)).ok()
        }
        HelpKind::Face => extended(core.update(|cx| face_page(cx.editor(), name)).ok()?),
        HelpKind::Mode => extended(
            core.read(|r| {
                mode_page_named(
                    r.editor(),
                    &mut describe::KeyNames::live(r, core, view),
                    view,
                    name,
                )
            })
            .ok()?,
        ),
        HelpKind::Keymap => core.read(|r| keymap_page(r, core, view, name)).ok()?,
        HelpKind::MinorMode => extended(
            core.read(|r| {
                minor_mode_page(
                    r.editor(),
                    &mut describe::KeyNames::live(r, core, view),
                    view,
                    name,
                )
            })
            .ok()?,
        ),
        HelpKind::Symbol => name_page(core, view, name),
        HelpKind::Package => core.read(|r| guide::package_page(r.editor(), name)).ok()?,
        HelpKind::Function | HelpKind::Guide | HelpKind::Example => core
            .read(|r| {
                page::guide_kinds_page(r.editor(), &mut describe::KeyNames::live(r, core, view), target)
                    .flatten()
            })
            .ok()?,
    }
}

fn target_text(core: &AsyncCx, target: &HelpTarget, view: ViewId) -> Option<String> {
    target_page(core, target, view).map(|page| page.text)
}

fn functions(ed: &Editor, keys: &mut describe::KeyNames<'_>) -> Vec<Choice> {
    let commands = ed
        .reg
        .commands
        .iter()
        .filter(|(_, def)| def.offered())
        .map(|(_, def)| {
            Choice::new(Arc::clone(&def.name), [Field::doc(keyed_summary(keys, &def.doc))])
                .with_help(HelpTarget::new(HelpKind::Command, Arc::clone(&def.name)))
        })
        .collect::<Vec<_>>();
    let lua = lua_api::functions().iter().map(|f| {
        Choice::new(f.name.as_str(), [Field::doc(keyed_summary(keys, &f.doc))])
            .with_help(HelpTarget::new(HelpKind::Function, f.name.as_str()))
    });
    let mut all: Vec<Choice> = commands.into_iter().chain(lua).collect();
    all.sort_by(|a, b| a.name.cmp(&b.name));
    all
}

fn describe_function(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let given = match args.get(0) {
            Some(ArgValue::Text(name) | ArgValue::Value(Value::Str(name))) => Some(Arc::clone(name)),
            _ => None,
        };
        let name = match given {
            Some(name) if lua_api::function(&name).is_some() => name,
            Some(_) => return describe_command(core, inv, args).await,
            None if args.get(0).is_some() => return describe_command(core, inv, args).await,
            None => {
                let choices =
                    core.read(|r| functions(r.editor(), &mut describe::KeyNames::live(r, &core, inv.view)))?;
                read_choice(&core, &inv, "Describe function: ", choices).await?
            }
        };
        let kind = if lua_api::function(&name).is_some() {
            HelpKind::Function
        } else {
            HelpKind::Command
        };
        let view = inv.view;
        let target = HelpTarget::new(kind, name);
        let again: Again = Rc::new(move |core| target_page(core, &target, view));
        pages::show_made(&core, inv.view, again, || CmdError::user("No such function"))
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    define_help_pages(reg, target_text);
    let commands = [
        (
            "help.describe_key",
            "Press a key sequence to see what it runs here and where it was bound.",
            Handler::Async(describe_key),
        ),
        (
            "help.describe_key_briefly",
            "Show the next key sequence's command in the echo area.",
            Handler::Async(describe_key_briefly),
        ),
        (
            "help.describe_function",
            "Look up a command or Lua function such as `ned.keymap.set`.",
            Handler::Async(describe_function),
        ),
        (
            "help.describe_option",
            "Show what an option does, its type, its current value and where it was set.",
            Handler::Async(describe_option),
        ),
        (
            "help.describe_mode",
            "Describe the major and minor modes of this buffer.",
            Handler::Async(describe_mode),
        ),
        (
            DESCRIBE_MINOR_MODE,
            "Show what a minor mode does and which keys it binds. You can also enter its modeline label.",
            Handler::Async(describe_minor_mode),
        ),
        (
            "help.describe_bindings",
            "List the keys that work here, grouped by where they are bound.",
            Handler::Async(describe_bindings),
        ),
        (
            "help.where_is",
            "Find the keys that run a command here.",
            Handler::Async(where_is),
        ),
        (
            "help.describe_face",
            "Show the current colours and text style of a face.",
            Handler::Async(describe_face),
        ),
    ];
    for (name, doc, handler) in commands {
        reg.command(CommandDef::anywhere(name, doc, handler))?;
    }
    reg.command(
        CommandDef::anywhere(
            "help.describe_command",
            "Show what a command does, where it comes from and which keys run it in each keymap.",
            Handler::Async(describe_command),
        )
        .with_flags(CmdFlags::LAUNCHER),
    )?;
    reg.command(CommandDef::anywhere(
        "help.describe_keymap",
        "List the bindings of a keymap.",
        Handler::Async(describe_keymap),
    ))?;
    reg.command(CommandDef::anywhere(
        "keys.unbound",
        "List commands available through `\\[command.execute]` that have no shortcut here.",
        Handler::Async(show_unbound),
    ))?;
    reg.command(CommandDef::anywhere(
        "keys.reference",
        "List every binding in the current key scheme, including its source file and line number.",
        Handler::Async(show_reference),
    ))?;
    reg.command(CommandDef::anywhere(
        "help.lossage",
        "Show the last keys typed and the commands they ran.",
        Handler::Sync(show_lossage),
    ))?;
    reg.command(CommandDef::anywhere(
        "startup.report",
        "Show startup errors and how long each part of startup took.",
        Handler::Sync(startup_report),
    ))?;
    Ok(())
}
