// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! The settings menu `settings.menu` and the key scheme `keys.scheme`.
//! Lua defines the rows in `runtime/lua/ned/keys/settings.lua`. Omit options until their packages load.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::io;
use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use futures_util::lock::Mutex;
use ned_base::cpu_pool::Prio;
use ned_base::{BufferId, CancelToken, OptionId, SubId, UnitId, ViewId};
use ned_core::AsyncCx;
use ned_core::buffer::{BufferFlags, BufferKind, BufferSpec};
use ned_core::command::{
    ArgSpec, ArgValue, Args, Choice, CmdError, CmdResult, CommandDef, Handler, Initial, Invocation,
    SourceSpec,
};
use ned_core::cx::{Cx, ReadCx};
use ned_core::edit::open_tx::{Caps, Origin};
use ned_core::editor::{Editor, StartupInfo};
use ned_core::event::{EventKind, Scope, Subscription};
use ned_core::files::visit;
use ned_core::help::{
    HelpKind, HelpTarget, PackageSettings, SETTINGS_FILE, SavedSettings, SettingChange, SettingsBaseline,
    VERSION_KEY, keyed_summary, save_settings,
};
use ned_core::keymap::describe::KeyNames;
use ned_core::keymap::source::is_scheme_name;
use ned_core::menu::engine::MENU_ROWS;
use ned_core::menu::settings::{self, Column, Row, SettingsMenu};
use ned_core::menu::spec::{Spans, VALUE_FACE, VALUE_INACTIVE_FACE};
use ned_core::menu::{self, Group, MenuSpec, Suffix, SuffixAction};
use ned_core::mode::activate::set_major_for_display;
use ned_core::option::def::{OptionDef, ScopeMask, default_of, live};
use ned_core::option::literal::{parse_toml, toml_key, toml_value};
use ned_core::option::provenance::{Provenance, Source};
use ned_core::option::scope::OptScope;
use ned_core::option::{AUTO, IntUnit, OptType, OptionError, SetRequest, opt, store};
use ned_core::prompt::annotation::Field;
use ned_core::prompt::{self, Asker};
use ned_core::redisplay::frame_layout::echo_text_cols;
use ned_core::registry::{OwnerClass, RegisterError, Registrar};
use ned_core::runtime::TaskScope;
use ned_core::session::recipe::{value_from_json, value_to_json};
use ned_core::unit::{PackageId, PackageUnits};
use ned_core::value::{Callback, ScriptError, ScriptFn, ScriptTask, SourceLoc, Value};
use ned_core::view::float::card_cols;
use ned_core::view::frame::metrics_of;
use ned_core::view::ops;
use ned_core::view::view::{LINE_NUMBERS, NO_NUMBERS, RELATIVE_NUMBERS};
use ned_platform::dirs::Dirs;
use ned_platform::fs::{Bytes, SaveRequest};
use ned_text::Text;
use serde_json::{Value as Json, json};

use crate::font_select;
use crate::help::example;
use crate::help::pages::{option_value_text, value_text};

ned_core::declare_options! {
    /// Choose a shipped or personal key scheme by name. Store personal schemes in
    /// `~/.config/ned/keys/NAME.lua`. Use `\[keys.export]` to write one.
    pub SCHEME: Arc<str> = "keys.scheme", default Arc::from("emacs"), scopes GLOBAL, flags PERSIST,
        example Arc::from("ned-adv360"), apply check_scheme;
}

/// `ned.layouts` follows the option and checks whether the scheme exists when switching.
fn check_scheme(_cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let name = args.first().and_then(Value::as_str).unwrap_or_default();
    if is_scheme_name(name) {
        return Ok(Value::Nil);
    }
    Err(CmdError::user(format!(
        "No key scheme {name}: a scheme is named like its file, ~/.config/ned/keys/NAME.lua"
    )))
}

const SCHEMES_PROBE: &str = "return ned.keys.schemes()";

/// Listing key schemes runs Lua, so release the editor borrow before calling the script host.
async fn named_choices(core: &AsyncCx, name: &str, ty: Option<&OptType>) -> Option<SourceSpec> {
    if ty.is_some_and(|ty| font_select::is_family_option(name, ty)) {
        return Some(font_select::family_source(name));
    }
    if name != SCHEME.name {
        return None;
    }
    let host = core.read(|r| r.editor().reg.hooks.script_host.clone()).ok()??;
    match host.eval(core, SCHEME.name, SCHEMES_PROBE).ok()? {
        Value::List(names) => Some(SourceSpec::Static(
            names.iter().filter_map(|v| v.as_str().map(Arc::from)).collect(),
        )),
        _ => None,
    }
}

pub const MENU: &str = "settings";
const MENU_COMMAND: &str = "settings.menu";

const CHANGE: &str = "settings.change";

pub const OPTIONS_PAGE: &str = "settings.options";

pub const FEW_CHOICES: usize = 4;

/// The menu coverage check requires a reason for each omitted global boolean or small choice.
pub const UNLISTED: &[(&str, &str)] = &[
    (
        "frame.maximized",
        "a frame keeps its own once a window manager's rule or the user maximizes its window; the global \
         value only starts new frames",
    ),
    (
        "modeline.show_state",
        "auto follows the key scheme and its initial states. The mode line menu already offers \
         modeline.state_style to hide the indicator",
    ),
];

fn flipped_often(def: &OptionDef) -> bool {
    match &def.ty {
        OptType::Bool => true,
        OptType::Enum(values) => values.len() <= FEW_CHOICES,
        _ => false,
    }
}

pub fn unlisted(ed: &Editor) -> Vec<Arc<str>> {
    let menus: Vec<_> = settings::menus(ed).collect();
    let listed: std::collections::HashSet<&str> = menus
        .iter()
        .flat_map(|menu| menu.rows())
        .filter_map(Row::option_name)
        .collect();
    let mut missing: Vec<Arc<str>> = ed
        .reg
        .options
        .iter()
        .filter_map(|(id, def)| live(ed, id).map(|_| def))
        .filter(|def| def.scopes.contains(ScopeMask::GLOBAL) && flipped_often(def))
        .map(|def| Arc::clone(&def.name))
        .filter(|name| !listed.contains(&**name) && !UNLISTED.iter().any(|(n, _)| *n == &**name))
        .collect();
    missing.sort();
    missing
}

/// A menu choice. Session commands can change the live value without changing what Save writes.
#[derive(Clone, Debug)]
struct Edit {
    id: OptionId,
    owner: Option<Owner>,
    write: Option<store::Registration>,
    /// Merge tables against what the menu saw before the first edit, even across reloads.
    previous: Option<Value>,
    /// Undo returns to the current configuration, which can change independently of the file.
    before: Value,
    /// A scheme or load unit withdraws its own write by its exact provenance.
    origin: Option<Provenance>,
    value: Value,
    state: EditState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EditState {
    Pending,
    Writing,
    /// Keep the revert until we know which value reached the file.
    RevertedDuringWrite,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Owner {
    Unit(Arc<str>),
    Package(Arc<PackageId>),
}

fn owner(ed: &Editor, unit: UnitId) -> Option<Owner> {
    if let Some(package) = ed.ext.get::<PackageUnits>().and_then(|p| p.0.get(&unit)) {
        return Some(Owner::Package(Arc::clone(package)));
    }
    ed.units.get(unit).map(|u| Owner::Unit(Arc::clone(&u.name)))
}

impl Edit {
    fn new(ed: &Editor, def: &OptionDef, before: Value) -> Self {
        Self {
            id: def.id,
            owner: owner(ed, def.owner),
            write: None,
            previous: table_before(&before),
            value: before.clone(),
            before,
            origin: global_origin(ed, def.id),
            state: EditState::Pending,
        }
    }

    fn apply(&mut self, cx: &mut Cx<'_>) -> Result<store::Pending, OptionError> {
        let request = SetRequest {
            option: self.id,
            scope: OptScope::Global,
            value: Some(self.value.clone()),
            source: Source::Session,
        };
        let (pending, write) = store::register(cx, request, None)?;
        self.write = Some(write);
        Ok(pending)
    }

    fn inherited(&self) -> bool {
        self.origin.as_ref().is_none_or(|p| p.source == Source::Scheme)
    }
}

fn table_before(value: &Value) -> Option<Value> {
    matches!(value, Value::Map(_)).then(|| value.clone())
}

type Layouts = HashMap<Arc<str>, (Rc<SettingsMenu>, Vec<Column>)>;

#[derive(Debug, Default)]
struct Settings {
    /// By name so a new definition after reload can take over the edit.
    edits: BTreeMap<Arc<str>, Edit>,
    /// Defaults restored by the menu that the current layout never got to register.
    restored: BTreeSet<OptionId>,
    write: Rc<Mutex<()>>,
    /// A load unit can override the saved value again at startup.
    by_code: HashMap<OptionId, String>,
    unit: Option<UnitId>,
    card: Option<Card>,
    /// Freeze use counts while the menu is open so rows stay under the pointer.
    order: BTreeMap<String, u64>,
    /// A longer value or Save label must not move a live key into More.
    layouts: Layouts,
    /// A page opened by name must also rebuild discarded menus.
    dropped: bool,
    /// If edited rows fail to load, key dispatch must use the original rows too.
    unedited: HashSet<Arc<str>>,
    /// Redefining a page under the same name invalidates the previous check of its edits.
    checked: HashMap<Arc<str>, Rc<SettingsMenu>>,
}

fn option_id(ed: &Editor, name: &str) -> Option<OptionId> {
    ed.reg
        .options
        .id(name)
        .filter(|id| live(ed, *id).is_some_and(|def| def.scopes.contains(ScopeMask::GLOBAL)))
}

fn global_value(ed: &Editor, id: OptionId) -> Value {
    store::effective(ed, id, &OptScope::Global)
}

fn scheme_default<'a>(options: Option<&'a Value>, name: &str) -> Option<&'a Value> {
    let Value::Map(values) = options? else { return None };
    values.get(name)
}

/// The same live edits supply the save count and the file.
fn pending(ed: &Editor) -> impl Iterator<Item = (&OptionDef, &Edit)> {
    ed.ext.get::<Settings>().into_iter().flat_map(move |s| {
        s.edits
            .values()
            .filter(|edit| edit.state != EditState::RevertedDuringWrite)
            .filter_map(move |edit| Some((live(ed, edit.id)?, edit)))
    })
}

fn pending_edit(ed: &Editor, id: OptionId) -> Option<&Edit> {
    live(ed, id)
        .and_then(|def| ed.ext.get::<Settings>()?.edits.get(&def.name))
        .filter(|edit| edit.id == id && edit.state != EditState::RevertedDuringWrite)
}

/// A starred row shows what Save will write even if a session command changed the live value.
fn menu_value(ed: &Editor, id: OptionId) -> Value {
    pending_edit(ed, id).map_or_else(|| global_value(ed, id), |edit| edit.value.clone())
}

/// A rejected table has no live entry. Keep its fields in the prompt and in the
/// merge base so deleting a bad field (even the last one) reaches the file.
fn rejected_table(ed: &Editor, id: OptionId) -> Option<Value> {
    let def = live(ed, id)?;
    if !matches!(def.ty, OptType::Map(_)) || pending_edit(ed, id).is_some() {
        return None;
    }
    let saved = ed.ext.get::<SettingsBaseline>()?;
    saved.rejected_tables.get(def.name.as_ref())?;
    saved.get(&def.name).map(value_from_json)
}

/// Both entry points edit the value that Save will write, including an unsaved
/// table that a later session command has temporarily overridden.
fn value_to_edit(ed: &Editor, id: OptionId) -> Value {
    rejected_table(ed, id).unwrap_or_else(|| menu_value(ed, id))
}

fn code_location(ed: &Editor, id: OptionId) -> Option<String> {
    if !store::held_by_unit(ed, id, &OptScope::Global) {
        return None;
    }
    match global_origin(ed, id)?.source {
        source @ Source::Unit { .. } => source.location(),
        _ => None,
    }
}

fn global_origin(ed: &Editor, id: OptionId) -> Option<Provenance> {
    store::held(ed, id, &OptScope::Global).map(|(_, p)| p)
}

fn set_by_code(ed: &Editor, id: OptionId) -> String {
    code_location(ed, id)
        .map(|at| format!("  ({at})"))
        .unwrap_or_default()
}

/// Face ranges use byte offsets in the row description.
type Runs = Vec<(Range<u32>, Arc<str>)>;

const UNSAVED_FACE: &str = "warning";

fn push_run(desc: &mut String, spans: &mut Runs, text: &str, face: Option<&str>) {
    let start = u32::try_from(desc.len()).unwrap_or(u32::MAX);
    desc.push_str(text);
    let end = u32::try_from(desc.len()).unwrap_or(u32::MAX);
    if let Some(face) = face
        && start < end
    {
        spans.push((start..end, Arc::from(face)));
    }
}

/// Skip menus already in `inside` to break cycles while describing rows.
fn describe_row(ed: &Editor, row: &Row, inside: &mut Vec<Arc<str>>) -> Option<(String, Runs)> {
    let mut desc = String::new();
    let mut spans = Runs::new();
    match row {
        Row::Option { option, label, .. } => {
            let id = option_id(ed, option)?;
            let def = live(ed, id)?;
            let value = match (menu_value(ed, id), &def.ty) {
                (Value::Bool(true), _) => "on".to_owned(),
                (Value::Bool(false), _) => "off".to_owned(),
                (Value::Str(name), OptType::Enum(_)) => name.to_string(),
                (other, _) => option_value_text(def, &other),
            };
            push_run(&mut desc, &mut spans, &format!("{label} "), None);
            push_run(&mut desc, &mut spans, &value, Some(VALUE_FACE));
            if pending_edit(ed, id).is_some() {
                push_run(&mut desc, &mut spans, " *", Some(UNSAVED_FACE));
            }
            push_run(&mut desc, &mut spans, &set_by_code(ed, id), None);
        }
        Row::Choice {
            option,
            value,
            label,
            value_label,
            ..
        } => {
            let id = option_id(ed, option)?;
            push_run(&mut desc, &mut spans, &format!("{label} "), None);
            let chosen = menu_value(ed, id).as_str() == Some(&**value);
            if chosen {
                push_run(&mut desc, &mut spans, "[", None);
                push_run(&mut desc, &mut spans, value_label, Some(VALUE_FACE));
                push_run(&mut desc, &mut spans, "]", None);
                if pending_edit(ed, id).is_some() {
                    push_run(&mut desc, &mut spans, " *", Some(UNSAVED_FACE));
                }
            } else {
                push_run(&mut desc, &mut spans, " ", None);
                push_run(&mut desc, &mut spans, value_label, Some(VALUE_INACTIVE_FACE));
                push_run(&mut desc, &mut spans, " ", None);
            }
        }
        Row::Menu { menu, label, .. } => {
            if inside.contains(menu) {
                return None;
            }
            let Some(sub) = settings::find(ed, menu) else {
                let linked = inside.last().is_some_and(|name| menu::edit::applies(ed, name));
                return (linked || menu::engine::spec(ed, menu).is_some())
                    .then(|| (label.to_string(), spans));
            };
            inside.push(Arc::clone(menu));
            let shown = sub.rows().any(|row| describe_row(ed, row, inside).is_some());
            inside.pop();
            if !shown {
                return None;
            }
            desc.push_str(label);
        }
        Row::Command { command, label, .. } => {
            if &**command == "settings.save" {
                desc = save_label(ed, label);
            } else {
                desc.push_str(label);
            }
        }
    }
    Some((desc, spans))
}

fn save_label(ed: &Editor, label: &str) -> String {
    let count = pending(ed).count();
    if count == 0 {
        label.to_owned()
    } else {
        format!("{label} ({count} unsaved *)")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Card {
    width: usize,
    rows: usize,
}

impl Card {
    const UNBOUNDED: Card = Card {
        width: usize::MAX,
        rows: usize::MAX,
    };

    /// Keep card dimensions in sync with the menu engine.
    fn now(cx: &mut Cx<'_>) -> Card {
        let Some(frame) = cx.editor().focused_frame() else {
            return Card::UNBOUNDED;
        };
        let metrics = metrics_of(cx, frame);
        let ed = cx.editor();
        let Some(f) = ed.frames.get(frame) else {
            return Card::UNBOUNDED;
        };
        let width = usize::try_from(card_cols(echo_text_cols(f, &metrics))).unwrap_or(usize::MAX);
        let (_, frame_rows) = f.cells(&metrics);
        let most = opt(ed, MENU_ROWS, BufferId::default(), ViewId::default());
        let rows = usize::try_from(most.min(frame_rows / 2)).unwrap_or(usize::MAX);
        Card { width, rows }
    }
}

fn page_row(ed: &Editor, namespace: &str, menu: &str) -> Option<Row> {
    let page = format!("{OPTIONS_PAGE}.{namespace}");
    if menu == page || menu == OPTIONS_PAGE {
        return None;
    }
    let index = settings::find(ed, OPTIONS_PAGE)?;
    index
        .rows()
        .find(|row| matches!(row, Row::Menu { menu, .. } if **menu == *page))
        .cloned()
}

fn row_suffix(row: &Row) -> Suffix {
    let action = match row {
        Row::Option { .. } | Row::Choice { .. } => SuffixAction::Command(Arc::from(CHANGE)),
        Row::Menu { menu, .. } => SuffixAction::Menu(Arc::clone(menu)),
        Row::Command { command, .. } => SuffixAction::Command(Arc::clone(command)),
    };
    let (id, detail) = row.identity();
    Suffix {
        id: Arc::clone(id),
        key: Arc::from(row.key()),
        desc: Arc::clone(row.text()),
        action,
        detail,
        stay: !matches!(row, Row::Command { stay: false, .. }),
        when: None,
        inapt: None,
    }
}

fn template(ed: &Editor, menu: &SettingsMenu) -> MenuSpec {
    let mut spec = MenuSpec::new(&menu.name, &menu.title);
    spec.source = Arc::clone(&menu.source);
    spec.detail = menu.detail;
    if menu.computed {
        spec.computed_keys = menu
            .rows()
            .filter(|r| matches!(r, Row::Choice { .. }))
            .map(|r| Arc::clone(r.identity().0))
            .collect();
    }
    spec.groups = menu
        .columns
        .iter()
        .map(|column| Group {
            title: Arc::clone(&column.title),
            when: None,
            inapt: None,
            suffixes: column.rows.iter().map(row_suffix).collect(),
        })
        .collect();
    let pages = settings::pages(menu, &|ns| page_row(ed, ns, &menu.name));
    if !pages.is_empty() {
        spec.groups.push(Group {
            title: Arc::from(settings::MORE),
            when: None,
            inapt: None,
            suffixes: pages
                .iter()
                .map(|(_, row)| row_suffix(&overflow_row(menu, row.clone())))
                .collect(),
        });
    }
    spec
}

fn overflow_row(menu: &SettingsMenu, row: Row) -> Row {
    let id = Arc::clone(row.identity().0);
    if menu.rows().any(|r| r.identity().0 == &id) {
        let detail = row.identity().1;
        row.identify(Some(Arc::from(format!("more:{id}"))), detail)
    } else {
        row
    }
}

fn open_submenu<'a>(
    core: &'a AsyncCx,
    _: &'a Invocation,
    name: &'a str,
) -> LocalBoxFuture<'a, Result<bool, CmdError>> {
    Box::pin(async move {
        core.update(|cx| {
            let ed = cx.editor();
            if settings::find(ed, name).is_none()
                || menu::top(ed).is_some_and(|m| settings::find(ed, &m.spec.name).is_some())
            {
                return Ok(false);
            }
            generate(cx)?;
            menu::open(cx, name)?;
            Ok(true)
        })?
    })
}

fn edits_changed(cx: &mut Cx<'_>, name: &str) {
    let ed = cx.editor();
    if settings::owner(ed, name).is_none() {
        return;
    }
    let open: Vec<_> = menu::engine::open_names(ed)
        .into_iter()
        .filter(|open| settings::owner(ed, open).is_some())
        .collect();
    if open.is_empty() {
        let state = ed.ext.get_or_default::<Settings>();
        if let Some(unit) = state.unit.take() {
            state.dropped = true;
            ned_core::unit::rollback(cx, unit);
        }
        return;
    }
    if let Err(error) = generate(cx) {
        cx.editor().message(error.to_string());
        return;
    }
    for name in open {
        menu::engine::refresh_open(cx, &name);
    }
}

fn rebuild(cx: &mut Cx<'_>, name: &str) -> bool {
    let ed = cx.editor();
    let dropped = ed.ext.get::<Settings>().is_some_and(|s| s.dropped);
    if !dropped || settings::owner(ed, name).is_none() {
        return false;
    }
    if let Err(error) = generate(cx) {
        cx.editor().message(error.to_string());
    }
    true
}

fn check_edits(ed: &mut Editor, menu: &Rc<SettingsMenu>) {
    let state = ed.ext.get_or_default::<Settings>();
    let same = state.checked.get(&menu.name).is_some_and(|m| Rc::ptr_eq(m, menu));
    state.checked.insert(Arc::clone(&menu.name), Rc::clone(menu));
    if same {
        menu::edit::prepare_generated(ed, &menu.name, |ed| template(ed, menu));
        return;
    }
    let spec = template(ed, menu);
    match spec.validate_ids() {
        Ok(()) => menu::edit::prepare(ed, &Rc::new(spec)),
        Err(error) => ed.message(error.to_string()),
    }
}

fn templates(core: &AsyncCx, name: Option<&str>) -> Result<Vec<MenuSpec>, CmdError> {
    Ok(core.read(|r| {
        let ed = r.editor();
        match name {
            Some(name) => settings::find(ed, name).iter().map(|m| template(ed, m)).collect(),
            None => settings::menus(ed).map(|m| template(ed, &m)).collect(),
        }
    })?)
}

// Row IDs survive reordering and key changes. Keep live values out of edited labels.
fn edited_row(menu: &SettingsMenu, suffix: Suffix) -> Option<Row> {
    let row = match &suffix.action {
        SuffixAction::Menu(name) => Row::menu(&suffix.key, name, &suffix.desc),
        SuffixAction::Command(cmd) if &**cmd == CHANGE => {
            match menu.rows().find(|r| r.identity().0 == &suffix.id) {
                Some(Row::Option { option, .. }) => Row::option(&suffix.key, option, &suffix.desc),
                Some(Row::Choice { option, value, .. }) => {
                    Row::choice(&suffix.key, option, value, &suffix.desc)
                }
                _ => Row::closing(&suffix.key, cmd, &suffix.desc),
            }
        }
        SuffixAction::Command(cmd) if suffix.stay => Row::command(&suffix.key, cmd, &suffix.desc),
        SuffixAction::Command(cmd) => Row::closing(&suffix.key, cmd, &suffix.desc),
        SuffixAction::Call(_) => return None,
    };
    Some(row.identify(Some(suffix.id), suffix.detail))
}

/// Applies edits before measuring columns. A page row only appears when its namespace overflows.
fn edited(ed: &Editor, menu: &SettingsMenu) -> (SettingsMenu, Vec<Row>) {
    let mut spec = template(ed, menu);
    let overflow: Vec<_> = spec
        .groups
        .get(menu.columns.len())
        .into_iter()
        .flat_map(|group| group.suffixes.iter().map(|s| Arc::clone(&s.id)))
        .collect();
    menu::edit::apply(ed, &mut spec);
    let mut pages = Vec::new();
    let mut columns = Vec::new();
    for (i, group) in spec.groups.into_iter().enumerate() {
        let mut rows: Vec<_> = group
            .suffixes
            .into_iter()
            .filter_map(|s| edited_row(menu, s))
            .collect();
        if i == menu.columns.len() && &*group.title == settings::MORE {
            (pages, rows) = rows.into_iter().partition(|r| overflow.contains(r.identity().0));
        }
        if !rows.is_empty() {
            columns.push(Column {
                title: group.title,
                rows,
            });
        }
    }
    let mut result = SettingsMenu::new(&menu.name, &menu.title, columns);
    result.detail = spec.detail;
    result.source = spec.source;
    (result, pages)
}

fn suffixes_of(ed: &Editor, menu: &SettingsMenu, column: &Column) -> Vec<(Suffix, Spans)> {
    column
        .rows
        .iter()
        .filter_map(|row| {
            let (desc, spans) = describe_row(ed, row, &mut vec![Arc::clone(&menu.name)])?;
            let mut suffix = row_suffix(row);
            suffix.desc = Arc::from(desc);
            Some((suffix, Spans::from(spans)))
        })
        .collect()
}

fn spec_from(ed: &Editor, menu: &SettingsMenu, columns: &[Column]) -> MenuSpec {
    let mut spec = MenuSpec::new(&menu.name, &menu.title);
    spec.help_command = Arc::from(MENU_COMMAND);
    spec.detail = menu.detail;
    spec.source = Arc::clone(&menu.source);
    let mut heading: Option<&Arc<str>> = None;
    for column in columns {
        let (suffixes, spans): (Vec<Suffix>, Vec<Spans>) = suffixes_of(ed, menu, column).into_iter().unzip();
        if !suffixes.is_empty() {
            let group = spec.groups.len();
            spec.spans.extend(
                spans
                    .into_iter()
                    .enumerate()
                    .filter(|(_, runs)| !runs.is_empty())
                    .map(|(i, runs)| ((group, i), runs)),
            );
            let title = if heading == Some(&column.title) {
                Arc::from("")
            } else {
                Arc::clone(&column.title)
            };
            heading = Some(&column.title);
            spec.groups.push(Group {
                title,
                suffixes,
                when: None,
                inapt: None,
            });
        }
    }
    spec
}

fn spec_of(
    ed: &Editor,
    original: Rc<SettingsMenu>,
    card: Card,
    uses: &BTreeMap<String, u64>,
    layouts: Option<&mut Layouts>,
) -> MenuSpec {
    let uses = |option: &str| uses.get(option).copied().unwrap_or(0);
    let edited =
        (layouts.is_some() && menu::edit::applies(ed, &original.name)).then(|| edited(ed, &original));
    let menu = edited.as_ref().map_or(&*original, |(menu, _)| menu);
    if let Some((old, columns)) = layouts.as_ref().and_then(|pages| pages.get(&menu.name))
        && Rc::ptr_eq(old, &original)
    {
        return spec_from(ed, menu, columns);
    }
    // Use the template's overflow ID to avoid a collision with a direct link to the same page.
    let page_of = |namespace: &str| {
        let page = overflow_row(&original, page_row(ed, namespace, &menu.name)?);
        match &edited {
            Some((_, pages)) => pages
                .iter()
                .find(|r| r.identity().0 == page.identity().0)
                .cloned(),
            None => Some(page),
        }
    };
    let rows_of = |columns: &[Column]| menu::engine::rows(&spec_from(ed, menu, columns), card.width);
    let columns = settings::arrange(menu, &uses, &page_of, card.rows, &rows_of);
    let spec = spec_from(ed, menu, &columns);
    if let Some(layouts) = layouts {
        layouts.insert(Arc::clone(&spec.name), (original, columns));
    }
    spec
}

fn generate(cx: &mut Cx<'_>) -> CmdResult {
    generate_for(cx, &[])
}

fn generate_for(cx: &mut Cx<'_>, open: &[Arc<str>]) -> CmdResult {
    let previous = cx.editor().ext.get_or_default::<Settings>().unit.take();
    if let Some(unit) = previous {
        ned_core::unit::rollback(cx, unit);
    }
    let card = Card::now(cx);
    let ed = cx.editor();
    let edited: Vec<Rc<SettingsMenu>> = settings::menus(ed)
        .filter(|menu| menu::edit::has_edits(ed, &menu.name))
        .collect();
    for menu in &edited {
        check_edits(ed, menu);
    }
    let state = ed.ext.get_or_default::<Settings>();
    let uses = std::mem::take(&mut state.order);
    let mut layouts = std::mem::take(&mut state.layouts);
    layouts.retain(|name, _| open.contains(name));
    let specs: Vec<MenuSpec> = settings::menus(ed)
        .map(|menu| spec_of(ed, menu, card, &uses, Some(&mut layouts)))
        .collect();
    let unit = ed.units.open("settings menus");
    let state = ed.ext.get_or_default::<Settings>();
    state.unit = Some(unit);
    state.layouts = layouts;
    state.card = Some(card);
    state.dropped = false;
    state.unedited.clear();
    let mut reg = Registrar::new(ed, unit, OwnerClass::Base);
    let mut defined = Ok(());
    for spec in specs {
        let name = Arc::clone(&spec.name);
        let edits = menu::edit::applies(reg.editor(), &name);
        // Invalid edits must leave the original page accessible.
        let result = match menu::engine::define_generated(&mut reg, spec) {
            Err(error) if edits => {
                let ed = reg.editor();
                ed.message(format!("{error}: menu {name} opens without its edits"));
                let state = ed.ext.get_or_default::<Settings>();
                state.layouts.remove(&name);
                state.unedited.insert(Arc::clone(&name));
                let unedited = settings::find(ed, &name).map(|menu| spec_of(ed, menu, card, &uses, None));
                unedited.map_or(Ok(()), |spec| menu::engine::define_generated(&mut reg, spec))
            }
            result => result,
        };
        if defined.is_ok() {
            defined = result.map_err(|e| CmdError::user(e.to_string()));
        }
    }
    reg.editor().ext.get_or_default::<Settings>().order = uses;
    defined
}

/// Refresh parent menus too so their save counts stay current.
fn refresh(cx: &mut Cx<'_>) -> CmdResult {
    let path = close_settings(cx);
    reopen(cx, &path)
}

/// Changing the font on the Display page can resize the menu itself.
fn relayout(cx: &mut Cx<'_>, _: &[Value]) -> Result<Value, CmdError> {
    let ed = cx.editor();
    let open = menu::top(ed).is_some_and(|m| settings::find(ed, &m.spec.name).is_some());
    let laid = ed.ext.get::<Settings>().and_then(|s| s.card);
    if open && laid != Some(Card::now(cx)) {
        let focus = menu::focus(cx.editor());
        refresh(cx)?;
        menu::refocus(cx, focus.as_ref());
    }
    Ok(Value::Nil)
}

impl Settings {
    fn record(&mut self, name: Arc<str>, mut edit: Edit) {
        if edit.value == edit.before {
            if edit.state == EditState::Pending {
                self.edits.remove(&name);
                return;
            }
            edit.state = EditState::RevertedDuringWrite;
        } else if edit.state == EditState::RevertedDuringWrite {
            edit.state = EditState::Writing;
        }
        self.edits.insert(name, edit);
    }
}

fn effective_default(def: &OptionDef, options: Option<&Value>) -> Value {
    scheme_default(options, &def.name).map_or_else(|| default_of(def), |v| def.normalize(v.clone()))
}

// A menu override masks the option while the layout withdraws its old default
// and installs the new ones. The new layout has no registration for that option.
struct SchemeChanged;

impl SchemeChanged {
    fn reconcile(core: &AsyncCx) -> CmdResult {
        let needed = core.read(|r| {
            r.editor()
                .ext
                .get::<Settings>()
                .is_some_and(|s| !s.restored.is_empty() || s.edits.values().any(Edit::inherited))
        })?;
        if !needed {
            return Ok(());
        }
        let scheme = crate::keymap_export::scheme_fields(core)?;
        let options = scheme.options.as_ref();
        core.update(|cx| {
            let ed = cx.editor();
            let settings = ed.ext.get_or_default::<Settings>();
            let mut edits = std::mem::take(&mut settings.edits);
            let restored = settings.restored.clone();
            for edit in edits.values_mut().filter(|edit| edit.inherited()) {
                let Some(def) = live(ed, edit.id) else { continue };
                edit.before = effective_default(def, options);
                edit.origin = (edit.before != default_of(def)).then(|| Provenance::now(Source::Scheme));
            }
            ed.ext.get_or_default::<Settings>().edits = edits;

            // An undo can reveal a default the layout skipped. Follow later
            // switches until a real setting or the registry default takes over.
            for id in restored {
                let ed = cx.editor();
                if global_origin(ed, id).is_none_or(|p| p.source != Source::Scheme)
                    || store::held_by_unit(ed, id, &OptScope::Global)
                {
                    ed.ext.get_or_default::<Settings>().restored.remove(&id);
                    continue;
                }
                let Some(def) = live(ed, id) else { continue };
                let default = effective_default(def, options);
                let value = (default != default_of(def)).then_some(default);
                let request = SetRequest {
                    option: id,
                    scope: OptScope::Global,
                    value,
                    source: Source::Scheme,
                };
                store::set_now(cx, request).map_err(|err| CmdError::user(err.to_string()))?;
            }
            Ok(())
        })?
    }
}

impl ScriptFn for SchemeChanged {
    fn call(&self, core: &AsyncCx, _: Vec<Value>) -> Result<Value, ScriptError> {
        Self::reconcile(core).map_err(|err| err.into_script(core.interrupt_key()))?;
        Ok(Value::Nil)
    }

    fn start(&self, core: &AsyncCx, args: Vec<Value>, _: CancelToken) -> ScriptTask {
        let core = core.clone();
        Box::pin(async move { SchemeChanged.call(&core, args) })
    }

    fn origin(&self) -> SourceLoc {
        SourceLoc::of(std::panic::Location::caller())
    }
}

async fn set_from_row(core: &AsyncCx, id: OptionId, value: Value) -> CmdResult {
    set(core, id, value).await?;
    core.update(|cx| {
        if let Some(name) = live(cx.editor(), id).map(|def| Arc::clone(&def.name)) {
            menu::history::count_use(&cx.services().store, &name);
        }
    })?;
    Ok(())
}

/// Apply globally without saving. Font and theme pickers share this path.
pub(crate) async fn set(core: &AsyncCx, id: OptionId, value: Value) -> CmdResult {
    SettingsBaseline::ensure(core).await?;
    let (name, mut edit, switching, by_code) = core
        .read(|r| {
            let ed = r.editor();
            let def = live(ed, id)?;
            let value = def.normalize(value);
            let current = global_value(ed, id);
            let switching = &*def.name == SCHEME.name && current != value;
            let mut edit = ed
                .ext
                .get::<Settings>()
                .and_then(|s| s.edits.get(&def.name))
                .filter(|edit| edit.id == id)
                .cloned()
                .unwrap_or_else(|| Edit::new(ed, def, rejected_table(ed, id).unwrap_or(current)));
            edit.value = value;
            Some((Arc::clone(&def.name), edit, switching, code_location(ed, id)))
        })?
        .ok_or_else(|| CmdError::user(OptionError::Unknown(Arc::from(format!("#{}", id.0))).to_string()))?;
    let reverting = edit.value == edit.before;
    if !reverting && edit.value == Value::Nil {
        let scheme = crate::keymap_export::scheme_fields(core)?;
        if !core.read(|r| {
            live(r.editor(), id).is_some_and(|def| removes_key(def, &edit.value, scheme.options.as_ref()))
        })? {
            return Err(CmdError::user(ned_store::settings_toml::NIL_ERROR));
        }
    }
    let previous = edit.write.take();
    let result = if reverting {
        let entry = edit.origin.clone().map(|p| (edit.before.clone(), p));
        core.update(|cx| store::reinstate(cx, id, OptScope::Global, entry))?
            .and_then(|pending| pending.result())
    } else {
        core.update(|cx| edit.apply(cx))?
            .and_then(|pending| pending.result())
    };
    result.map_err(|e| CmdError::user(e.to_string()))?;
    if switching {
        // The layout watcher rolls back a rejected switch and reports why.
        // Wait for publication without waiting for queued input to drain.
        core.services().core.published().await;
        if core.read(|r| global_value(r.editor(), id) != edit.value)? {
            if let Some(write) = edit.write.take() {
                core.update(|cx| write.withdraw(cx.editor()))?;
            }
            return Err(CmdError::Reported(Arc::from(format!(
                "cannot load {}",
                edit.value.as_str().unwrap_or_default()
            ))));
        }
    }
    core.update(|cx| {
        let ed = cx.editor();
        if let Some(write) = previous {
            write.withdraw(ed);
        }
        let revealed = reverting
            && edit.origin.as_ref().is_some_and(|p| p.source == Source::Scheme)
            && !store::held_by_unit(ed, id, &OptScope::Global);
        let settings = ed.ext.get_or_default::<Settings>();
        if let Some(at) = by_code {
            settings.by_code.insert(id, at);
        }
        if revealed {
            settings.restored.insert(id);
        } else {
            settings.restored.remove(&id);
        }
        settings.record(name, edit);
    })?;
    Ok(())
}

fn effective_menu(ed: &Editor, data: Rc<SettingsMenu>) -> Rc<SettingsMenu> {
    let fallback = ed
        .ext
        .get::<Settings>()
        .is_some_and(|s| s.unedited.contains(&data.name));
    if menu::edit::applies(ed, &data.name) && !fallback {
        Rc::new(edited(ed, &data).0)
    } else {
        data
    }
}

/// Dispatch, preview and the help of a suspended menu all take this row.
fn row_on(ed: &Editor, name: &str, key: &str) -> Option<Row> {
    let menu = effective_menu(ed, settings::find(ed, name)?);
    let keys = ned_display::parse_keys(key).ok()?;
    menu.rows()
        .find(|row| row.key() == key || ned_display::parse_keys(row.key()).is_ok_and(|k| k == keys))
        .cloned()
}

fn row_of(ed: &Editor, inv: &Invocation) -> Option<Row> {
    row_on(ed, &menu::top(ed)?.spec.name, &inv.keys.to_string())
}

fn range_note(ty: &OptType) -> Option<String> {
    match ty {
        OptType::Int { min, max } if *max != i64::MAX => Some(format!("{min}-{max}")),
        OptType::Number { min, max } if *max < f64::MAX => Some(format!("{min}-{max}")),
        OptType::OrFalse(inner) => range_note(inner).map(|range| format!("{range} or false")),
        _ => None,
    }
}

fn capitalized(label: &str) -> String {
    let mut chars = label.chars();
    chars
        .next()
        .map(|c| c.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

/// Sizes are entered in bytes even when the menu displays MiB.
fn prompt_label(label: &str, ty: Option<&OptType>, unit: IntUnit, current: Option<String>) -> String {
    let mut notes: Vec<_> = current.into_iter().collect();
    match ty {
        Some(OptType::FrameSize) => notes.push("width x height, e.g. 1200x800, or empty".to_owned()),
        Some(OptType::List(_)) => notes.push("JSON array".to_owned()),
        Some(OptType::Map(_)) => notes.push("name = value, …".to_owned()),
        Some(OptType::Record(_)) => notes.push("TOML table".to_owned()),
        Some(ty) => notes.extend(range_note(ty)),
        None => {}
    }
    if unit == IntUnit::Bytes {
        notes.push("in bytes".to_owned());
    }
    if notes.is_empty() {
        format!("{label}: ")
    } else {
        format!("{label} ({}): ", notes.join(", "))
    }
}

fn rejection(text: &str, ty: Option<&OptType>, unit: IntUnit) -> String {
    let whole = match unit {
        IntUnit::Plain => "a whole number",
        IntUnit::Bytes => "a whole number of bytes",
    };
    match ty {
        Some(OptType::Int { min, max }) if *max == i64::MAX => match unit {
            IntUnit::Plain => format!("Enter {whole} of at least {min}"),
            IntUnit::Bytes => format!("Enter {whole}, at least {min}"),
        },
        Some(OptType::Int { min, max }) => format!("Enter {whole} from {min} to {max}"),
        Some(OptType::Number { min, max }) => format!("Enter a number from {min} to {max}"),
        Some(OptType::OrFalse(inner)) if matches!(**inner, OptType::Int { .. } | OptType::Number { .. }) => {
            format!("{}, or false", rejection(text, Some(inner), unit))
        }
        Some(OptType::List(item)) => format!("Enter a JSON array of items that are each {}", item.describe()),
        Some(OptType::Map(item)) => format!(
            "Enter name = value pairs separated by commas, each value {}",
            item.describe()
        ),
        Some(ty @ OptType::Record(_)) => format!("Use TOML to enter {}", ty.describe()),
        _ => format!("{text} is not a value of this option"),
    }
}

/// Close the menus so keystrokes reach the prompt.
async fn ask_value(core: &AsyncCx, inv: &Invocation, row: &Row, id: OptionId) -> CmdResult {
    let label = match row {
        Row::Option { label, .. } => Arc::clone(label),
        _ => Arc::from(""),
    };
    let (name, ty, unit, value) = core.read(|r| {
        let ed = r.editor();
        let def = live(ed, id);
        let name = def.map(|d| Arc::clone(&d.name)).unwrap_or_default();
        let ty = def.map(|d| d.ty.clone());
        let unit = def.map(|d| d.unit).unwrap_or_default();
        let value = value_to_edit(ed, id);
        (name, ty, unit, value)
    })?;
    let path = core.update(close_settings)?;
    let current_font = ty
        .as_ref()
        .filter(|ty| font_select::is_family_option(&name, ty))
        .and_then(|_| value.as_str());
    let initial = editable_value(ty.as_ref(), &value);
    let label = Arc::from(prompt_label(&capitalized(&label), ty.as_ref(), unit, None));
    let choices = named_choices(core, &name, ty.as_ref()).await;
    let spec = value_prompt(label, choices, initial);
    let changed = match read_value(core, inv, id, &spec, current_font, ty.as_ref(), unit).await {
        Ok(Some(value)) => set_from_row(core, id, value).await,
        Ok(None) => Ok(()),
        Err(err) => Err(err),
    };
    core.update(|cx| reopen(cx, &path))??;
    changed
}

fn close_settings(cx: &mut Cx<'_>) -> Vec<Arc<str>> {
    let mut path = Vec::new();
    while let Some(name) = menu::top(cx.editor()).map(|m| Arc::clone(&m.spec.name)) {
        if settings::find(cx.editor(), &name).is_none() {
            break;
        }
        path.push(name);
        menu::close(cx);
    }
    path.reverse();
    path
}

fn reopen(cx: &mut Cx<'_>, path: &[Arc<str>]) -> CmdResult {
    generate_for(cx, path)?;
    path.iter().try_for_each(|name| menu::open(cx, name))
}

async fn confirm(core: &AsyncCx, inv: &Invocation, question: &str) -> Result<bool, CmdError> {
    let path = core.update(close_settings)?;
    let spec = ArgSpec::YesNo {
        prompt: Arc::from(question),
    };
    let answer = prompt::ask(core, Asker::of(inv), &spec, None).await;
    core.update(|cx| reopen(cx, &path))??;
    Ok(answer? == ArgValue::Bool(true))
}

fn editable_value(ty: Option<&OptType>, value: &Value) -> Initial {
    let text = match (ty, value) {
        (Some(OptType::List(_)), _) => Some(value_to_json(value).to_string()),
        (Some(OptType::Map(item)), Value::Map(entries)) => Some(entries_text(item, entries)),
        (_, Value::Map(_)) => toml_value(value),
        _ => None,
    };
    text.map_or(Initial::Empty, |text| Initial::Text(text.into()))
}

fn value_prompt(prompt: Arc<str>, choices: Option<SourceSpec>, initial: Initial) -> ArgSpec {
    match choices {
        Some(source) => ArgSpec::Choose { prompt, source },
        None => ArgSpec::Text {
            prompt,
            // Prefilled tables can contain environment variables and command arguments.
            history: matches!(initial, Initial::Text(_)).then(|| Arc::from(prompt::history::NONE)),
            initial,
        },
    }
}

async fn read_value(
    core: &AsyncCx,
    inv: &Invocation,
    id: OptionId,
    spec: &ArgSpec,
    current_font: Option<&str>,
    ty: Option<&OptType>,
    unit: IntUnit,
) -> Result<Option<Value>, CmdError> {
    let mut answer = match current_font {
        Some(current) => prompt::ask_with_default(core, Asker::of(inv), spec, current).await?,
        None => prompt::ask(core, Asker::of(inv), spec, None).await?,
    };
    let original = match spec {
        ArgSpec::Text {
            initial: Initial::Text(text),
            ..
        } => Some(text),
        _ => None,
    };
    // Keep invalid free-form input editable. A picker must keep its own source
    // of choices and cannot be replaced by an unrestricted text prompt.
    let retryable = matches!(spec, ArgSpec::Text { .. });
    loop {
        let ArgValue::Text(text) = answer else {
            return Err(CmdError::user("No value was read"));
        };
        // Restoring the original text must not turn a default or init.lua value into an override.
        if original == Some(&text) {
            return Ok(None);
        }
        let why = match parse_value(ty, &text) {
            Ok(value) if retryable => {
                let request = SetRequest {
                    option: id,
                    scope: OptScope::Global,
                    value: Some(value.clone()),
                    source: Source::Session,
                };
                match core.read(|r| store::validate(r.editor(), request))? {
                    Ok(()) => return Ok(Some(value)),
                    Err(OptionError::Invalid { .. }) if ty.is_some_and(|ty| !ty.accepts(&value)) => {
                        rejection(&text, ty, unit)
                    }
                    Err(err @ OptionError::Invalid { .. }) => err.to_string(),
                    Err(err) => return Err(CmdError::user(err.to_string())),
                }
            }
            Ok(value) => return Ok(Some(value)),
            Err(InputError::Invalid) => rejection(&text, ty, unit),
            Err(InputError::Duplicate(name)) => format!("Repeated name {name:?}. Enter each name once"),
        };
        if !retryable {
            return Err(CmdError::user(why));
        }
        let retry = value_prompt(Arc::from(format!("{why}: ")), None, Initial::Text(text));
        answer = prompt::ask(core, Asker::of(inv), &retry, None).await?;
    }
}

#[derive(Debug)]
enum InputError {
    Invalid,
    Duplicate(Arc<str>),
}

fn parse_value(ty: Option<&OptType>, text: &str) -> Result<Value, InputError> {
    let ty = ty.ok_or(InputError::Invalid)?;
    let value = match ty {
        // The store applies an integer's lower bound before checking its range.
        OptType::Int { .. } => return ty.read_text(text).ok_or(InputError::Invalid),
        OptType::List(_) => value_from_json(&serde_json::from_str(text).map_err(|_| InputError::Invalid)?),
        OptType::Map(item) => Value::Map(Rc::new(entries(item, text.trim())?)),
        ty => ty.read_text(text).ok_or(InputError::Invalid)?,
    };
    ty.accepts(&value).then_some(value).ok_or(InputError::Invalid)
}

/// Only backslashes immediately before a quote need escaping, including the closing quote.
/// This keeps ordinary path separators and UNC prefixes literal.
fn quote_parts(text: &str) -> impl Iterator<Item = (&str, usize)> {
    text.split('"').map(|part| {
        let prefix = part.trim_end_matches('\\');
        (prefix, part.len() - prefix.len())
    })
}

/// Reads `name = value, …`.
/// Bare values follow the item type. Nested arrays and tables use TOML.
fn entries(item: &OptType, text: &str) -> Result<BTreeMap<Arc<str>, Value>, InputError> {
    fn string(s: &str) -> Result<Arc<str>, InputError> {
        let Some(quoted) = s.strip_prefix('"') else {
            return Ok(Arc::from(s));
        };
        let inner = quoted.strip_suffix('"').ok_or(InputError::Invalid)?;
        let mut out = String::with_capacity(inner.len());
        for (i, (part, slashes)) in quote_parts(inner).enumerate() {
            if i != 0 {
                out.push('"');
            }
            out.push_str(part);
            out.extend(std::iter::repeat_n('\\', slashes / 2));
        }
        Ok(Arc::from(out))
    }
    let mut entries = BTreeMap::new();
    let (mut start, mut equal, mut depth) = (0, None, 0usize);
    let mut quote = None;
    let mut escaped = false;
    for (at, c) in text.char_indices().chain(std::iter::once((text.len(), ','))) {
        match c {
            _ if escaped => escaped = false,
            '\\' if quote == Some('"') => escaped = true,
            _ if quote == Some(c) => quote = None,
            _ if quote.is_some() => {}
            // A nested TOML literal has no escapes. In a bare path or
            // name at the top level an apostrophe is just an apostrophe.
            '"' => quote = Some(c),
            '\'' if depth > 0 => quote = Some(c),
            '{' | '[' => depth += 1,
            '}' | ']' => depth = depth.checked_sub(1).ok_or(InputError::Invalid)?,
            '=' if depth == 0 && equal.is_none() => equal = Some(at),
            ',' if depth == 0 => {
                if !text[start..at].trim().is_empty() {
                    let sep = equal.take().ok_or(InputError::Invalid)?;
                    let name = string(text[start..sep].trim())?;
                    if entries.contains_key(&name) {
                        return Err(InputError::Duplicate(name));
                    }
                    let raw = text[sep + 1..at].trim();
                    let value = if raw.starts_with('"') {
                        Value::Str(string(raw)?)
                    } else if raw.starts_with(['[', '{'])
                        && let Some(value) = parse_toml(raw).filter(|v| item.accepts(v))
                    {
                        value
                    } else {
                        item.read_text(raw).unwrap_or_else(|| Value::Str(Arc::from(raw)))
                    };
                    entries.insert(name, value);
                }
                start = at + 1;
            }
            _ => {}
        }
    }
    (quote.is_none() && depth == 0)
        .then_some(entries)
        .ok_or(InputError::Invalid)
}

/// The editable form of a table. Quote keys and values with the same escapes the reader accepts.
fn entries_text(item: &OptType, entries: &BTreeMap<Arc<str>, Value>) -> String {
    let encode = |s: &str, force: bool| {
        if force
            || s.is_empty()
            || s.trim() != s
            || s.contains([',', '"', '{', '}', '[', ']'])
            || s.chars().any(char::is_control)
        {
            let mut out = String::from("\"");
            for (i, (part, slashes)) in quote_parts(s).enumerate() {
                if i != 0 {
                    out.push_str("\\\"");
                }
                out.push_str(part);
                out.extend(std::iter::repeat_n('\\', slashes * 2));
            }
            out.push('"');
            out
        } else {
            s.to_owned()
        }
    };
    entries
        .iter()
        .map(|(name, value)| {
            let key = encode(name, name.contains('='));
            let text = match value {
                Value::Str(s) => encode(s, item.read_text(s) != Some(value.clone())),
                Value::List(_) | Value::Map(_) => toml_value(value).unwrap_or_else(|| value_text(value)),
                _ => value_text(value),
            };
            format!("{key} = {text}")
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// An option like `ui.fill_column` accepts `false` but requires a number to turn it on.
fn switched(ed: &Editor, id: OptionId) -> Option<bool> {
    let Value::Bool(on) = menu_value(ed, id) else {
        return None;
    };
    live(ed, id)?.ty.accepts(&Value::Bool(!on)).then_some(!on)
}

fn next_choice(ed: &Editor, id: OptionId) -> Option<Value> {
    let OptType::Enum(names) = live(ed, id)?.selectable_type() else {
        return None;
    };
    let now = menu_value(ed, id);
    let next = names
        .iter()
        .position(|name| now.as_str() == Some(&**name))
        .map_or(0, |at| (at + 1) % names.len());
    names.get(next).map(|name| Value::Str(Arc::clone(name)))
}

fn change(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let Some(row) = core.read(|r| row_of(r.editor(), &inv))? else {
            return change_any(&core, &inv).await;
        };
        let name = row.option_name().unwrap_or_default();
        let id = core
            .read(|r| option_id(r.editor(), name))?
            .ok_or_else(|| CmdError::user(format!("No option named {name}")))?;
        let (switched, next) = core.read(|r| (switched(r.editor(), id), next_choice(r.editor(), id)))?;
        let changed = match (&row, switched, next) {
            (Row::Choice { value, .. }, _, _) => set_from_row(&core, id, Value::Str(Arc::clone(value))).await,
            (_, Some(on), _) => set_from_row(&core, id, Value::Bool(on)).await,
            (_, _, Some(next)) => set_from_row(&core, id, next).await,
            _ => return ask_value(&core, &inv, &row, id).await,
        };
        core.update(refresh)??;
        changed
    })
}

fn change_preview(ed: &Editor, menu: &str, name: &str, key: &str, _args: &[Arc<str>]) -> Option<String> {
    if name != CHANGE {
        return None;
    }
    let row = row_on(ed, menu, key)?;
    let option = row.option_name()?;
    let id = option_id(ed, option)?;
    let value = match (&row, switched(ed, id), next_choice(ed, id)) {
        (Row::Choice { value, .. }, _, _) => value_text(&Value::Str(Arc::clone(value))),
        (_, Some(on), _) => on.to_string(),
        (_, _, Some(next)) => value_text(&next),
        _ => "<value>".to_owned(),
    };
    Some(format!("{option} = {value}"))
}

fn row_note(rcx: &ReadCx<'_>, _: &mut KeyNames<'_>, name: &str, _: &[Rc<MenuSpec>]) -> Option<String> {
    let ed = rcx.editor();
    let (menu, key) = menu::engine::described(ed)?;
    let change = change_preview(ed, &menu, name, &key, &[])?;
    Some(format!("The row `{key}` sets `{change}`.\n"))
}

fn open_menu(cx: &mut Cx<'_>, _inv: &Invocation, _args: &Args) -> CmdResult {
    let order = menu::history::uses(&cx.services().store);
    cx.editor().ext.get_or_default::<Settings>().order = order;
    generate(cx)?;
    menu::open(cx, MENU)
}

/// Settings rows dispatch through the menu, so the save key comes from the menu definition.
fn save_key(ed: &Editor) -> Option<String> {
    let menu = effective_menu(ed, settings::find(ed, MENU)?);
    menu.rows().find_map(|row| match row {
        Row::Command { command, .. } if &**command == "settings.save" => Some(row.key().to_owned()),
        _ => None,
    })
}

pub(crate) fn show_change(ed: &mut Editor, id: OptionId, name: &str, shown: &str) {
    if pending_edit(ed, id).is_none() {
        ed.message_literal(format!("{name} = {shown}"));
        return;
    }
    let save = save_key(ed).map_or_else(
        || KeyNames::here(ed).key("settings.save"),
        |key| format!("{key} in the settings menu"),
    );
    ed.message(format!("{name} = {shown} (unsaved: {save} saves it)"));
}

fn options_page(name: &str) -> bool {
    name == OPTIONS_PAGE
        || name
            .strip_prefix(OPTIONS_PAGE)
            .is_some_and(|s| s.starts_with('.'))
}

/// Options listed only under `all options` keep their values on reset.
fn shown_options(ed: &Editor) -> Vec<OptionId> {
    let mut ids: Vec<OptionId> = settings::menus(ed)
        .filter(|m| !options_page(&m.name))
        .flat_map(|m| {
            let page = effective_menu(ed, m);
            page.rows()
                .filter(|row| MenuSpec::shows(row.identity().1, page.detail))
                .filter_map(Row::option_name)
                .filter_map(|name| option_id(ed, name))
                .collect::<Vec<_>>()
        })
        .collect();
    ids.sort_unstable_by_key(|id| id.0);
    ids.dedup();
    ids
}

type OptionReset = (OptionId, Arc<str>, Value);

fn changed_from_default(core: &AsyncCx) -> Result<Vec<OptionReset>, CmdError> {
    let scheme = crate::keymap_export::scheme_fields(core)?;
    Ok(core.read(|r| {
        let ed = r.editor();
        let mut changed = Vec::new();
        for id in shown_options(ed) {
            let Some(def) = live(ed, id) else { continue };
            let default = effective_default(def, scheme.options.as_ref());
            let reset_edit =
                pending_edit(ed, id).is_some_and(|edit| edit.inherited() || edit.value != default);
            if global_value(ed, id) != default || reset_edit {
                changed.push((id, Arc::clone(&def.name), default));
            }
        }
        // Avoid restarting servers just before shutting them down.
        changed.sort_by_key(|(_, name, _)| &**name != "lsp.enable");
        changed
    })?)
}

fn restore_defaults(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        // A direct invocation can be the first use of a page with edits still waiting.
        core.update(|cx| {
            let ed = cx.editor();
            if menu::top(ed).is_none_or(|m| settings::owner(ed, &m.spec.name).is_none())
                && settings::menus(ed).any(|m| menu::edit::has_edits(ed, &m.name))
            {
                generate(cx)?;
            }
            Ok::<_, CmdError>(())
        })??;
        if changed_from_default(&core)?.is_empty() {
            core.update(|cx| {
                cx.editor()
                    .message("Every option on the main settings pages has its default value")
            })?;
            return Ok(());
        }
        if !confirm(&core, &inv, "Restore defaults? ").await? {
            return Ok(());
        }
        let mut failed = Vec::new();
        let mut changed = changed_from_default(&core)?;
        // Restoring the scheme can change both the defaults and the live values.
        if let Some(at) = changed.iter().position(|(_, name, _)| &**name == SCHEME.name) {
            let (id, name, default) = changed.remove(at);
            if let Err(err) = set(&core, id, default).await {
                failed.push(format!("{name} ({err})"));
            } else {
                changed = changed_from_default(&core)?;
            }
        }
        for (id, name, default) in changed {
            if &*name == SCHEME.name {
                continue;
            }
            if let Err(err) = set(&core, id, default).await {
                failed.push(format!("{name} ({err})"));
            }
        }
        core.update(refresh)??;
        if failed.is_empty() {
            core.update(|cx| {
                let ed = cx.editor();
                let save = save_key(ed).unwrap_or_else(|| KeyNames::here(ed).key("settings.save"));
                ed.message(format!(
                    "Defaults restored on the main settings pages. {save} saves them"
                ));
            })?;
            Ok(())
        } else {
            Err(CmdError::user(format!(
                "Defaults restored on the main settings pages except {}",
                failed.join(", ")
            )))
        }
    })
}

/// Removing the key would let the scheme supply its own default at startup.
fn removes_key(def: &OptionDef, value: &Value, scheme_options: Option<&Value>) -> bool {
    *value == default_of(def) && scheme_default(scheme_options, &def.name).is_none()
}

fn snapshot(ed: &mut Editor, scheme_options: Option<&Value>) -> Vec<SettingChange> {
    let changes: Vec<_> = pending(ed)
        .map(|(def, edit)| SettingChange {
            option: Arc::clone(&def.name),
            previous: edit.previous.clone(),
            reset: removes_key(def, &edit.value, scheme_options),
            value: edit.value.clone(),
        })
        .collect();
    let settings = ed.ext.get_or_default::<Settings>();
    for change in &changes {
        if let Some(edit) = settings.edits.get_mut(&change.option) {
            edit.state = EditState::Writing;
        }
    }
    changes
}

/// Only the values written become baselines. A newer edit can now be a revert, or vice versa.
fn finish_write(ed: &mut Editor, written: &[SettingChange]) {
    for change in written {
        let settings = ed.ext.get_or_default::<Settings>();
        if let Some(edit) = settings.edits.get_mut(&change.option)
            && edit.state != EditState::Pending
        {
            if edit.value == change.value {
                let write = edit.write.take();
                settings.edits.remove(&change.option);
                if let Some(write) = write {
                    // A table reset can leave fields added by hand on disk.
                    let removed = change.reset
                        && ed
                            .ext
                            .get::<SettingsBaseline>()
                            .is_none_or(|saved| saved.get(&change.option).is_none());
                    write.commit(ed, removed);
                }
                continue;
            }
            edit.previous = table_before(&change.value);
            edit.before = change.value.clone();
            edit.origin = (!change.reset).then(|| Provenance::now(Source::Session));
            edit.state = EditState::Pending;
        }
    }
    let settings = ed.ext.get_or_default::<Settings>();
    settings.edits.retain(|_, edit| {
        if edit.state == EditState::RevertedDuringWrite {
            return false;
        }
        edit.state = EditState::Pending;
        true
    });
}

fn refusals(saved: &SavedSettings) -> String {
    let named: Vec<String> = saved
        .refused
        .iter()
        .map(|r| format!("{} ({})", r.option, r.reason))
        .collect();
    named.join(", ")
}

fn saved_message(ed: &Editor, changes: &[SettingChange], saved: &SavedSettings) -> String {
    let count = changes.len();
    let noun = if count == 1 { "setting" } else { "settings" };
    let mut message = format!("Saved {count} {noun} to {}", saved.path.display());
    if !saved.refused.is_empty() {
        let _ = write!(message, "; not saved: {}", refusals(saved));
    }
    if let Some(kept) = &saved.kept_broken {
        message.push_str(&format!(
            "; the file could not be read as TOML and is kept as {}",
            kept.display()
        ));
    }
    let by_code = ed.ext.get::<Settings>().map(|s| &s.by_code);
    let notes: Vec<String> = changes
        .iter()
        .filter_map(|change| {
            let at = by_code?.get(&option_id(ed, &change.option)?)?;
            Some(format!("{at} also sets {} and wins at startup", change.option))
        })
        .collect();
    if !notes.is_empty() {
        message.push_str(&format!("; note: {}", notes.join(", ")));
    }
    message
}

/// Keep the snapshot, write and baseline update in order. Schema work can finish in any order.
async fn write_changes(core: &AsyncCx) -> Result<Option<String>, CmdError> {
    let write = core.update(|cx| Rc::clone(&cx.editor().ext.get_or_default::<Settings>().write))?;
    let _turn = write.lock().await;
    let scheme = crate::keymap_export::scheme_fields(core)?;
    let mut changes = core.update(|cx| snapshot(cx.editor(), scheme.options.as_ref()))?;
    if changes.is_empty() {
        return Ok(None);
    }
    let result = save_settings(core, &changes).await;
    core.update(|cx| {
        let ed = cx.editor();
        let saved = match result {
            Ok(saved) => saved,
            Err(err) => {
                finish_write(ed, &[]);
                return Err(err);
            }
        };
        changes.retain(|change| saved.refused.iter().all(|r| *r.option != *change.option));
        finish_write(ed, &changes);
        if changes.is_empty() {
            return Err(CmdError::user(format!("Not saved: {}", refusals(&saved))));
        }
        let message = saved_message(ed, &changes, &saved);
        refresh(cx)?;
        Ok(Some(message))
    })?
}

fn save(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        if core.read(|r| pending(r.editor()).next().is_none())? {
            core.update(|cx| cx.editor().message("No unsaved settings"))?;
            return Ok(());
        }
        if !confirm(&core, &inv, "Save settings? ").await? {
            return Ok(());
        }
        let Some(mut message) = write_changes(&core).await? else {
            core.update(|cx| cx.editor().message("No unsaved settings"))?;
            return Ok(());
        };
        if let Err(err) = write_schema(&core, Undefined::Drop).await {
            let _ = write!(message, "; {err}");
        }
        core.update(|cx| cx.editor().message(message))?;
        Ok(())
    })
}

const DEFAULTS: &str = "settings.defaults";

pub const SCHEMA_FILE: &str = "settings.schema.json";

/// Use a relative schema path so shared dotfiles remain portable.
pub use ned_core::help::SCHEMA_LINE;

const SETTINGS_TEMPLATE: &str = "#:schema ./settings.schema.json
# ned's settings: read before init.lua, written by the settings menu's S. `help.describe_option` describes
# an option, `settings.defaults` lists them all.
version = 1
";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextForm {
    Toml,
    Lua,
}

impl TextForm {
    const NAMES: [(&'static str, TextForm); 2] = [("toml", TextForm::Toml), ("lua", TextForm::Lua)];

    pub fn named(name: &str) -> Option<TextForm> {
        Self::NAMES
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, form)| *form)
    }

    fn buffer(self) -> &'static str {
        match self {
            TextForm::Toml => "defaults settings.toml",
            TextForm::Lua => "defaults init.lua",
        }
    }

    fn mode(self) -> &'static str {
        match self {
            TextForm::Toml => "toml",
            TextForm::Lua => "lua",
        }
    }

    fn comment(self) -> &'static str {
        match self {
            TextForm::Toml => "# ",
            TextForm::Lua => "-- ",
        }
    }
}

fn defined(ed: &Editor) -> Vec<(OptionId, &OptionDef)> {
    let mut options: Vec<(OptionId, &OptionDef)> = ed
        .reg
        .options
        .iter()
        .filter_map(|(id, _)| live(ed, id).map(|def| (id, def)))
        .collect();
    options.sort_by(|a, b| a.1.name.cmp(&b.1.name));
    options.dedup_by(|a, b| a.1.name == b.1.name);
    options
}

fn table_of(name: &str) -> &str {
    name.split_once('.').map_or("", |(table, _)| table)
}

fn scopes_line(name: &str, scopes: ScopeMask) -> String {
    let names: Vec<&str> = ScopeMask::NAMES
        .iter()
        .filter(|(_, scope)| scopes.contains(*scope))
        .map(|(name, _)| *name)
        .collect();
    let mut line = format!("Scopes: {}.", names.join(", "));
    if scopes.contains(ScopeMask::FRAME) {
        let _ = write!(line, " A new frame takes its own from ned -c --set {name}=VALUE.");
    }
    line
}

/// Write top-level keys before any TOML table header.
pub fn defaults_text(ed: &Editor, form: TextForm) -> String {
    let comment = form.comment();
    let mut options = defined(ed);
    // A stable sort: still by name within each part.
    options.sort_by_key(|(_, def)| !table_of(&def.name).is_empty());
    // Allow about 256 bytes per option to avoid repeatedly growing the defaults text.
    let mut out = String::with_capacity(options.len() * 256);
    if form == TextForm::Toml {
        out.push_str(SCHEMA_LINE);
        out.push('\n');
    }
    let (file, how) = match form {
        TextForm::Toml => ("settings.toml", "copy a line into settings.toml under its table"),
        TextForm::Lua => ("init.lua", "copy a line into init.lua"),
    };
    let mut keys = KeyNames::here(ed);
    out.push_str(&format!(
        "{comment}Every option with its default, as {file} sets it ({}).\n\
         {comment}Nothing here is set: to change an option, {how} and uncomment it.\n",
        keys.key("settings.defaults")
    ));
    let mut table = None;
    for (id, def) in options {
        if form == TextForm::Toml && !def.scopes.contains(ScopeMask::GLOBAL) {
            continue;
        }
        let group = table_of(&def.name);
        out.push('\n');
        if table != Some(group) {
            table = Some(group);
            if !group.is_empty() {
                let lead = if form == TextForm::Lua { comment } else { "" };
                let _ = writeln!(out, "{lead}[{}]", toml_key(group));
            }
        }
        option_text(&mut out, ed, &mut keys, (id, def), form);
    }
    out
}

fn commented(out: &mut String, comment: &str, text: &str) {
    out.push_str(comment);
    out.push_str(text);
    out.truncate(out.trim_end_matches(' ').len());
    out.push('\n');
}

fn option_text(
    out: &mut String,
    ed: &Editor,
    keys: &mut KeyNames<'_>,
    (id, def): (OptionId, &OptionDef),
    form: TextForm,
) {
    let comment = form.comment();
    let default = default_of(def);
    let example = example::example_value(def, store::example(ed, id), &default);
    let assignment = |value: &Value| match form {
        TextForm::Toml => example::toml_setting(&def.name, value),
        TextForm::Lua => example::lua_setting(def, value),
    };
    commented(out, comment, &keyed_summary(keys, &def.doc));
    for values in example::values(&def.selectable_type(), &default) {
        commented(out, comment, &values);
    }
    commented(out, comment, &scopes_line(&def.name, def.scopes));
    let set = assignment(&default);
    if example != default
        && let Some(example) = assignment(&example)
    {
        commented(out, comment, &format!("Example: {example}"));
    }
    match set {
        Some(set) => commented(out, comment, &set),
        None => commented(out, comment, "No default: unset unless set."),
    }
}

struct SchemaEntry {
    name: Arc<str>,
    ty: OptType,
    doc: Arc<str>,
    scopes: ScopeMask,
    /// `None` if TOML cannot represent the default.
    default: Option<Json>,
}

fn schema_entries(ed: &Editor) -> Vec<SchemaEntry> {
    let mut keys = KeyNames::here(ed);
    defined(ed)
        .into_iter()
        .map(|(_, def)| SchemaEntry {
            name: Arc::clone(&def.name),
            ty: def.selectable_type(),
            doc: Arc::from(keys.substitute(&def.doc)),
            scopes: def.scopes,
            default: toml_json(&default_of(def)),
        })
        .collect()
}

/// Use JSON Schema draft 7 for Taplo.
pub fn settings_schema(ed: &Editor) -> String {
    schema_text(schema_json(&schema_entries(ed)))
}

fn schema_json(entries: &[SchemaEntry]) -> Json {
    let mut groups: BTreeMap<&str, serde_json::Map<String, Json>> = BTreeMap::new();
    let mut top = serde_json::Map::new();
    for entry in entries {
        if !entry.scopes.contains(ScopeMask::GLOBAL) {
            continue;
        }
        let mut schema = type_schema(&entry.ty);
        if let Json::Object(fields) = &mut schema {
            let description = format!(
                "{}\n\n{}",
                entry.doc.trim(),
                scopes_line(&entry.name, entry.scopes)
            );
            fields.insert("description".into(), Json::from(description));
            if let Some(default) = &entry.default {
                fields.insert("default".into(), default.clone());
            }
        }
        match entry.name.split_once('.') {
            Some((group, key)) => {
                groups.entry(group).or_default().insert(key.to_owned(), schema);
            }
            None => {
                top.insert(entry.name.to_string(), schema);
            }
        }
    }
    for (group, keys) in groups {
        top.entry(group.to_owned()).or_insert_with(
            || json!({ "type": "object", "properties": keys, "additionalProperties": false }),
        );
    }
    top.entry("faces".to_owned()).or_insert_with(|| {
        json!({
            "type": "object",
            "description": "Face specs by face name (`region = { bg = \"#334455\" }`).",
            "additionalProperties": { "type": "object" },
        })
    });
    top.insert(
        VERSION_KEY.to_owned(),
        json!({ "type": "integer", "description": "The version of the file's form, which ned writes." }),
    );
    json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "title": "ned settings.toml",
        "description": "ned's options as settings.toml sets them (generated by ned; `settings.defaults` lists them).",
        "type": "object",
        "properties": top,
        "additionalProperties": false,
    })
}

// serde_json may preserve insertion order. Keep the schema stable across builds.
fn schema_text(mut schema: Json) -> String {
    schema.sort_all_objects();
    format!("{schema:#}\n")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Undefined {
    Drop,
    /// Lazy packages may define their options after `startup.idle`.
    Keep,
}

fn keep_undefined(schema: &mut Json, mut old: Json, entries: &[SchemaEntry]) {
    let (Some(tables), Some(old_tables)) = (
        schema.get_mut("properties").and_then(Json::as_object_mut),
        old.get_mut("properties").and_then(Json::as_object_mut),
    ) else {
        return;
    };
    // A local option is known even though it has no settings.toml entry.
    for entry in entries.iter().filter(|e| !e.scopes.contains(ScopeMask::GLOBAL)) {
        let Some((group, key)) = entry.name.split_once('.') else {
            old_tables.remove(&*entry.name);
            continue;
        };
        if let Some(keys) = old_tables
            .get_mut(group)
            .and_then(|table| table.get_mut("properties"))
            .and_then(Json::as_object_mut)
        {
            keys.remove(key);
            if keys.is_empty() {
                old_tables.remove(group);
            }
        }
    }
    for (name, old_spec) in old_tables.iter() {
        let Some(spec) = tables.get_mut(name) else {
            tables.insert(name.clone(), old_spec.clone());
            continue;
        };
        if let (Some(keys), Some(old_keys)) = (
            spec.get_mut("properties").and_then(Json::as_object_mut),
            old_spec.get("properties").and_then(Json::as_object),
        ) {
            for (key, old_key) in old_keys {
                keys.entry(key.clone()).or_insert_with(|| old_key.clone());
            }
        }
    }
}

fn type_schema(ty: &OptType) -> Json {
    match ty {
        OptType::Bool => json!({ "type": "boolean" }),
        OptType::Int { min, max } => json!({ "type": "integer", "minimum": min, "maximum": max }),
        OptType::Number { min, max } => {
            let mut number = json!({ "type": "number" });
            for (key, bound) in [("minimum", min), ("maximum", max)] {
                if let Some(bound) = serde_json::Number::from_f64(*bound).filter(|_| bound.abs() < f64::MAX) {
                    number[key] = Json::Number(bound);
                }
            }
            number
        }
        OptType::Enum(names) => {
            json!({ "type": "string", "enum": names.iter().map(|n| &**n).collect::<Vec<_>>() })
        }
        OptType::List(item) => json!({ "type": "array", "items": type_schema(item) }),
        OptType::Map(item) => json!({ "type": "object", "additionalProperties": type_schema(item) }),
        OptType::Record(fields) => {
            let properties: serde_json::Map<String, Json> = fields
                .iter()
                .map(|(name, ty)| (name.to_string(), type_schema(ty)))
                .collect();
            json!({ "type": "object", "properties": properties, "additionalProperties": false })
        }
        OptType::Either(a, b) => json!({ "anyOf": [type_schema(a),type_schema(b)] }),
        OptType::Optional(inner) => type_schema(inner),
        OptType::OrFalse(inner) => {
            json!({ "anyOf": [{ "type": "boolean", "enum": [false] }, type_schema(inner)] })
        }
        OptType::Auto(inner) => {
            json!({ "anyOf": [{ "type": "string", "enum": [AUTO] }, type_schema(inner)] })
        }
        _ => json!({ "type": "string" }),
    }
}

fn toml_json(value: &Value) -> Option<Json> {
    Some(match value {
        Value::Bool(b) => Json::Bool(*b),
        Value::Int(i) => Json::from(*i),
        Value::Num(n) => Json::Number(serde_json::Number::from_f64(*n)?),
        Value::Str(s) => Json::from(&**s),
        Value::List(items) => Json::Array(items.iter().map(toml_json).collect::<Option<_>>()?),
        Value::Map(fields) => Json::Object(
            fields
                .iter()
                .map(|(key, value)| Some((key.to_string(), toml_json(value)?)))
                .collect::<Option<_>>()?,
        ),
        Value::Nil | Value::Handle(_) | Value::Script(_) => return None,
    })
}

async fn write_schema(core: &AsyncCx, undefined: Undefined) -> CmdResult {
    let path = config_file(core, SCHEMA_FILE)?;
    let entries = core.read(|r| schema_entries(r.editor()))?;
    let vfs = Arc::clone(&core.services().vfs);
    let old = vfs.read(&path).await.ok();
    let written = old.clone();
    let schema = core
        .services()
        .cpu
        .run(Prio::Background, CancelToken::never(), move |_| {
            let mut schema = schema_json(&entries);
            if undefined == Undefined::Keep
                && let Some(old) = written.and_then(|old| serde_json::from_slice::<Json>(&old).ok())
            {
                keep_undefined(&mut schema, old, &entries);
            }
            schema_text(schema)
        })
        .await
        .map_err(|_| CmdError::Cancelled)?;
    if old.is_some_and(|old| *old == *schema.as_bytes()) {
        return Ok(());
    }
    let request = SaveRequest {
        create_parents: true,
        replace_protected: true,
        ..SaveRequest::default()
    };
    vfs.save(&path, Bytes::from(schema.into_bytes()), &request)
        .await
        .map(drop)
        .map_err(|err| CmdError::user(format!("Cannot write {}: {err}", path.display())))
}

/// Leave the schema alone under `-Q` or `--safe` because startup option definitions were skipped.
fn refresh_schema(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    if cx
        .editor()
        .ext
        .get::<StartupInfo>()
        .is_some_and(|info| !info.user_code())
    {
        return Ok(Value::Nil);
    }
    cx.spawn(TaskScope::Detached, "settings.schema", |core| {
        Box::pin(async move {
            let Ok(path) = config_file(&core, SCHEMA_FILE) else {
                return;
            };
            if core.services().vfs.stat(&path).await.is_ok()
                && let Err(err) = write_schema(&core, Undefined::Keep).await
            {
                let warning = format!("[ned][warning] {SCHEMA_FILE} is not up to date: {err}");
                let _ = core.update(|cx| cx.editor().messages.push(warning));
            }
        })
    });
    Ok(Value::Nil)
}

fn holds(text: &Text, s: &str) -> bool {
    let mut rest = s;
    text.len() == s.len()
        && text
            .chunks(0..text.len())
            .all(|chunk| match rest.strip_prefix(chunk) {
                Some(after) => {
                    rest = after;
                    true
                }
                None => false,
            })
}

/// Reuse only the command's own buffer. A file or another tool may have the same name.
fn show_defaults(cx: &mut Cx<'_>, view: ViewId, form: TextForm) -> CmdResult {
    let ed = cx.editor();
    let text = defaults_text(ed, form);
    let buffer = match ed.buffers.find(DEFAULTS, form.buffer()) {
        Some(buffer) => {
            let Some(held) = ed.buffers.get(buffer).map(|b| b.text()) else {
                return Err(CmdError::user("The defaults buffer is gone"));
            };
            if !holds(held, &text) {
                let len = held.len();
                let mut tx = cx
                    .edit_with(buffer, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
                    .map_err(|err| CmdError::user(err.to_string()))?;
                tx.replace(0..len, &text)
                    .map_err(|err| CmdError::user(err.to_string()))?;
            }
            buffer
        }
        None => {
            let spec = BufferSpec {
                text: Text::from(text.as_str()),
                ..BufferSpec::new(form.buffer(), BufferKind::Special)
                    .tool(DEFAULTS)
                    .with_flags(BufferFlags::READ_ONLY)
            };
            let buffer = ed.create_buffer(spec);
            if let Some(mode) = ned_core::mode::named(cx.editor(), form.mode()) {
                // For display: no hook runs and no language server hears of the buffer.
                set_major_for_display(cx, buffer, mode).map_err(|err| CmdError::user(err.to_string()))?;
            }
            cx.emit(EventKind::BufferCreated, Some(buffer), Vec::new());
            buffer
        }
    };
    ops::show(cx.editor(), view, buffer)
        .map(drop)
        .map_err(|err| CmdError::user(err.to_string()))
}

fn defaults(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let form = match args.get(0) {
            Some(ArgValue::Text(name)) => TextForm::named(name)
                .ok_or_else(|| CmdError::user(format!("No form named {name}: toml or lua")))?,
            _ => TextForm::Toml,
        };
        core.update(|cx| show_defaults(cx, inv.view, form))??;
        if form == TextForm::Toml {
            write_schema(&core, Undefined::Drop).await?;
        }
        Ok(())
    })
}

fn option_choices(ed: &Editor) -> Vec<Choice> {
    let mut keys = KeyNames::here(ed);
    let options: Vec<(Arc<str>, String, String)> = defined(ed)
        .into_iter()
        .filter(|(_, def)| def.scopes.contains(ScopeMask::GLOBAL))
        .map(|(id, def)| {
            (
                Arc::clone(&def.name),
                if let Some(edit) = pending_edit(ed, id) {
                    format!("{} *", option_value_text(def, &edit.value))
                } else {
                    option_value_text(def, &global_value(ed, id))
                },
                keyed_summary(&mut keys, &def.doc),
            )
        })
        .collect();
    let width = options
        .iter()
        .map(|(_, value, _)| value.chars().count())
        .max()
        .unwrap_or(0);
    options
        .into_iter()
        .map(|(name, value, doc)| {
            let page = HelpTarget::new(HelpKind::Option, Arc::clone(&name));
            Choice::new(
                name,
                Arc::from([Field::value(value, width.min(24)), Field::doc(doc)]),
            )
            .with_help(page)
        })
        .collect()
}

fn value_choices(ty: &OptType) -> Option<Vec<Arc<str>>> {
    match ty {
        OptType::Bool => Some(vec![Arc::from("true"), Arc::from("false")]),
        OptType::Enum(names) => Some(names.to_vec()),
        OptType::Auto(inner) | OptType::Optional(inner) => {
            let mut values = value_choices(inner)?;
            if matches!(ty, OptType::Auto(_)) {
                values.insert(0, Arc::from(AUTO));
            }
            Some(values)
        }
        _ => None,
    }
}

async fn change_any(core: &AsyncCx, inv: &Invocation) -> CmdResult {
    let choices = core.read(|r| option_choices(r.editor()))?;
    let spec = ArgSpec::Choose {
        prompt: Arc::from("Change option: "),
        source: SourceSpec::Annotated(Arc::from(choices)),
    };
    let name = match prompt::ask(core, Asker::of(inv), &spec, None).await? {
        ArgValue::Text(name) if !name.is_empty() => name,
        _ => return Err(CmdError::user("No option was chosen")),
    };
    let (def, value, unsaved) = core
        .read(|r| {
            let ed = r.editor();
            let id = option_id(ed, &name)?;
            let def = live(ed, id)?;
            Some((def.clone(), value_to_edit(ed, id), pending_edit(ed, id).is_some()))
        })?
        .ok_or_else(|| CmdError::user(format!("No option named {name}")))?;
    let (id, ty, unit) = (def.id, def.selectable_type(), def.unit);
    let initial = editable_value(Some(&ty), &value);
    let current = if matches!(initial, Initial::Text(_)) {
        unsaved.then(|| "unsaved".to_owned())
    } else {
        let state = if unsaved { "unsaved" } else { "now" };
        Some(format!("{state} {}", option_value_text(&def, &value)))
    };
    let prompt_text = Arc::from(prompt_label(&name, Some(&ty), unit, current));
    let choices = match value_choices(&ty) {
        Some(values) => Some(SourceSpec::Static(Arc::from(values))),
        None => named_choices(core, &name, Some(&ty)).await,
    };
    let spec = value_prompt(prompt_text, choices, initial);
    let current_font = value
        .as_str()
        .filter(|_| font_select::is_family_option(&name, &ty));
    let Some(value) = read_value(core, inv, id, &spec, current_font, Some(&ty), unit).await? else {
        return Ok(());
    };
    set(core, id, value).await?;
    core.update(|cx| {
        let ed = cx.editor();
        let shown = live(ed, id)
            .map(|def| option_value_text(def, &global_value(ed, id)))
            .unwrap_or_default();
        show_change(ed, id, &name, &shown);
    })?;
    Ok(())
}

const INIT_FILE: &str = "init.lua";

const INIT_TEMPLATE_FILE: &str = include_str!("../../../runtime/lua/ned/templates/init.lua");

/// The licence header before the first blank line belongs to the runtime template.
/// Keep the template comment-only so opening a new init.lua leaves the configuration unchanged.
pub fn init_template() -> &'static str {
    INIT_TEMPLATE_FILE
        .split_once("\n\n")
        .map_or(INIT_TEMPLATE_FILE, |(_, template)| template)
}

fn config_file(core: &AsyncCx, file: &str) -> Result<PathBuf, CmdError> {
    core.read(|r| r.editor().ext.get::<Dirs>().map(|dirs| dirs.config().join(file)))?
        .ok_or_else(|| CmdError::user("No configuration directory"))
}

fn open_init(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let path = config_file(&core, INIT_FILE)?;
        let vfs = &core.services().vfs;
        let failed = |err| CmdError::user(format!("Cannot write {}: {err}", path.display()));
        if ned_platform::fs::if_present(vfs.stat(&path).await)
            .map_err(failed)?
            .is_none()
        {
            if let Some(parent) = path.parent() {
                vfs.create_dir_all(parent).await.map_err(failed)?;
            }
            if let Err(err) = vfs
                .write_exclusive(&path, Bytes::from_static(init_template().as_bytes()), None)
                .await
                && err.kind() != io::ErrorKind::AlreadyExists
            {
                return Err(failed(err));
            }
        }
        visit::find(&core, inv.view, &path, &inv.cancel).await?;
        Ok(())
    })
}

/// Leave a new settings.toml in the buffer until the user saves it.
fn open_settings_file(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let path = config_file(&core, SETTINGS_FILE)?;
        let missing = matches!(core.services().vfs.stat(&path).await, Err(err) if err.kind() == io::ErrorKind::NotFound);
        let buffer = visit::find(&core, inv.view, &path, &inv.cancel).await?;
        if missing {
            core.update(|cx| {
                if !cx
                    .editor()
                    .buffers
                    .get(buffer)
                    .is_some_and(|b| b.text().is_empty())
                {
                    return Ok(());
                }
                cx.edit_with(buffer, Origin::User, Caps::empty())
                    .and_then(|mut tx| tx.insert(0, SETTINGS_TEMPLATE))
                    .map_err(|err| CmdError::user(err.to_string()))
            })??;
        }
        write_schema(&core, Undefined::Drop).await
    })
}

fn toggle_line_numbers(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    let option =
        option_id(ed, LINE_NUMBERS.name).ok_or_else(|| CmdError::user("Line numbers are not defined"))?;
    let off = Value::from(NO_NUMBERS);
    let shown = *opt(ed, LINE_NUMBERS, inv.buffer, inv.view) != *NO_NUMBERS;
    let own = store::held(ed, option, &OptScope::Buffer(inv.buffer)).is_some();
    let value = if shown {
        Some(off)
    } else if own && store::inherited_by_buffer(ed, option, inv.buffer) != off {
        None
    } else {
        Some(Value::from(RELATIVE_NUMBERS))
    };
    let request = SetRequest {
        option,
        scope: OptScope::Buffer(inv.buffer),
        value,
        source: Source::Session,
    };
    store::set_now(cx, request).map_err(|err| CmdError::user(err.to_string()))
}

/// Reapply pending edits over reloaded assignments and transfer them to redefined options.
fn reloaded(cx: &mut Cx<'_>, _: &[Value]) -> Result<Value, CmdError> {
    let ed = cx.editor();
    let locations = defined(ed)
        .into_iter()
        .filter_map(|(id, _)| code_location(ed, id).map(|loc| (id, loc)))
        .collect();
    ed.ext.get_or_default::<Settings>().by_code = locations;
    reapply(cx, None);
    Ok(Value::Nil)
}

fn reapply(cx: &mut Cx<'_>, package: Option<UnitId>) {
    let Some(settings) = cx.editor().ext.get_mut::<Settings>() else {
        return;
    };
    let mut edits = std::mem::take(&mut settings.edits);
    let mut applying = Vec::new();
    edits.retain(|name, edit| {
        let ed = cx.editor();
        // An option can be absent after a failed reload or until its package loads.
        // Only live definitions count towards Save.
        let Some(def) = option_id(ed, name).and_then(|id| live(ed, id)) else {
            return true;
        };
        let id = def.id;
        if package.is_some_and(|owner| def.owner != owner || id == edit.id) {
            return true;
        }
        if id == edit.id && !store::held_by_unit(ed, id, &OptScope::Global) {
            // A later session command owns the live value. Save still uses the menu choice.
            return true;
        }
        let same_owner = id == edit.id || (edit.owner.is_some() && edit.owner == owner(ed, def.owner));
        edit.value = def.normalize(edit.value.clone());
        if let Some(write) = edit.write.take() {
            write.withdraw(ed);
        }
        if !same_owner {
            return false;
        }
        edit.before = global_value(cx.editor(), id);
        edit.origin = global_origin(cx.editor(), id);
        // Even an equal Lua assignment can disappear on the next reload.
        edit.id = id;
        let Ok(pending) = edit.apply(cx) else {
            return false;
        };
        applying.push((Arc::clone(name), id, edit.value.clone(), pending));
        true
    });
    cx.editor().ext.get_or_default::<Settings>().edits = edits;
    // Lua appliers finish when this update releases the editor.
    if !applying.is_empty() {
        cx.spawn(TaskScope::Detached, "settings.reload", move |core| {
            Box::pin(async move {
                for (name, id, value, pending) in applying {
                    let Err(err) = pending.result() else { continue };
                    let _ = core.update(|cx| {
                        let ed = cx.editor();
                        let edits = &mut ed.ext.get_or_default::<Settings>().edits;
                        if edits.get(&name).is_some_and(|e| e.id == id && e.value == value) {
                            edits.remove(&name);
                        }
                        ed.report_error(CHANGE, &CmdError::user(err.to_string()));
                    });
                }
            })
        });
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    reg.extension(PackageSettings(|cx, unit| reapply(cx, Some(unit))));
    menu::edit::define_generator(
        reg,
        menu::edit::Generator {
            templates,
            open: open_submenu,
            changed: edits_changed,
            rebuild,
        },
    );
    let owner = reg.unit();
    reg.on(Subscription {
        id: SubId::default(),
        kind: EventKind::KeysSchemeChanged,
        priority: 0,
        scope: Scope::Global,
        once: false,
        is_async: false,
        owner,
        callback: Callback::Script(Rc::new(SchemeChanged)),
    });
    reg.on(Subscription {
        id: SubId::default(),
        kind: EventKind::StartupIdle,
        priority: 0,
        scope: Scope::Global,
        once: true,
        is_async: false,
        callback: Callback::Rust(Rc::new(refresh_schema)),
        owner,
    });
    reg.on(Subscription {
        id: SubId::default(),
        kind: EventKind::ConfigReloaded,
        priority: 0,
        scope: Scope::Global,
        once: false,
        is_async: false,
        owner,
        callback: Callback::Rust(Rc::new(reloaded)),
    });
    reg.on(Subscription {
        id: SubId::default(),
        kind: EventKind::LayoutChanged,
        // Run before the menu engine (priority 0) to lay out the card only once.
        priority: 1,
        scope: Scope::Global,
        once: false,
        is_async: false,
        callback: Callback::Rust(Rc::new(relayout)),
        owner,
    });
    reg.command(CommandDef::anywhere(
        MENU_COMMAND,
        "Open the settings menu: options that apply at once, `S` to save them.",
        Handler::Sync(open_menu),
    ))?;
    reg.command(CommandDef::anywhere(
        CHANGE,
        "Change an option, completing its name and value. In the settings menu (`\\[settings.menu]`), change the option on the selected row.",
        Handler::Async(change),
    ))?;
    menu::define_preview(reg, change_preview);
    ned_core::help::define_command_note(reg, row_note);
    reg.command(CommandDef::anywhere(
        "settings.save",
        "Save the settings changed in the settings menu into settings.toml.",
        Handler::Async(save),
    ))?;
    reg.command(
        CommandDef::anywhere(
            DEFAULTS,
            "Show every option with its doc, values and default, as settings.toml or init.lua text.",
            Handler::Async(defaults),
        )
        .with_args([ArgSpec::Choose {
            prompt: Arc::from("Defaults as: "),
            source: SourceSpec::Static(TextForm::NAMES.iter().map(|(name, _)| Arc::from(*name)).collect()),
        }]),
    )?;
    reg.command(CommandDef::anywhere(
        "settings.restore_defaults",
        "Restore defaults on the main settings pages. Options listed only under All options stay unchanged. The changes are unsaved.",
        Handler::Async(restore_defaults),
    ))?;
    reg.command(CommandDef::anywhere(
        "settings.open_file",
        "Visit settings.toml, the file the settings menu saves into.",
        Handler::Async(open_settings_file),
    ))?;
    reg.command(CommandDef::anywhere(
        "settings.open_init",
        "Visit init.lua in the configuration directory, written from a commented template when missing.",
        Handler::Async(open_init),
    ))?;
    reg.command(CommandDef::anywhere(
        "ui.line_numbers_toggle",
        "Turn the line numbers of this buffer off, or back on.",
        Handler::Sync(toggle_line_numbers),
    ))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use ned_display::RouteEpoch;

    use super::*;

    #[test]
    fn the_schema_text_sorts_keys_at_every_level() {
        let text = schema_text(json!({ "b": 1, "a": { "d": 1, "c": 2 } }));
        assert_eq!(
            text,
            "{\n  \"a\": {\n    \"c\": 2,\n    \"d\": 1\n  },\n  \"b\": 1\n}\n"
        );
    }

    fn all_options() -> Editor {
        let mut ed = Editor::new(RouteEpoch::new());
        let core = ed.units.open("ned-core");
        ned_core::install(&mut Registrar::new(&mut ed, core, OwnerClass::Base)).expect("the core registers");
        let edit = ed.units.open("ned-edit");
        crate::install(&mut Registrar::new(&mut ed, edit, OwnerClass::Base)).expect("ned-edit registers");
        let unit = ed.units.open("test");
        let def = OptionDef {
            id: OptionId(0),
            name: Arc::from("mytop"),
            ty: OptType::Int { min: 0, max: 9 },
            unit: IntUnit::Plain,
            default: ned_core::option::DefaultValue::Value(Value::Int(3)),
            doc: Arc::from("A top-level option."),
            group: Arc::from("test"),
            scopes: ScopeMask::GLOBAL,
            apply: None,
            flags: ned_core::option::OptFlags::empty(),
            owner: unit,
        };
        Registrar::new(&mut ed, unit, OwnerClass::Base)
            .option(def)
            .expect("defined");
        ed
    }

    fn valid(schema: &Json, value: &Json) -> bool {
        if let Some(any) = schema.get("anyOf").and_then(Json::as_array) {
            return any.iter().any(|schema| valid(schema, value));
        }
        let typed = match schema.get("type").and_then(Json::as_str) {
            None => true,
            Some("boolean") => value.is_boolean(),
            Some("integer") => value.is_i64() || value.is_u64(),
            Some("number") => value.is_number(),
            Some("string") => value.is_string(),
            Some("array") => value.as_array().is_some_and(|items| {
                items
                    .iter()
                    .all(|item| schema.get("items").is_none_or(|spec| valid(spec, item)))
            }),
            Some("object") => value.as_object().is_some_and(|fields| {
                fields.iter().all(|(key, field)| {
                    match schema.get("properties").and_then(|keys| keys.get(key)) {
                        Some(spec) => valid(spec, field),
                        None => match schema.get("additionalProperties") {
                            Some(Json::Bool(allowed)) => *allowed,
                            Some(spec) => valid(spec, field),
                            None => true,
                        },
                    }
                })
            }),
            Some(other) => panic!("a type the check does not know: {other}"),
        };
        let listed = schema
            .get("enum")
            .and_then(Json::as_array)
            .is_none_or(|names| names.contains(value));
        let number = value.as_f64();
        let above = |key| schema.get(key).and_then(Json::as_f64);
        let within = number.is_none_or(|n| {
            above("minimum").is_none_or(|min| n >= min) && above("maximum").is_none_or(|max| n <= max)
        });
        typed && listed && within
    }

    #[test]
    fn toml_defaults_and_schema_cover_only_global_options() {
        let ed = all_options();
        let schema: Json = serde_json::from_str(&settings_schema(&ed)).expect("JSON");
        let text = defaults_text(&ed, TextForm::Toml);
        let blocks: Vec<&str> = text.split("\n\n").skip(1).collect();
        let defs = defined(&ed);
        let globals = defs
            .iter()
            .filter(|(_, def)| def.scopes.contains(ScopeMask::GLOBAL));
        assert_eq!(blocks.len(), globals.count(), "one block per global option");
        let mut table = "";
        let mut set_under: HashMap<String, String> = HashMap::new();
        for block in blocks {
            if let Some(name) = block.lines().next().and_then(|l| l.strip_prefix('[')) {
                table = name.trim_end_matches(']');
            }
            let last = block.lines().last().unwrap_or_default();
            match last.strip_prefix("# ").and_then(|set| set.split_once(" = ")) {
                Some((key, _)) => {
                    set_under.insert(format!("{table}.{}", key.trim_matches('"')), last.to_owned());
                }
                None => assert_eq!(last, "# No default: unset unless set.", "{block}"),
            }
        }
        let mut checked = 0;
        for (_, def) in defs {
            let (group, key) = def.name.split_once('.').unwrap_or(("", &def.name));
            let spec = match group {
                "" => &schema["properties"][key],
                group => &schema["properties"][group]["properties"][key],
            };
            if !def.scopes.contains(ScopeMask::GLOBAL) {
                assert!(spec.is_null(), "{} is local", def.name);
                assert!(!set_under.contains_key(&format!("{group}.{key}")));
                continue;
            }
            assert!(spec.is_object(), "{} has a schema", def.name);
            if let Some(default) = toml_json(&default_of(def)) {
                assert!(
                    valid(spec, &default),
                    "{}'s default {default} fits {spec}",
                    def.name
                );
                assert!(
                    set_under.contains_key(&format!("{group}.{key}")),
                    "{} = … under [{group}]",
                    def.name
                );
                checked += 1;
            }
        }
        assert!(checked > 100, "the registry's options: {checked}");
        assert_eq!(
            schema["additionalProperties"],
            json!(false),
            "an unknown table is an error"
        );
        let settings = json!({ "version": 1, "mytop": 4, "font": { "size": 12.5 } });
        assert!(valid(&schema, &settings), "settings.toml's top level");
        assert!(
            !valid(&schema, &json!({ "fonts": { "size": 12 } })),
            "a misspelt table"
        );
        assert!(
            !valid(&schema, &json!({ "font": { "sise": 12 } })),
            "a misspelt key"
        );
        assert!(!valid(&schema, &json!({ "mytop": 12 })), "out of range");
    }

    #[test]
    fn a_refreshed_schema_keeps_the_options_of_packages_not_loaded_yet() {
        let entries = schema_entries(&all_options());
        let mut schema = schema_json(&entries);
        let old = json!({ "properties": {
            "keys": { "properties": { "mode_map": { "type": "boolean" } } },
            "mine": { "type": "object", "properties": { "greeting": { "type": "string" } } },
            "frame": { "type": "object", "properties": {
                "lazy_key": { "type": "boolean" },
                "opacity": { "type": "boolean" },
            } },
        } });
        keep_undefined(&mut schema, old, &entries);
        assert!(schema["properties"]["keys"]["properties"]["mode_map"].is_null());
        assert_eq!(
            schema["properties"]["mine"]["properties"]["greeting"]["type"],
            json!("string")
        );
        let table = &schema["properties"]["frame"]["properties"];
        assert_eq!(table["lazy_key"]["type"], json!("boolean"));
        assert_eq!(
            table["opacity"]["type"],
            json!("integer"),
            "the registry's own wins"
        );
    }

    #[test]
    fn a_revert_during_a_write_depends_on_whether_the_write_succeeded() {
        for saved in [true, false] {
            let mut ed = all_options();
            let id = option_id(&ed, "frame.opacity").expect("defined");
            let record = |ed: &mut Editor, from, to| {
                let mut edit = ed
                    .ext
                    .get::<Settings>()
                    .and_then(|s| s.edits.get("frame.opacity"))
                    .cloned()
                    .unwrap_or_else(|| Edit::new(ed, live(ed, id).unwrap(), Value::Int(from)));
                edit.value = Value::Int(to);
                ed.ext
                    .get_or_default::<Settings>()
                    .record(Arc::from("frame.opacity"), edit);
            };
            record(&mut ed, 100, 80);
            let writing = snapshot(&mut ed, None);
            assert_eq!(writing[0].value, Value::Int(80));
            record(&mut ed, 80, 100);
            finish_write(&mut ed, if saved { &writing } else { &[] });
            assert_eq!(pending_edit(&ed, id).is_some(), saved);
            if saved {
                let changes = snapshot(&mut ed, None);
                assert_eq!(changes[0].value, Value::Int(100));
                assert!(changes[0].reset);
                finish_write(&mut ed, &changes);
            }
            assert!(pending(&ed).next().is_none());
        }
    }

    #[test]
    fn a_table_of_lists_or_tables_round_trips_and_checks_nested_items() {
        let list = OptType::List(Box::new(OptType::Str));
        let programs = r#"rust = ["rust-analyzer", "--stdio", "a,b=c", "C:\\bin"]"#;
        let nested = r#"languages = { "rust.test" = ["a,b", "c"] }"#;
        for (item, text) in [(list.clone(), programs), (OptType::Map(Box::new(list)), nested)] {
            let ty = OptType::Map(Box::new(item.clone()));
            let Ok(Value::Map(parsed)) = parse_value(Some(&ty), text) else {
                panic!("settings input {text}");
            };
            assert_eq!(entries_text(&item, &parsed), text);
            assert!(parse_value(Some(&ty), &text.replace("\"a,b", "1, \"a,b")).is_err());
        }
    }

    #[test]
    fn a_toml_literal_can_contain_delimiters_and_a_trailing_backslash() {
        let list = OptType::List(Box::new(OptType::Str));
        let text = r#"one = ['[', '"', 'x,y', 'C:\'], two = ['b']"#;
        let expected = r#"one = ["[", "\"", "x,y", "C:\\"], two = ["b"]"#;
        assert_eq!(entries_text(&list, &entries(&list, text).unwrap()), expected);
        assert!(entries(&list, "one = ['unterminated]").is_err());

        let path = "root = Sam's files";
        assert_eq!(
            entries(&OptType::Str, path).unwrap()["root"],
            Value::from("Sam's files")
        );
    }

    #[test]
    fn quoted_table_entries_round_trip() {
        let paths = BTreeMap::from([
            (Arc::from(r"C:\new"), Value::from(r"C:\temp")),
            (Arc::from(r"\\host\share"), Value::from(r#"C:\path, "x""#)),
        ]);
        let quotes = BTreeMap::from([
            (Arc::from(r"key,\"), Value::from(r"\\host\share, dir\")),
            (Arc::from(r#"a="b",c"#), Value::from(r#""a\",b\""#)),
            (Arc::from(r"a,b\"), Value::from(r"\\host\path,Ä\")),
            (Arc::from(r"a=c\\"), Value::from(r#"ends in "quotes",\\"#)),
            (Arc::from("b"), Value::from("}")),
        ]);
        for values in [&paths, &quotes] {
            let text = entries_text(&OptType::Str, values);
            assert_eq!(
                entries(&OptType::Str, &text).ok().as_ref(),
                Some(values),
                "{text}"
            );
        }
        assert_eq!(
            entries_text(&OptType::Str, &paths),
            r#"C:\new = C:\temp, \\host\share = "C:\path, \"x\"""#,
            "a backslash needs no quotes"
        );
        let typed = r#""C:\new" = "C:\temp", "\\host\share" = "C:\path, \"x\"""#;
        for (typed, expected) in [(typed, Some(paths)), ("k = \"open", None)] {
            assert_eq!(entries(&OptType::Str, typed).ok(), expected, "{typed}");
        }
    }
}
