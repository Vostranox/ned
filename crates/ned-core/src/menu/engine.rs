// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! The menu stack shares an unselected card so commands still act on the original window.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, FrameId, KeymapId, Pos, SubId, UnitId, ViewId};
use ned_display::{CorePhase, Key, KeyCode, KeySeq, parse_keys};
use ned_store::StoreService;
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;

use super::history;
pub use super::layout::Arrangement;
use super::layout::{Card, HINT_GAP, Laid, Look, layout};
use super::navigate::{self, Focus};
use super::spec::{MenuOption, MenuSpec, OptionKind, SuffixAction, split_files};
use crate::buffer::{BufferFlags, BufferKind, BufferSpec};
use crate::command::StaticPlace;
use crate::command::args::{
    ArgSpec, ArgValue, Args, Initial, MANY_SEPARATOR, SourceSpec, literal_fields, split_many,
};
use crate::command::def::{CmdError, CmdFlags, CmdResult, CommandDef, Handler};
use crate::command::dispatch::{CommandEnd, PostInvocationHook, run_nested};
use crate::command::invocation::{Invocation, InvokeOrigin};
use crate::cx::{AsyncCx, Cx, ReadCx};
use crate::editor::Editor;
use crate::event::bus::{Scope, Subscription};
use crate::event::kinds::EventKind;
use crate::face::{FaceSpec, Weight, ensure_face, palette_face};
use crate::keymap::describe;
use crate::keymap::map::{Binding, Predicate, define_predicate, holds_in, named_predicate};
use crate::keymap::resolve::{Found, KeyCtx};
use crate::keymap::transient::{Keep, Transient, TransientId, pop_transient, push_transient};
use crate::option::{OptType, opt};
use crate::redisplay::frame_layout::echo_text_cols;
use crate::registry::{OwnerClass, RegisterError, Registrar};
use crate::section::{SectionDoc, SectionWriter, render_inline};
use crate::value::{Callback, Value};
use crate::view::config::{self, WindowConfig};
use crate::view::float::{self, FloatAnchor};
use crate::view::frame::metrics_of;
use crate::view::ops::selected;

crate::declare_options! {
    /// The most rows of the menus' card, at most half the frame's: every menu shows in a card nine tenths
    /// of the frame wide, its groups laid out from the top left, as tall as its rows up to
    /// this many (`ui.menu_height = fit`) or always this tall (`fixed`). A taller menu scrolls in the card as
    /// point moves (`\<menu>\[menu.next_item]`, `\[menu.isearch_forward]`) or a page at a time (`\[menu.scroll_up]`, `\[menu.scroll_down]`), a scrollbar showing where.
    /// The default is the rows of git's tallest menus in the card (the diff's, the dispatch's and the
    /// submodule's, with the card's title, blank and bottom rows) in a 240-column frame, so each menu
    /// shows whole there, its bottom row with the hint and the previews too.
    pub MENU_ROWS: u32 = "ui.menu_rows", default 18, scopes GLOBAL, flags PERSIST,
        type OptType::Int { min: 3, max: 200 }, example 12;
    /// How tall the menus' card is: `fit`, as tall as the menu's rows (up to `ui.menu_rows`), so no empty
    /// strip shows under them, or `fixed`, always `ui.menu_rows` rows, so the card keeps its size and place
    /// whatever the menu.
    pub MENU_HEIGHT: MenuHeight = "ui.menu_height", default MenuHeight::Fit, scopes GLOBAL, flags PERSIST,
        example MenuHeight::Fixed;
}

crate::option_enum! {
    /// How tall the menus' card is (`ui.menu_height`).
    pub enum MenuHeight {
        /// As tall as the menu's rows, up to `ui.menu_rows`.
        Fit = "fit",
        /// Always `ui.menu_rows` rows.
        Fixed = "fixed",
    }
}

pub const MENU_MAP: &str = "menu";
pub const MENU_BUFFER: &str = "menu";
const MENU_KIND: &str = "menu";

pub const KEY_FACE: &str = "menu-key";
pub const INACTIVE_FACE: &str = "menu-inactive";
pub const TITLE_FACE: &str = "menu-title";
pub const GROUP_FACE: &str = "menu-group";
pub const TOGGLE_FACE: &str = "menu-toggle";
pub const FLAG_FACE: &str = "menu-flag";
pub const HINT_FACE: &str = "menu-hint";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum MenuKey {
    Switch(usize),
    Option(usize),
    Suffix(usize, usize),
}

/// Conditional suffixes can share a key. Definition order breaks ties.
type KeyIndex = FxHashMap<String, SmallVec<[MenuKey; 1]>>;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Shown {
    #[default]
    Apt,
    Inapt,
    Hidden,
}

#[derive(Clone, Debug, Default)]
struct Conditions {
    /// By group, then by suffix; empty for a menu without conditions.
    suffixes: Vec<Vec<Shown>>,
    /// Bind conditional keys only while a suffix is visible.
    live: FxHashSet<String>,
}

impl Conditions {
    fn of(&self, g: usize, i: usize) -> Shown {
        self.suffixes
            .get(g)
            .and_then(|group| group.get(i))
            .copied()
            .unwrap_or_default()
    }
}

#[derive(Clone, Debug)]
pub struct OpenMenu {
    pub spec: Rc<MenuSpec>,
    keys: Rc<KeyIndex>,
    pub args: Vec<Arc<str>>,
    /// The first edit captures the arguments after any buffer-specific initialization.
    before_edit: Option<Vec<Arc<str>>>,
    /// Arguments supplied by the definition that the user has not chosen explicitly.
    implicit: Vec<Arc<str>>,
    drafts: Rc<Drafts>,
    edits: Edits,
    pub detail: u8,
    transient: Option<TransientId>,
    reading: Option<usize>,
    pending_read: Option<u64>,
    view: Option<ViewId>,
    /// Where it stands in the history (`\[menu.history_previous]`), and the arguments it had before.
    history: Option<(usize, Vec<Arc<str>>)>,
    /// The window it acts on, where its conditions are evaluated.
    target: Option<ViewId>,
    frame: Option<FrameId>,
    conditions: Rc<Conditions>,
    help: bool,
    arranged: Option<Arrangement>,
}

impl OpenMenu {
    pub fn args_changed(&self) -> bool {
        self.before_edit.as_ref().is_some_and(|args| *args != self.args)
    }

    pub fn is_implicit(&self, word: &str) -> bool {
        self.history.is_none() && self.implicit.iter().any(|arg| &**arg == word)
    }

    /// The parent supplied these arguments for this opening, outside the editable definition.
    fn replace_definition(&mut self, mut spec: Rc<MenuSpec>, keys: Rc<KeyIndex>) {
        if !self.spec.inherited.is_empty() {
            let open = Rc::make_mut(&mut spec);
            open.inherited.clone_from(&self.spec.inherited);
            open.subject.clone_from(&self.spec.subject);
        }
        self.spec = spec;
        self.keys = keys;
    }

    pub fn edited(&self, id: &str) -> bool {
        self.edits.contains_key(id)
    }

    /// A shared picker uses this to offer values for the option that opened it.
    pub fn reading(&self) -> Option<&MenuOption> {
        self.spec.options.get(self.reading?)
    }

    pub fn arrangement(&self) -> Option<&Arrangement> {
        self.arranged.as_ref()
    }
}

/// Only static menus keep their source here. Generators apply edits before filling in values.
struct Definition {
    base: Option<Rc<MenuSpec>>,
    spec: Rc<MenuSpec>,
    keys: Rc<KeyIndex>,
    bindings: UnitId,
    class: OwnerClass,
}

/// An empty value records an explicit clear. Untouched controls use the current defaults.
type Edits = FxHashMap<Arc<str>, Vec<Arc<str>>>;

#[derive(Debug, Default)]
struct Drafts(RefCell<FxHashMap<Arc<str>, Edits>>);

/// A menu still open on the previous query can only save edits to its old drafts.
pub fn discard_drafts(ed: &mut Editor, b: BufferId) {
    if let Some(buffer) = ed.buffers.get_mut(b) {
        buffer.ext.remove::<Rc<Drafts>>();
    }
}

#[derive(Default)]
struct Menus {
    next_read: u64,
    specs: FxHashMap<Arc<str>, Definition>,
    keymaps: FxHashMap<Arc<str>, KeymapId>,
    /// The open menus, the innermost last.
    open: Vec<OpenMenu>,
    set: FxHashMap<Arc<str>, Vec<Arc<str>>>,
    /// The arguments each menu's last suffix ran with.
    last: FxHashMap<Arc<str>, Vec<Arc<str>>>,
    /// Item ranges in menu buffer order.
    places: Vec<(Range<Pos>, MenuKey)>,
    rows: usize,
    laid: Option<(usize, u32)>,
    /// Keep untruncated labels for the echo area.
    cut: Vec<(MenuKey, String)>,
    quiet: bool,
    bottom: Option<MenuKey>,
    suspended: Option<Suspended>,
    preloading: bool,
}

struct Suspended {
    /// Empty until the help page opens.
    menus: Vec<OpenMenu>,
    focus: Option<Focus>,
    frame: FrameId,
    windows: WindowConfig,
    /// The menu and the key of the item described; `None` for the menu's own page.
    item: Option<(Arc<str>, Arc<str>)>,
    help: Option<(ViewId, BufferId)>,
    transient: Option<TransientId>,
}

#[derive(Clone, Debug)]
pub enum Pressed {
    Switch {
        arg: Arc<str>,
        on: bool,
    },
    Option {
        /// Its argument (`--author=`; empty for an option of switches, whose value is the flag).
        arg: Arc<str>,
        value: Option<Arc<str>>,
    },
    NeedsValue {
        option: usize,
        prompt: Arc<str>,
        source: Option<Arc<str>>,
        multi: bool,
        initial: Option<Arc<str>>,
    },
    Suffix {
        menu: Arc<str>,
        action: SuffixAction,
        args: Vec<Arc<str>>,
        plain: bool,
    },
}

fn keymap_name(name: &str) -> String {
    format!("menu:{name}")
}

fn canonical(keys: &str) -> Option<String> {
    parse_keys(keys).ok().map(|k| k.to_string())
}

fn key_index(spec: &MenuSpec) -> KeyIndex {
    let switches = spec
        .switches
        .iter()
        .enumerate()
        .map(|(i, s)| (&s.key, MenuKey::Switch(i)));
    let options = spec
        .options
        .iter()
        .enumerate()
        .map(|(i, o)| (&o.key, MenuKey::Option(i)));
    let suffixes = spec.groups.iter().enumerate().flat_map(|(g, group)| {
        group
            .suffixes
            .iter()
            .enumerate()
            .map(move |(i, s)| (&s.key, MenuKey::Suffix(g, i)))
    });
    let mut index = KeyIndex::default();
    for (key, item) in switches.chain(options).chain(suffixes) {
        if let Some(key) = canonical(key) {
            index.entry(key).or_default().push(item);
        }
    }
    index
}

fn all_conditional(spec: &MenuSpec, items: &[MenuKey]) -> bool {
    items.iter().all(|item| match *item {
        MenuKey::Suffix(g, i) => spec
            .groups
            .get(g)
            .and_then(|group| Some(group.suffixes.get(i)?.conditional(group)))
            .unwrap_or(false),
        MenuKey::Switch(_) | MenuKey::Option(_) => false,
    })
}

/// A hidden item leaves the key to the shared menu map, including its quit key.
fn live_key(k: &KeyCtx<'_>) -> bool {
    let key = KeySeq::Keys(SmallVec::from_slice(k.keys())).to_string();
    top(k.editor()).is_some_and(|menu| menu.conditions.live.contains(&key))
}

fn is_letter(key: &Key) -> bool {
    key.is_printable() && matches!(key.code(), KeyCode::Char(c) if c.is_alphabetic())
}

fn menu_letter(k: &KeyCtx<'_>) -> bool {
    // Text committed by an input method has no corresponding key.
    k.keys().last().is_none_or(is_letter) && top(k.editor()).is_some()
}

pub(crate) fn letter_after_prefix(ed: &Editor, map: KeymapId, keys: &[Key]) -> bool {
    keys.len() > 1 && keys.last().is_some_and(is_letter) && active_map(ed) == Some(map)
}

fn check_conditions(ed: &Editor, spec: &MenuSpec) -> Result<(), RegisterError> {
    match spec.conditions().find(|name| named_predicate(ed, name).is_none()) {
        Some(name) => Err(RegisterError::Unknown {
            what: "menu condition",
            name: Arc::clone(name),
        }),
        None => Ok(()),
    }
}

pub fn define(reg: &mut Registrar<'_>, spec: MenuSpec) -> Result<(), RegisterError> {
    let base = Rc::new(spec);
    if super::edit::has_edits(reg.editor(), &base.name) {
        base.validate()?;
        super::edit::prepare(reg.editor(), &base);
        let edited = edited(reg.editor(), &base);
        match install_definition(reg, Rc::new(edited), Some(Rc::clone(&base))) {
            Ok(()) => return Ok(()),
            Err(error) => reg
                .editor()
                .message(format!("{error}: menu {} opens without its edits", base.name)),
        }
    }
    install_definition(reg, Rc::clone(&base), Some(base))
}

/// Drop arguments hidden by edits so commands can't use switches the menu no longer shows.
fn edited(ed: &Editor, base: &Rc<MenuSpec>) -> MenuSpec {
    let mut spec = (**base).clone();
    super::edit::apply(ed, &mut spec);
    let shown = |id: &Arc<str>| {
        base.entries()
            .any(|e| e.id == id && e.action.is_none() && e.detail != 0)
    };
    spec.switches.retain(|s| s.detail != 0 || !shown(&s.id));
    spec.options.retain(|o| o.detail != 0 || !shown(&o.id));
    spec.unedited = Some(Rc::clone(base));
    spec
}

pub fn define_generated(reg: &mut Registrar<'_>, spec: MenuSpec) -> Result<(), RegisterError> {
    install_definition(reg, Rc::new(spec), None)
}

fn install_definition(
    reg: &mut Registrar<'_>,
    spec: Rc<MenuSpec>,
    base_spec: Option<Rc<MenuSpec>>,
) -> Result<(), RegisterError> {
    spec.validate()?;
    check_conditions(reg.editor(), &spec)?;
    preload_at_startup(reg.editor());
    let name = Arc::clone(&spec.name);
    let map = keymap_name(&name);
    let km = reg.keymap(&map);
    let base = reg.keymap(MENU_MAP);
    if let Some(keymap) = reg.editor().reg.keymaps.get_mut(km)
        && !keymap.parents.contains(&base)
    {
        keymap.parents.push(base);
    }
    let class = reg.class();
    let definition = bind_keys(reg.editor(), spec, base_spec, class)?;
    let menus = reg.editor().ext.get_or_default::<Menus>();
    let previous = menus.specs.insert(Arc::clone(&name), definition);
    menus.keymaps.insert(Arc::clone(&name), km);
    reg.record(move |cx| {
        let menus = cx.editor().ext.get_or_default::<Menus>();
        let removed = match previous {
            Some(previous) => menus.specs.insert(name, previous),
            None => menus.specs.remove(&name),
        };
        if let Some(old) = removed {
            crate::unit::rollback(cx, old.bindings);
        }
    });
    Ok(())
}

// Bindings have a separate lifetime so a scheme can replace them without removing
// the definition. Roll back partial bindings if a later key fails.
fn bind_keys(
    ed: &mut Editor,
    spec: Rc<MenuSpec>,
    base: Option<Rc<MenuSpec>>,
    class: OwnerClass,
) -> Result<Definition, RegisterError> {
    let map = keymap_name(&spec.name);
    let bindings = ed.units.open(&map);
    let mut reg = Registrar::new(ed, bindings, class);
    let keys = Rc::new(key_index(&spec));
    let mut bound: FxHashSet<String> = FxHashSet::default();
    let mut made = Vec::new();
    for (key, _) in spec.keys() {
        let Some(canonical) = canonical(key) else {
            continue;
        };
        if !bound.insert(canonical.clone()) {
            continue;
        }
        let dispatch = Binding::command("menu.dispatch");
        let binding = match keys.get(&canonical) {
            Some(items) if all_conditional(&spec, items) => Binding::when(dispatch, Predicate::Key(live_key)),
            _ => dispatch,
        };
        match crate::keymap::map::bind(&mut reg, &map, key, binding) {
            Ok(done) => made.push(done),
            Err(error) => {
                let ed = reg.editor();
                for done in made.iter().rev() {
                    crate::keymap::map::unbind(ed, done);
                }
                drop(ed.units.take_inverses(bindings));
                return Err(error);
            }
        }
    }
    Ok(Definition {
        base,
        spec,
        keys,
        bindings,
        class,
    })
}

pub(super) fn base(ed: &Editor, name: &str) -> Option<Rc<MenuSpec>> {
    ed.ext.get::<Menus>()?.specs.get(name)?.base.clone()
}

pub(super) fn bases(ed: &Editor) -> impl Iterator<Item = &Rc<MenuSpec>> {
    ed.ext
        .get::<Menus>()
        .into_iter()
        .flat_map(|menus| menus.specs.values())
        .filter_map(|definition| definition.base.as_ref())
}

pub(super) fn reapply(cx: &mut Cx<'_>, name: &str) {
    let Some(base) = base(cx.editor(), name) else {
        return;
    };
    let spec = edited(cx.editor(), &base);
    if let Err(error) = spec.validate() {
        cx.editor().message(error.to_string());
        return;
    }
    let Some(old) = cx.editor().ext.get_or_default::<Menus>().specs.get(name) else {
        return;
    };
    let (bindings, class, working) = (old.bindings, old.class, Rc::clone(&old.spec));
    crate::unit::rollback(cx, bindings);
    let definition = match bind_keys(cx.editor(), Rc::new(spec), Some(Rc::clone(&base)), class) {
        Ok(definition) => definition,
        Err(error) => {
            cx.editor().message(error.to_string());
            match bind_keys(cx.editor(), working, Some(base), class) {
                Ok(definition) => definition,
                Err(_) => return,
            }
        }
    };
    cx.editor()
        .ext
        .get_or_default::<Menus>()
        .specs
        .insert(Arc::clone(&definition.spec.name), definition);
    refresh_open(cx, name);
}

pub fn refresh_open(cx: &mut Cx<'_>, name: &str) {
    let Some((spec, keys)) = definition(cx.editor(), name) else {
        return;
    };
    let menus = cx.editor().ext.get_or_default::<Menus>();
    let suspended = menus.suspended.iter_mut().flat_map(|s| s.menus.iter_mut());
    for menu in menus.open.iter_mut().chain(suspended) {
        if &*menu.spec.name == name {
            let reading = menu.reading.and_then(|i| menu.spec.options.get(i));
            menu.reading = reading.and_then(|o| spec.options.iter().position(|n| n.id == o.id));
            menu.args = canonical_args(&spec, &menu.args);
            if let Some(initial) = &mut menu.before_edit {
                *initial = canonical_args(&spec, initial);
            }
            menu.detail = spec.detail;
            menu.replace_definition(Rc::clone(&spec), Rc::clone(&keys));
            menu.conditions = Rc::default();
            menu.arranged = None;
        }
    }
    if top(cx.editor()).is_some_and(|m| &*m.spec.name == name) {
        let _ = reload(cx, name, false);
    }
}

pub fn names(ed: &Editor) -> Vec<Arc<str>> {
    let mut names: Vec<Arc<str>> = ed
        .ext
        .get::<Menus>()
        .map(|menus| menus.specs.keys().cloned().collect())
        .unwrap_or_default();
    names.sort_unstable();
    names
}

pub fn spec(ed: &Editor, name: &str) -> Option<Rc<MenuSpec>> {
    definition(ed, name).map(|(spec, _)| spec)
}

fn definition(ed: &Editor, name: &str) -> Option<(Rc<MenuSpec>, Rc<KeyIndex>)> {
    let def = ed.ext.get::<Menus>()?.specs.get(name)?;
    Some((Rc::clone(&def.spec), Rc::clone(&def.keys)))
}

pub fn top(ed: &Editor) -> Option<&OpenMenu> {
    ed.ext
        .get::<Menus>()?
        .open
        .last()
        .filter(|menu| menu.frame == ed.focused_frame())
}

/// The live parent of a submenu, before dispatch closes the stack.
pub fn parent(ed: &Editor) -> Option<&OpenMenu> {
    top(ed)?;
    ed.ext.get::<Menus>()?.open.iter().rev().nth(1)
}

pub fn top_for_help(ed: &Editor) -> Option<&OpenMenu> {
    let menus = ed.ext.get::<Menus>()?;
    menus
        .open
        .last()
        .or_else(|| menus.suspended.as_ref()?.menus.last())
        .filter(|menu| menu.frame == ed.focused_frame())
}

pub fn open_names(ed: &Editor) -> Vec<Arc<str>> {
    let Some(menus) = ed.ext.get::<Menus>() else {
        return Vec::new();
    };
    let suspended = menus.suspended.iter().flat_map(|s| s.menus.iter());
    let mut names: Vec<Arc<str>> = menus
        .open
        .iter()
        .chain(suspended)
        .map(|m| Arc::clone(&m.spec.name))
        .collect();
    names.dedup();
    names
}

pub fn depth(ed: &Editor) -> usize {
    ed.ext.get::<Menus>().map_or(0, |m| m.open.len())
}

pub fn args(ed: &Editor) -> Vec<Arc<str>> {
    top(ed).map(|m| m.args.clone()).unwrap_or_default()
}

pub fn last_args(ed: &Editor, name: &str) -> Vec<Arc<str>> {
    ed.ext
        .get::<Menus>()
        .and_then(|m| m.last.get(name).cloned())
        .unwrap_or_default()
}

/// A second menu can run while the first command waits for a picker.
pub struct MenuCall {
    pub name: Arc<str>,
    pub command: Arc<str>,
    pub args: Vec<Arc<str>>,
}

tokio::task_local! {
    static MENU_CALL: Rc<MenuCall>;
}

pub fn invoked(inv: &Invocation) -> Option<Rc<MenuCall>> {
    if inv.origin != InvokeOrigin::Menu {
        return None;
    }
    MENU_CALL.try_with(Rc::clone).ok()
}

fn session_value(ed: &Editor, name: &str) -> Option<Vec<Arc<str>>> {
    ed.ext.get::<Menus>().and_then(|m| m.set.get(name).cloned())
}

/// An explicitly empty value also takes precedence over a buffer's defaults.
pub fn has_override(cx: &ReadCx<'_>, name: &str) -> bool {
    session_value(cx.editor(), name).is_some() || history::saved(&cx.services().store, name).is_some()
}

/// Translates switch spellings at the store boundary. Files after `--` are literal operands.
fn translate_switches(args: &mut [Arc<str>], from: &str, to: &Arc<str>) {
    let flags = split_files(args).0.len();
    for arg in &mut args[..flags] {
        if arg.as_ref() == from {
            *arg = Arc::clone(to);
        }
    }
}

fn stored_args<'a>(spec: &MenuSpec, args: &'a [Arc<str>]) -> Cow<'a, [Arc<str>]> {
    let mut stored = Cow::Borrowed(args);
    for switch in &spec.switches {
        if let Some(name) = &switch.stored_as {
            translate_switches(stored.to_mut(), &switch.arg, name);
        }
    }
    stored
}

/// Absence means "inherit" when the menu that saved the arguments had no such switch.
fn record_switches(spec: &MenuSpec, args: &mut Vec<Arc<str>>) {
    for &(on, off) in spec.inherited_switches {
        if let Some(switch) = spec.switches.iter().find(|s| &*s.arg == on)
            && !switch.is_on(args)
        {
            args.insert(0, Arc::from(off));
        }
    }
}

fn inherit_switches(spec: &MenuSpec, mut args: Vec<Arc<str>>) -> Vec<Arc<str>> {
    for &(on, off) in spec.inherited_switches {
        let flags = split_files(&args).0;
        if let Some(at) = flags.iter().position(|a| &**a == off) {
            args.remove(at);
        } else if let Some(switch) = spec.switches.iter().find(|s| &*s.arg == on)
            && switch.is_on(&spec.value)
            && !switch.is_on(&args)
        {
            args.insert(0, Arc::clone(&switch.arg));
        }
    }
    args
}

fn restore_args(spec: &MenuSpec, mut args: Vec<Arc<str>>) -> Vec<Arc<str>> {
    for switch in &spec.switches {
        if let Some(name) = &switch.stored_as {
            translate_switches(&mut args, name, &switch.arg);
        }
    }
    resolve_conflicts(spec, &mut args, None);
    args
}

struct SavedArgs {
    stored: Vec<Arc<str>>,
    active: Vec<Arc<str>>,
    unsupported: Vec<Arc<str>>,
}

fn checked_saved(store: &StoreService, spec: &MenuSpec) -> Option<SavedArgs> {
    let stored = history::saved(store, &spec.name)?;
    let saved = restore_args(spec, stored.clone());
    let supported = canonical_args(spec, &saved);
    let (active, unsupported) = saved.into_iter().partition(|arg| {
        supported.contains(arg) || spec.inherited_switches.iter().any(|&(_, off)| &**arg == off)
    });
    Some(SavedArgs {
        stored,
        active,
        unsupported,
    })
}

/// Only prune arguments missing from the unedited definition. Edits and repository state
/// can hide valid saved arguments.
fn saved_cleaned(cx: &mut Cx<'_>, spec: &MenuSpec) -> Option<Vec<Arc<str>>> {
    let store = &cx.services().store;
    let saved = checked_saved(store, spec)?;
    if saved.unsupported.is_empty() {
        return Some(saved.active);
    }
    let unedited = spec.unedited.as_deref().unwrap_or(spec);
    let whole = checked_saved(store, unedited)?;
    if whole.unsupported.is_empty() {
        return Some(saved.active);
    }
    history::clean_saved(
        store,
        &spec.name,
        &whole.stored,
        &stored_args(unedited, &whole.active),
    );
    let gone: Vec<&str> = whole.unsupported.iter().map(|a| &**a).collect();
    let message = format!(
        "{}: its saved value dropped {}, which the menu no longer has",
        spec.name,
        gone.join(" ")
    );
    cx.editor().message(message);
    Some(saved.active)
}

fn defaults(cx: &mut Cx<'_>, spec: &MenuSpec) -> (Vec<Arc<str>>, bool) {
    let saved = session_value(cx.editor(), &spec.name).or_else(|| saved_cleaned(cx, spec));
    let implicit = saved.is_none();
    let args = saved.unwrap_or_else(|| spec.value.clone());
    (inherit_switches(spec, args), implicit)
}

fn initial(cx: &mut Cx<'_>, spec: &MenuSpec) -> (Vec<Arc<str>>, Vec<Arc<str>>) {
    let (mut args, implicit) = defaults(cx, spec);
    for (arg, on) in &spec.init {
        match split_files(&args).0.iter().position(|a| a == arg) {
            Some(at) if !on => {
                args.remove(at);
            }
            None if *on => args.insert(0, Arc::clone(arg)),
            _ => {}
        }
    }
    let implicit = if implicit {
        split_files(&args).0.to_vec()
    } else {
        Vec::new()
    };
    (args, implicit)
}

pub fn value(ed: &Editor, store: &StoreService, name: &str) -> Option<Vec<Arc<str>>> {
    match spec(ed, name) {
        Some(spec) => Some(value_of(ed, store, &spec)),
        None => session_value(ed, name).or_else(|| history::saved(store, name)),
    }
}

pub fn value_of(ed: &Editor, store: &StoreService, spec: &MenuSpec) -> Vec<Arc<str>> {
    let args = session_value(ed, &spec.name)
        .or_else(|| checked_saved(store, spec).map(|saved| saved.active))
        .unwrap_or_else(|| spec.value.clone());
    inherit_switches(spec, args)
}

/// Saved values are unchecked until the menu is defined.
pub fn command_value(cx: &mut Cx<'_>, name: &str) -> Option<Vec<Arc<str>>> {
    match spec(cx.editor(), name) {
        Some(spec) => Some(command_value_of(cx, &spec)),
        None => session_value(cx.editor(), name).or_else(|| history::saved(&cx.services().store, name)),
    }
}

/// Reading saved arguments here also removes unsupported ones from the store.
/// For temporarily hidden arguments, pass the spec that shows them.
pub fn command_value_of(cx: &mut Cx<'_>, spec: &MenuSpec) -> Vec<Arc<str>> {
    let (value, _) = defaults(cx, spec);
    if spec.unedited.is_some() {
        canonical_args(spec, &value)
    } else {
        value
    }
}

/// Push the menu and its keymap without showing the card.
pub fn start(cx: &mut Cx<'_>, name: &str) -> CmdResult {
    start_with(cx, name, |_, _| {})
}

fn start_with(
    cx: &mut Cx<'_>,
    name: &str,
    init: impl FnOnce(Option<&OpenMenu>, &mut Rc<MenuSpec>),
) -> CmdResult {
    if definition(cx.editor(), name).is_none() {
        super::edit::rebuild(cx, name);
    }
    let (mut spec, keys) =
        definition(cx.editor(), name).ok_or_else(|| CmdError::user(format!("No menu named {name}")))?;
    // Only submenus in the same frame can share a card and dispatch stack.
    if depth(cx.editor()) > 0 && top(cx.editor()).is_none() {
        close_all(cx);
    }
    take_suspended(cx);
    init(top(cx.editor()), &mut spec);
    let (args, implicit) = initial(cx, &spec);
    navigate::end(cx);
    let transient = keymap_of(cx.editor(), name).map(|keymap| push_keys(cx, keymap));
    let detail = spec.detail;
    let ed = cx.editor();
    let frame = ed.focused_frame();
    let target = match top(ed) {
        Some(below) => below.target,
        None => frame.and_then(|frame| selected(ed, frame)),
    };
    let drafts = target
        .and_then(|v| ed.views.get(v))
        .and_then(|v| ed.buffers.get_mut(v.buffer))
        .map(|b| Rc::clone(b.ext.get_or_default::<Rc<Drafts>>()))
        .unwrap_or_default();
    let edits = drafts.0.borrow_mut().remove(name).unwrap_or_default();
    let args = collect_args(&spec, |id| edits.get(id).unwrap_or(&args), |_| true);
    ed.ext.get_or_default::<Menus>().open.push(OpenMenu {
        spec,
        keys,
        args,
        before_edit: None,
        implicit,
        drafts,
        edits,
        detail,
        transient,
        reading: None,
        pending_read: None,
        view: None,
        history: None,
        target,
        frame,
        conditions: Rc::default(),
        help: false,
        arranged: None,
    });
    cx.editor().ext.get_or_default::<Menus>().bottom = None;
    redraw(cx);
    Ok(())
}

pub fn reload(cx: &mut Cx<'_>, name: &str, keep_layout: bool) -> CmdResult {
    let Some((spec, keys)) = definition(cx.editor(), name) else {
        return Err(CmdError::user(format!("No menu named {name}")));
    };
    if !top(cx.editor()).is_some_and(|m| &*m.spec.name == name) {
        return Ok(());
    }
    let focus = navigate::focus(cx.editor());
    navigate::end(cx);
    let Some(top) = cx.editor().ext.get_or_default::<Menus>().open.last_mut() else {
        return Ok(());
    };
    top.detail = spec.detail;
    top.replace_definition(spec, keys);
    if !keep_layout {
        top.arranged = None;
    }
    if let Some(old) = top.transient.take() {
        pop_transient(cx, old);
        if let Some(keymap) = keymap_of(cx.editor(), name) {
            let transient = push_keys(cx, keymap);
            if let Some(top) = cx.editor().ext.get_or_default::<Menus>().open.last_mut() {
                top.transient = Some(transient);
            }
        }
    }
    redraw(cx);
    if let Some(buf) = menu_buffer(cx.editor()) {
        cx.editor().flush(buf);
    }
    navigate::refocus(cx, focus.as_ref());
    Ok(())
}

fn keymap_of(ed: &Editor, name: &str) -> Option<KeymapId> {
    ed.ext.get::<Menus>()?.keymaps.get(name).copied()
}

pub(crate) fn active_map(ed: &Editor) -> Option<KeymapId> {
    keymap_of(ed, &top(ed)?.spec.name)
}

/// Inspecting a key needs the same menu keymap that was active when help was invoked.
pub(crate) fn inspecting(ed: &Editor, map: KeymapId, command: &str) -> bool {
    command == "help.describe_key" && active_map(ed) == Some(map)
}

fn push_keys(cx: &mut Cx<'_>, keymap: KeymapId) -> TransientId {
    let pushed = Rc::new(Cell::new(None::<TransientId>));
    let ended = Rc::clone(&pushed);
    let on_exit = Callback::Rust(Rc::new(move |cx: &mut Cx<'_>, _: &[Value]| {
        if let Some(id) = ended.get() {
            ended_transient(cx, id);
        }
        Ok(Value::Nil)
    }));
    let id = push_transient(
        cx,
        Transient {
            keymap,
            keep: Keep::WhileInMap,
            timeout: None,
            on_exit: Some(on_exit),
            echo: None,
        },
    );
    pushed.set(Some(id));
    id
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reading {
    id: u64,
    depth: usize,
}

/// Prompts have their own key scope. Keep the card's keys in the original window
/// while the reader prepares a prompt or waits for a write to finish.
pub fn begin_read(cx: &mut Cx<'_>) -> Option<Reading> {
    navigate::end(cx);
    let menus = cx.editor().ext.get_mut::<Menus>()?;
    let depth = menus.open.len();
    let top = menus.open.last_mut()?;
    menus.next_read += 1;
    top.pending_read = Some(menus.next_read);
    Some(Reading {
        id: menus.next_read,
        depth,
    })
}

/// An answer belongs only to the opening that asked for it, while still on top.
pub fn finish_read(cx: &mut Cx<'_>, reading: &Reading) -> CmdResult {
    let ed = cx.editor();
    let menus = ed.ext.get_or_default::<Menus>();
    let current = menus.open.len() == reading.depth;
    let stale = || CmdError::user("The menu closed while its value was read");
    let menu = menus
        .open
        .get_mut(reading.depth - 1)
        .filter(|m| m.pending_read == Some(reading.id))
        .ok_or_else(stale)?;
    menu.pending_read = None;
    menu.reading = None;
    if !current {
        return Err(stale());
    }
    let frame = menu.frame;
    if frame != ed.focused_frame() && frame.and_then(|f| selected(ed, f)).is_none() {
        close_all(cx);
        return Err(stale());
    }
    Ok(())
}

pub fn open(cx: &mut Cx<'_>, name: &str) -> CmdResult {
    open_with(cx, name, |_, _| {})
}

/// Initialize one opening from the parent without changing the registered definition.
pub fn open_with(
    cx: &mut Cx<'_>,
    name: &str,
    init: impl FnOnce(Option<&OpenMenu>, &mut Rc<MenuSpec>),
) -> CmdResult {
    start_with(cx, name, init)?;
    show_top(cx);
    Ok(())
}

fn show_top(cx: &mut Cx<'_>) {
    let Some(buf) = menu_buffer(cx.editor()).filter(|_| depth(cx.editor()) > 0) else {
        return;
    };
    let below = cx
        .editor()
        .ext
        .get_or_default::<Menus>()
        .open
        .iter()
        .rev()
        .find_map(|m| m.view);
    let view = match below {
        Some(view) if float::is_float(cx.editor(), view) => {
            refit_card(cx, view, buf);
            Some(view)
        }
        _ => show_card(cx, buf),
    };
    if let Some(view) = view {
        navigate::place(cx, view, 0);
    }
    if let Some(top) = cx.editor().ext.get_or_default::<Menus>().open.last_mut() {
        top.view = view;
    }
}

pub fn close(cx: &mut Cx<'_>) {
    let Some(menu) = cx.editor().ext.get_or_default::<Menus>().open.pop() else {
        return;
    };
    finish(cx, menu);
}

pub fn close_all(cx: &mut Cx<'_>) {
    while depth(cx.editor()) > 0 {
        close(cx);
    }
}

fn finish(cx: &mut Cx<'_>, menu: OpenMenu) {
    navigate::end(cx);
    cx.editor().ext.get_or_default::<Menus>().bottom = None;
    if let Some(id) = menu.transient {
        pop_transient(cx, id);
    }
    if depth(cx.editor()) > 0 {
        let view = menu.view;
        let shown = cx
            .editor()
            .ext
            .get_or_default::<Menus>()
            .open
            .last_mut()
            .and_then(|top| {
                top.view = top.view.or(view);
                top.view
            });
        redraw(cx);
        if let Some(view) = shown {
            navigate::place(cx, view, 0);
        }
    } else if let Some(view) = menu.view {
        float::close(cx.editor(), view);
    }
}

fn card_size(cx: &mut Cx<'_>) -> Option<(u16, u16)> {
    let frame = cx.editor().focused_frame()?;
    let metrics = metrics_of(cx, frame);
    let cols = menu_width(cx);
    let ed = cx.editor();
    let (_, frame_rows) = ed.frames.get(frame)?.cells(&metrics);
    let most = opt(ed, MENU_ROWS, BufferId::default(), ViewId::default());
    let rows = match opt(ed, MENU_HEIGHT, BufferId::default(), ViewId::default()) {
        MenuHeight::Fit => {
            let shown = ed.ext.get::<Menus>().map_or(0, |m| m.rows);
            most.min(u32::try_from(shown).unwrap_or(u32::MAX)).max(1)
        }
        MenuHeight::Fixed => most,
    };
    let rows = rows.min(frame_rows / 2);
    Some((
        u16::try_from(cols).unwrap_or(u16::MAX),
        u16::try_from(rows).unwrap_or(u16::MAX),
    ))
}

fn show_card(cx: &mut Cx<'_>, buf: BufferId) -> Option<ViewId> {
    let size = card_size(cx)?;
    let ed = cx.editor();
    let frame = ed.focused_frame()?;
    let anchor = FloatAnchor::Bottom;
    let view = float::open_sized(ed, frame, buf, anchor, anchor.default_z(), size)?;
    let look = float::card_look(ed);
    float::set_card(ed, view, look);
    float::follow_scroll(ed, view);
    float::fill_lines(ed, buf);
    Some(view)
}

fn refit_card(cx: &mut Cx<'_>, view: ViewId, buf: BufferId) {
    if !float::is_float(cx.editor(), view) {
        return;
    }
    if let Some(size) = card_size(cx) {
        float::resize(cx.editor(), view, size);
    }
    float::fill_lines(cx.editor(), buf);
}

/// A key outside the map closes this menu and any submenus above it.
fn ended_transient(cx: &mut Cx<'_>, id: TransientId) {
    let menus = cx.editor().ext.get_or_default::<Menus>();
    let Some(at) = menus.open.iter().position(|m| m.transient == Some(id)) else {
        return;
    };
    let mut closing = menus.open.split_off(at);
    if let Some(first) = closing.first_mut() {
        first.transient = None;
    }
    while let Some(menu) = closing.pop() {
        finish(cx, menu);
    }
}

/// New choices are appended. Resolve conflicts before sorting flags into menu order.
fn resolve_conflicts(spec: &MenuSpec, args: &mut Vec<Arc<str>>, changed: Option<MenuKey>) {
    let edited = match changed {
        Some(MenuKey::Switch(i)) => Some(&*spec.switches[i].arg),
        Some(MenuKey::Option(i)) => Some(&*spec.options[i].arg),
        _ => None,
    };
    for &(switch, other) in spec.overrides {
        let flags = split_files(args).0;
        let Some(at) = flags.iter().position(|a| &**a == switch) else {
            continue;
        };
        let option = spec.options.iter().find(|o| &*o.arg == other);
        for i in (0..flags.len()).rev() {
            if &*args[i] == other || option.is_some_and(|o| o.gives(&args[i])) {
                if edited == Some(other) {
                    args.remove(at);
                    break;
                }
                args.remove(i);
            }
        }
    }
    let group = |arg: &str| {
        if let Some(s) = spec.switches.iter().find(|s| &*s.arg == arg) {
            return s.exclusive.as_deref();
        }
        spec.options.iter().find(|o| o.gives(arg))?.exclusive.as_deref()
    };
    let mut seen = FxHashSet::default();
    for i in (0..split_files(args).0.len()).rev() {
        if group(&args[i]).is_some_and(|g| !seen.insert(g)) {
            args.remove(i);
        }
    }
}

/// Files must come last because everything after `--` is a literal operand.
fn canonical_args(spec: &MenuSpec, args: &[Arc<str>]) -> Vec<Arc<str>> {
    collect_args(spec, |_| args, |_| true)
}

/// A lower detail temporarily hides saved values. Do not prune them from storage.
pub fn visible_args(spec: &MenuSpec, args: &[Arc<str>]) -> Vec<Arc<str>> {
    collect_args(spec, |_| args, |detail| MenuSpec::shows(detail, spec.detail))
}

fn collect_args<'a>(
    spec: &MenuSpec,
    args: impl Fn(&str) -> &'a [Arc<str>],
    shown: impl Fn(u8) -> bool,
) -> Vec<Arc<str>> {
    let mut out: Vec<Arc<str>> = spec
        .switches
        .iter()
        .filter(|s| shown(s.detail) && s.is_on(args(&s.id)))
        .map(|s| Arc::clone(&s.arg))
        .collect();
    let (files, options): (Vec<&MenuOption>, Vec<&MenuOption>) = spec
        .options
        .iter()
        .filter(|o| shown(o.detail))
        .partition(|o| o.kind == OptionKind::Files);
    for o in options.into_iter().chain(files) {
        let limit = if o.several() { usize::MAX } else { 1 };
        let values: Vec<&str> = o.values(args(&o.id)).into_iter().take(limit).collect();
        out.extend(o.arguments(&values));
    }
    out
}

fn visible_item(menu: &OpenMenu, conditions: &Conditions, key: &str) -> Option<MenuKey> {
    let spec = &menu.spec;
    let (detail, args) = (menu.detail, &menu.args);
    let shown = |detail| MenuSpec::shows(detail, menu.detail);
    menu.keys.get(key)?.iter().copied().find(|item| match *item {
        MenuKey::Switch(i) => spec.switches.get(i).is_some_and(|s| s.visible(detail, args)),
        MenuKey::Option(i) => spec.options.get(i).is_some_and(|o| o.visible(detail, args)),
        MenuKey::Suffix(g, i) => {
            spec.groups
                .get(g)
                .and_then(|group| group.suffixes.get(i))
                .is_some_and(|s| shown(s.detail))
                && conditions.of(g, i) != Shown::Hidden
        }
    })
}

fn item_at(cx: &mut Cx<'_>, keys: &str) -> Result<(OpenMenu, MenuKey, Rc<Conditions>), CmdError> {
    let key = canonical(keys).ok_or_else(|| CmdError::user(format!("{keys} is not a key")))?;
    let menu = top(cx.editor())
        .cloned()
        .ok_or_else(|| CmdError::user("No menu is open"))?;
    let conditions = refresh_conditions(cx).unwrap_or_default();
    let item = visible_item(&menu, &conditions, &key)
        .or_else(|| menu.keys.get(&key)?.first().copied())
        .ok_or_else(|| CmdError::user(format!("{keys} is undefined in this menu")))?;
    Ok((menu, item, conditions))
}

/// A keymap override takes precedence over the displayed entry, even during help.
pub fn entry_for_key<'a>(
    rcx: &'a ReadCx<'_>,
    core: &AsyncCx,
    view: ViewId,
    keys: &str,
) -> Option<super::edit::Entry<'a>> {
    let ed = rcx.editor();
    let menu = top_for_help(ed)?;
    let found = menu_binding(rcx, core, view, menu, keys)?;
    if !matches!(&found.binding, Binding::Command(call) if &*call.name == "menu.dispatch") {
        return None;
    }
    let item = visible_item(menu, &menu.conditions, &canonical(keys)?)?;
    let spec = &menu.spec;
    let id = match item {
        MenuKey::Switch(i) => &spec.switches[i].id,
        MenuKey::Option(i) => &spec.options[i].id,
        MenuKey::Suffix(g, i) => &spec.groups[g].suffixes[i].id,
    };
    spec.entries().find(|e| e.id == id)
}

pub fn binding_over_key(rcx: &ReadCx<'_>, core: &AsyncCx, view: ViewId, keys: &str) -> Option<Found> {
    let found = menu_binding(rcx, core, view, top_for_help(rcx.editor())?, keys)?;
    match &found.binding {
        Binding::Command(call) if &*call.name == "menu.dispatch" => None,
        Binding::Command(_) => Some(found),
        _ => None,
    }
}

/// Return the remapped binding with the original binding's map, class and unit.
fn menu_binding(
    rcx: &ReadCx<'_>,
    core: &AsyncCx,
    view: ViewId,
    menu: &OpenMenu,
    keys: &str,
) -> Option<Found> {
    let map = keymap_of(rcx.editor(), &menu.spec.name)?;
    let parsed = parse_keys(keys).ok()?;
    let source = crate::keymap::resolve::lookup_over(rcx, core, view, map, parsed.keys())?;
    let mut found = source.found.clone();
    found.binding = source.effective().binding.clone();
    while let Binding::When(inner, _) = &found.binding {
        found.binding = (**inner).clone();
    }
    Some(found)
}

/// Also used to restore active switches above the current detail level.
pub fn set_switch(cx: &mut Cx<'_>, menu: &OpenMenu, i: usize, on: bool) -> CmdResult {
    let spec = &menu.spec;
    let s = spec
        .switches
        .get(i)
        .ok_or_else(|| CmdError::user("No such switch"))?;
    let (flags, _) = split_files(&menu.args);
    let mut args: Vec<Arc<str>> = flags.iter().filter(|a| **a != s.arg).cloned().collect();
    if on {
        for &(a, b) in spec.exclusive_switches {
            let other = if *s.arg == *a {
                b
            } else if *s.arg == *b {
                a
            } else {
                continue;
            };
            if spec
                .switches
                .iter()
                .any(|s| *s.arg == *other && s.visible(menu.detail, &menu.args))
            {
                args.retain(|arg| **arg != *other);
            }
        }
        args.push(Arc::clone(&s.arg));
    }
    // `--` and the files after it.
    args.extend_from_slice(&menu.args[flags.len()..]);
    set_args(cx, spec, args, Some(MenuKey::Switch(i)));
    Ok(())
}

pub fn press(cx: &mut Cx<'_>, keys: &str) -> Result<Pressed, CmdError> {
    let (menu, item, conditions) = item_at(cx, keys)?;
    let spec = Rc::clone(&menu.spec);
    let shown = |detail: u8| MenuSpec::shows(detail, menu.detail);
    let undefined = || CmdError::user(format!("{keys} is undefined in this menu"));
    if let MenuKey::Switch(i) = item
        && let Some(s) = spec.switches.get(i)
        && s.visible(menu.detail, &menu.args)
    {
        let on = !s.is_on(&menu.args);
        set_switch(cx, &menu, i, on)?;
        return Ok(Pressed::Switch {
            arg: Arc::clone(&s.arg),
            on,
        });
    }
    if let MenuKey::Option(i) = item
        && let Some(o) = spec.options.get(i)
        && o.visible(menu.detail, &menu.args)
    {
        let held = o.values(&menu.args);
        let current = held.first().map(|v| Arc::<str>::from(*v));
        let next = match (&current, o.choices.is_empty()) {
            // A second press clears a single value but reopens a multi-value prompt.
            (Some(_), true) if !o.several() => None,
            (_, true) => {
                return Ok(Pressed::NeedsValue {
                    option: i,
                    prompt: Arc::from(format!("{}: ", o.desc)),
                    source: o.source.clone(),
                    multi: o.several(),
                    initial: (!held.is_empty()).then(|| Arc::from(held.join(&MANY_SEPARATOR.to_string()))),
                });
            }
            (None, false) => o.choices.first().cloned(),
            (Some(v), false) => o
                .choices
                .iter()
                .position(|c| c == v)
                .and_then(|p| o.choices.get(p + 1))
                .cloned(),
        };
        set_option(cx, i, next.clone())?;
        return Ok(Pressed::Option {
            arg: Arc::clone(&o.arg),
            value: next,
        });
    }
    let MenuKey::Suffix(g, i) = item else {
        return Err(undefined());
    };
    let suffix = spec
        .groups
        .get(g)
        .and_then(|group| group.suffixes.get(i))
        .filter(|s| shown(s.detail))
        .ok_or_else(undefined)?;
    if let Some(why) = unavailable(cx.editor(), &suffix.action) {
        return Err(CmdError::User(Arc::clone(why)));
    }
    match conditions.of(g, i) {
        Shown::Apt => {}
        Shown::Hidden => return Err(undefined()),
        Shown::Inapt => return Err(CmdError::user(format!("{} is not available here", suffix.desc))),
    }
    let mut args = menu.args.clone();
    if let SuffixAction::Command(name) = &suffix.action {
        let ed = cx.editor();
        let mut keep = false;
        if let Some(filters) = ed.ext.get::<ArgumentFilters>() {
            for (_, filter) in &filters.0 {
                keep |= filter(ed, &spec, name, &mut args)?;
            }
        }
        if keep && !menu.edits.is_empty() && !suffix.stay {
            menu.drafts
                .0
                .borrow_mut()
                .insert(Arc::clone(&spec.name), menu.edits);
        }
    }
    // Generated menus also supply context (such as a repository), and even an empty
    // switch list can override saved defaults. Repeat stores only command arguments.
    let plain = args.is_empty()
        && spec.switches.is_empty()
        && spec.options.is_empty()
        && base(cx.editor(), &spec.name)
            .is_some_and(|base| base.switches.is_empty() && base.options.is_empty());
    if !matches!(suffix.action, SuffixAction::Menu(_)) {
        let mut remembered = menu.args;
        record_switches(&spec, &mut remembered);
        history::remember(&cx.services().store, &spec.name, &stored_args(&spec, &remembered));
        let menus = cx.editor().ext.get_or_default::<Menus>();
        menus.last.insert(Arc::clone(&spec.name), args.clone());
        if !suffix.stay {
            close_all(cx);
        }
    }
    Ok(Pressed::Suffix {
        menu: Arc::clone(&spec.name),
        action: suffix.action.clone(),
        args,
        plain,
    })
}

pub fn set_option(cx: &mut Cx<'_>, option: usize, value: Option<Arc<str>>) -> CmdResult {
    set_option_values(cx, option, value.as_slice())
}

pub fn set_option_values(cx: &mut Cx<'_>, option: usize, values: &[impl AsRef<str>]) -> CmdResult {
    let menu = top(cx.editor())
        .cloned()
        .ok_or_else(|| CmdError::user("No menu is open"))?;
    let o = menu
        .spec
        .options
        .get(option)
        .ok_or_else(|| CmdError::user("No such option"))?;
    let (flags, _) = split_files(&menu.args);
    let mut args: Vec<Arc<str>> = flags.iter().filter(|a| !o.gives(a)).cloned().collect();
    args.extend(o.arguments(values));
    if o.kind != OptionKind::Files {
        // `--` and the files after it.
        args.extend_from_slice(&menu.args[flags.len()..]);
    }
    set_args(cx, &menu.spec, args, Some(MenuKey::Option(option)));
    Ok(())
}

pub type ValueReader =
    fn(AsyncCx, Invocation, Arc<str>) -> LocalBoxFuture<'static, Result<ArgValue, CmdError>>;

#[derive(Default)]
struct ValueReaders(FxHashMap<&'static str, Vec<(ned_base::UnitId, ValueReader)>>);

pub fn define_reader(reg: &mut Registrar<'_>, name: &'static str, reader: ValueReader) {
    let owner = reg.unit();
    reg.editor()
        .ext
        .get_or_default::<ValueReaders>()
        .0
        .entry(name)
        .or_default()
        .push((owner, reader));
    reg.record(move |cx| {
        let readers = &mut cx.editor().ext.get_or_default::<ValueReaders>().0;
        if let Some(layers) = readers.get_mut(name) {
            layers.retain(|(unit, _)| *unit != owner);
            if layers.is_empty() {
                readers.remove(name);
            }
        }
    });
}

fn value_spec(prompt: Arc<str>, source: Option<Arc<str>>, multi: bool, initial: Option<Arc<str>>) -> ArgSpec {
    match source {
        Some(name) if multi => ArgSpec::Choose {
            prompt,
            source: SourceSpec::Many {
                each: Box::new(SourceSpec::Named(name)),
                initial,
            },
        },
        Some(name) => ArgSpec::Choose {
            prompt,
            source: SourceSpec::Named(name),
        },
        None => ArgSpec::Text {
            prompt,
            history: None,
            initial: initial.map_or(Initial::Empty, Initial::Text),
        },
    }
}

fn answered_values(answer: &Arc<str>, multi: bool, literal: bool) -> Vec<Arc<str>> {
    if !multi {
        return if answer.is_empty() {
            Vec::new()
        } else {
            vec![Arc::clone(answer)]
        };
    }
    if literal {
        literal_fields(answer).map(Arc::from).collect()
    } else {
        split_many(answer).map(Arc::from).collect()
    }
}

fn set_args(cx: &mut Cx<'_>, spec: &MenuSpec, mut args: Vec<Arc<str>>, changed: Option<MenuKey>) {
    resolve_conflicts(spec, &mut args, changed);
    let args = canonical_args(spec, &args);
    let menus = cx.editor().ext.get_or_default::<Menus>();
    if let Some(top) = menus.open.last_mut() {
        if top.history.is_none()
            && let Some(item) = changed
        {
            top.implicit.retain(|arg| {
                split_files(&args).0.contains(arg)
                    && !matches!(item, MenuKey::Option(i) if spec.options[i].gives(arg))
            });
        }
        if !menus.quiet {
            if top.before_edit.is_none() {
                top.before_edit = Some(top.args.clone());
            }
            for (i, s) in spec.switches.iter().enumerate() {
                let on = s.is_on(&args);
                if changed == Some(MenuKey::Switch(i)) || s.is_on(&top.args) != on {
                    top.edits.insert(
                        Arc::clone(&s.id),
                        on.then(|| Arc::clone(&s.arg)).into_iter().collect(),
                    );
                }
            }
            for (i, o) in spec.options.iter().enumerate() {
                let values = o.values(&args);
                if changed == Some(MenuKey::Option(i)) || o.values(&top.args) != values {
                    top.edits.insert(Arc::clone(&o.id), o.arguments(&values));
                }
            }
        }
        top.args = args;
    }
    let focus = navigate::focus(cx.editor());
    redraw(cx);
    navigate::refocus(cx, focus.as_ref());
    echo_whole(cx, changed);
}

pub(super) fn echo_whole(cx: &mut Cx<'_>, changed: Option<MenuKey>) {
    let ed = cx.editor();
    let Some(menus) = ed.ext.get::<Menus>().filter(|m| !m.quiet) else {
        return;
    };
    let whole = |item: MenuKey| {
        menus
            .cut
            .iter()
            .find(|(cut, _)| *cut == item)
            .map(|(_, flag)| (item, flag.clone()))
    };
    let Some((item, flag)) = changed
        .and_then(whole)
        .or_else(|| navigate::current(ed).and_then(whole))
    else {
        return;
    };
    let key = item_key(ed, item).unwrap_or_default();
    if let Some(frame) = ed.focused_frame() {
        crate::prompt::echo::flash(ed, frame, &format!("{key}: {flag}"));
    }
}

/// Restore arguments without counting them as edits or echoing truncated items.
pub fn quietly<R>(cx: &mut Cx<'_>, f: impl FnOnce(&mut Cx<'_>) -> R) -> R {
    let was = std::mem::replace(&mut cx.editor().ext.get_or_default::<Menus>().quiet, true);
    let out = f(cx);
    cx.editor().ext.get_or_default::<Menus>().quiet = was;
    out
}

/// Reuse the previous layout after rebuilding a menu. `None` fits the current values.
pub fn arrange_as(cx: &mut Cx<'_>, arranged: Option<Arrangement>) {
    let Some(top) = cx.editor().ext.get_or_default::<Menus>().open.last_mut() else {
        return;
    };
    top.arranged = arranged;
    let focus = navigate::focus(cx.editor());
    redraw(cx);
    navigate::refocus(cx, focus.as_ref());
}

fn without_args(cx: &mut Cx<'_>, menu: &OpenMenu, verb: &str) -> bool {
    let none = menu.spec.switches.is_empty() && menu.spec.options.is_empty();
    if none {
        cx.editor()
            .message(format!("{} has no arguments to {verb}", menu.spec.title));
    }
    none
}

/// Set defaults from another menu, including arguments hidden in the destination.
pub fn set_defaults(cx: &mut Cx<'_>, name: &str, args: &[Arc<str>], save: bool) -> CmdResult {
    let spec = spec(cx.editor(), name).ok_or_else(|| CmdError::user(format!("No menu named {name}")))?;
    store_defaults(cx, &spec, canonical_args(&spec, args), save);
    Ok(())
}

fn store_defaults(cx: &mut Cx<'_>, spec: &MenuSpec, mut args: Vec<Arc<str>>, save: bool) {
    record_switches(spec, &mut args);
    if save {
        history::save(&cx.services().store, &spec.name, Some(&stored_args(spec, &args)));
    }
    let menus = cx.editor().ext.get_or_default::<Menus>();
    menus.set.insert(Arc::clone(&spec.name), args);
    if let Some(top) = menus.open.last_mut().filter(|m| m.spec.name == spec.name) {
        top.implicit.clear();
    }
    let verb = if save { "Saved" } else { "Set" };
    cx.editor().message(format!("{verb} {}", spec.title));
}

pub fn set_value(cx: &mut Cx<'_>) {
    let Some(menu) = top(cx.editor()).cloned() else {
        return;
    };
    if without_args(cx, &menu, "set") {
        return;
    }
    store_defaults(cx, &menu.spec, menu.args.clone(), false);
}

pub fn save_value(cx: &mut Cx<'_>) {
    let Some(menu) = top(cx.editor()).cloned() else {
        return;
    };
    if without_args(cx, &menu, "save") {
        return;
    }
    store_defaults(cx, &menu.spec, menu.args.clone(), true);
}

pub fn reset_value(cx: &mut Cx<'_>) {
    let Some(menu) = top(cx.editor()).cloned() else {
        return;
    };
    if without_args(cx, &menu, "reset") {
        return;
    }
    history::save(&cx.services().store, &menu.spec.name, None);
    let menus = cx.editor().ext.get_or_default::<Menus>();
    menus.set.remove(&menu.spec.name);
    if let Some(top) = menus.open.last_mut() {
        top.implicit = split_files(&menu.spec.value).0.to_vec();
        top.history = None;
    }
    set_args(cx, &menu.spec, menu.spec.value.clone(), None);
}

/// Going past the newest entry restores the arguments from before browsing.
pub fn history_step(cx: &mut Cx<'_>, older: bool) {
    let Some(menu) = top(cx.editor()).cloned() else {
        return;
    };
    if without_args(cx, &menu, "step through") {
        return;
    }
    let sets = history::history(&cx.services().store, &menu.spec.name);
    let (position, stash) = match menu.history {
        Some((i, stash)) => (Some(i), stash),
        None => (None, menu.args),
    };
    let next = match (position, older) {
        (None, true) => Some(0),
        (Some(i), true) => Some((i + 1).min(sets.len().saturating_sub(1))),
        (Some(0) | None, false) => None,
        (Some(i), false) => Some(i - 1),
    };
    let args = match next.and_then(|i| sets.get(i)) {
        Some(set) => inherit_switches(&menu.spec, restore_args(&menu.spec, set.clone())),
        None if next.is_some() => return,
        None => stash.clone(),
    };
    if let Some(top) = cx.editor().ext.get_or_default::<Menus>().open.last_mut() {
        top.history = next.map(|i| (i, stash));
    }
    set_args(cx, &menu.spec, args, None);
}

fn menu_buffer(ed: &mut Editor) -> Option<BufferId> {
    if let Some(buf) = ed.buffers.find(MENU_KIND, MENU_BUFFER) {
        return Some(buf);
    }
    let spec = BufferSpec::new(MENU_BUFFER, BufferKind::Special)
        .internal(MENU_KIND)
        .with_flags(BufferFlags::READ_ONLY | BufferFlags::NO_LINE_NUMBERS);
    let buffer = ed.create_buffer(spec);
    ed.queue_event(EventKind::BufferCreated, Some(buffer), Vec::new());
    Some(buffer)
}

fn render(
    ed: &Editor,
    menu: &OpenMenu,
    width: usize,
    card: Card<'_>,
) -> (SectionDoc, Vec<(Range<Pos>, MenuKey)>, Laid) {
    let face = |look: Look| {
        let name = match look {
            Look::Title => TITLE_FACE,
            Look::Group => GROUP_FACE,
            Look::Key => KEY_FACE,
            Look::On => TOGGLE_FACE,
            Look::Active => FLAG_FACE,
            Look::Inactive | Look::Inapt => INACTIVE_FACE,
            Look::Hint => HINT_FACE,
            Look::Plain => return None,
        };
        ed.reg.faces.id(name)
    };
    let conditions = &menu.conditions;
    let arranged = menu.arranged.as_ref();
    let laid = layout(
        &menu.spec,
        &menu.args,
        menu.detail,
        width,
        arranged,
        card,
        &|g, i| conditions.of(g, i),
    );
    let lines = &laid.lines;
    let mut places: Vec<(Range<Pos>, MenuKey)> = Vec::new();
    let doc = SectionDoc::build(|w: &mut SectionWriter| {
        for line in lines {
            for piece in line {
                let start = w.pos();
                let run = piece.face.as_deref().and_then(|name| ed.reg.faces.id(name));
                w.insert(&piece.text, run.or_else(|| face(piece.look)));
                let Some(item) = piece.item else { continue };
                match places.last_mut() {
                    Some((range, last)) if *last == item && range.end == start => range.end = w.pos(),
                    _ => places.push((start..w.pos(), item)),
                }
            }
            w.line("", None);
        }
    });
    (doc, places, laid)
}

fn hint(ed: &Editor) -> String {
    let mut keys = describe::KeyNames::here(ed);
    let help = keys.hint_in(MENU_MAP, HELP, &["C-h", "?", "<f1>"]);
    let quit = keys.hint_in(MENU_MAP, QUIT, &["ESC", "C-g", "q"]);
    let quit = if quit == "ESC" { "Esc" } else { &quit };
    format!("{help} help{HINT_GAP}{quit} quit")
}

/// Count all suffixes regardless of conditions, with default arguments.
pub fn rows(spec: &MenuSpec, width: usize) -> usize {
    let every = |_, _| Shown::Apt;
    let card = Card {
        bottom: None,
        hint: "",
    };
    layout(spec, &spec.value, spec.detail, width, None, card, &every)
        .lines
        .len()
}

fn condition(
    cx: &mut Cx<'_>,
    memo: &mut FxHashMap<Arc<str>, bool>,
    name: &Arc<str>,
    target: Option<ViewId>,
) -> bool {
    if let Some(&holds) = memo.get(name) {
        return holds;
    }
    let holds = named_predicate(cx.editor(), name).is_some_and(|p| holds_in(cx, &p, target));
    memo.insert(Arc::clone(name), holds);
    holds
}

fn unavailable<'a>(ed: &'a Editor, action: &SuffixAction) -> Option<&'a Arc<str>> {
    match action {
        SuffixAction::Command(name) => ed.reg.commands.unavailable(name),
        _ => None,
    }
}

fn evaluate(cx: &mut Cx<'_>, spec: &MenuSpec, detail: u8, target: Option<ViewId>) -> Conditions {
    let mut out = Conditions::default();
    if spec.conditions().next().is_none()
        && spec
            .groups
            .iter()
            .flat_map(|g| &g.suffixes)
            .all(|s| unavailable(cx.editor(), &s.action).is_none())
    {
        return out;
    }
    let mut memo = FxHashMap::default();
    let mut taken: FxHashSet<String> = FxHashSet::default();
    for group in &spec.groups {
        let group_hidden = group
            .when
            .as_ref()
            .is_some_and(|w| !condition(cx, &mut memo, w, target));
        let group_inapt = group
            .inapt
            .as_ref()
            .is_some_and(|w| condition(cx, &mut memo, w, target));
        let mut shown = Vec::with_capacity(group.suffixes.len());
        for suffix in &group.suffixes {
            let key = canonical(&suffix.key);
            let hidden = group_hidden
                || unavailable(cx.editor(), &suffix.action).is_some()
                || suffix
                    .when
                    .as_ref()
                    .is_some_and(|w| !condition(cx, &mut memo, w, target))
                || key.as_ref().is_some_and(|k| taken.contains(k));
            let inapt = group_inapt
                || suffix
                    .inapt
                    .as_ref()
                    .is_some_and(|w| condition(cx, &mut memo, w, target));
            if !hidden
                && MenuSpec::shows(suffix.detail, detail)
                && let Some(key) = key
            {
                if suffix.conditional(group) {
                    out.live.insert(key.clone());
                }
                taken.insert(key);
            }
            shown.push(match (hidden, inapt) {
                (true, _) => Shown::Hidden,
                (false, true) => Shown::Inapt,
                (false, false) => Shown::Apt,
            });
        }
        out.suffixes.push(shown);
    }
    out
}

fn refresh_conditions(cx: &mut Cx<'_>) -> Option<Rc<Conditions>> {
    let (spec, detail, target) =
        top(cx.editor()).map(|menu| (Rc::clone(&menu.spec), menu.detail, menu.target))?;
    let conditions = Rc::new(evaluate(cx, &spec, detail, target));
    if let Some(top) = cx.editor().ext.get_or_default::<Menus>().open.last_mut() {
        top.conditions = Rc::clone(&conditions);
    }
    Some(conditions)
}

fn room(cx: &mut Cx<'_>) -> (usize, u32) {
    let width = menu_width(cx);
    let Some(frame) = cx.editor().focused_frame() else {
        return (width, u32::MAX);
    };
    let metrics = metrics_of(cx, frame);
    let rows = cx
        .editor()
        .frames
        .get(frame)
        .map_or(u32::MAX, |f| f.cells(&metrics).1);
    (width, rows)
}

/// Font or display scale changes can alter the available cells without a resize.
fn on_layout(cx: &mut Cx<'_>, _: &[Value]) -> Result<Value, CmdError> {
    if shown_view(cx.editor()).is_some() {
        let now = room(cx);
        if cx.editor().ext.get::<Menus>().and_then(|m| m.laid) != Some(now) {
            let focus = navigate::focus(cx.editor());
            redraw(cx);
            navigate::refocus(cx, focus.as_ref());
        }
    }
    Ok(Value::Nil)
}

fn menu_width(cx: &mut Cx<'_>) -> usize {
    let Some(frame) = cx.editor().focused_frame() else {
        return usize::MAX;
    };
    let metrics = metrics_of(cx, frame);
    cx.editor().frames.get(frame).map_or(usize::MAX, |f| {
        let cols = float::card_cols(echo_text_cols(f, &metrics));
        usize::try_from(cols).unwrap_or(usize::MAX)
    })
}

fn redraw(cx: &mut Cx<'_>) {
    refresh_conditions(cx);
    let Some(menu) = top(cx.editor()).cloned() else {
        return;
    };
    let laid = room(cx);
    let width = laid.0;
    let ed = cx.editor();
    let bottom = ed
        .ext
        .get::<Menus>()
        .and_then(|m| m.bottom)
        .and_then(|item| preview(ed, item, false));
    let hint = hint(ed);
    let card = Card {
        bottom: bottom.as_deref(),
        hint: &hint,
    };
    let (doc, places, drawn) = render(ed, &menu, width, card);
    let Some(buf) = menu_buffer(cx.editor()) else {
        return;
    };
    let menus = cx.editor().ext.get_or_default::<Menus>();
    menus.places = places;
    let rows = drawn.lines.len();
    menus.rows = rows;
    menus.cut = drawn.cut;
    menus.laid = Some(laid);
    if let Some(top) = menus.open.last_mut() {
        top.arranged = Some(drawn.arranged);
    }
    if render_inline(cx, buf, doc).is_err() {
        tracing::debug!(target: "ned_core", "the menu buffer changed while it was drawn");
    }
    if let Some(view) = shown_view(cx.editor()) {
        refit_card(cx, view, buf);
    }
    // A scrollable settings card can leave its hint line below the viewport.
    if let Some(text) = bottom
        && super::settings::owner(cx.editor(), &menu.spec.name).is_some()
        && card_size(cx).is_some_and(|(_, height)| rows > usize::from(height))
        && let Some(frame) = cx.editor().focused_frame()
    {
        crate::prompt::echo::flash(cx.editor(), frame, &text);
    }
}

pub(super) fn shown_view(ed: &Editor) -> Option<ViewId> {
    top(ed)?.view
}

pub(super) fn places(ed: &Editor) -> &[(Range<Pos>, MenuKey)] {
    ed.ext.get::<Menus>().map_or(&[], |m| &m.places)
}

pub(super) fn item_key(ed: &Editor, item: MenuKey) -> Option<Arc<str>> {
    let spec = &top(ed)?.spec;
    let key = match item {
        MenuKey::Switch(i) => &spec.switches.get(i)?.key,
        MenuKey::Option(i) => &spec.options.get(i)?.key,
        MenuKey::Suffix(g, i) => &spec.groups.get(g)?.suffixes.get(i)?.key,
    };
    Some(Arc::clone(key))
}

/// Check a command's arguments before closing the menu or starting the command.
/// Filtering affects only this invocation, never the saved or editable value.
/// Return true to retain edits for the next opening when the action leaves them unused.
pub type ArgumentFilter = fn(&Editor, &MenuSpec, &str, &mut Vec<Arc<str>>) -> Result<bool, CmdError>;

#[derive(Default)]
struct ArgumentFilters(Vec<(UnitId, ArgumentFilter)>);

pub fn define_argument_filter(reg: &mut Registrar<'_>, filter: ArgumentFilter) {
    let unit = reg.unit();
    reg.editor()
        .ext
        .get_or_default::<ArgumentFilters>()
        .0
        .push((unit, filter));
    reg.record(move |cx| {
        if let Some(filters) = cx.editor().ext.get_mut::<ArgumentFilters>() {
            filters.0.retain(|(owner, _)| *owner != unit);
        }
    });
}

pub type CommandPreview =
    fn(ed: &Editor, menu: &str, name: &str, key: &str, args: &[Arc<str>]) -> Option<String>;

#[derive(Default)]
struct Previews(Vec<(UnitId, CommandPreview)>);

pub fn define_preview(reg: &mut Registrar<'_>, preview: CommandPreview) {
    let unit = reg.unit();
    reg.editor()
        .ext
        .get_or_default::<Previews>()
        .0
        .push((unit, preview));
    reg.record(move |cx| {
        if let Some(previews) = cx.editor().ext.get_mut::<Previews>() {
            previews.0.retain(|(owner, _)| *owner != unit);
        }
    });
}

fn preview(ed: &Editor, item: MenuKey, described: bool) -> Option<String> {
    let menu = top(ed)?;
    let MenuKey::Suffix(g, i) = item else {
        return None;
    };
    let suffix = menu.spec.groups.get(g)?.suffixes.get(i)?;
    if let SuffixAction::Command(name) = &suffix.action {
        let previews = ed.ext.get::<Previews>().map_or(&[][..], |p| &p.0[..]);
        let built = previews
            .iter()
            .find_map(|(_, preview)| preview(ed, &menu.spec.name, name, &suffix.key, &menu.args));
        if built.is_some() {
            return built;
        }
    }
    if !described {
        return None;
    }
    match &suffix.action {
        SuffixAction::Command(name) => {
            let def = ed.reg.commands.get(ed.reg.commands.id(name)?)?;
            let sentence = first_sentence(&def.doc);
            Some(
                crate::keymap::describe::KeyNames::here(ed)
                    .substitute(&sentence)
                    .into_owned(),
            )
        }
        SuffixAction::Menu(name) => {
            let title = spec(ed, name).map_or_else(|| Arc::clone(name), |m| Arc::clone(&m.title));
            Some(format!("Opens the {title} menu"))
        }
        SuffixAction::Call(_) => Some(suffix.desc.to_string()),
    }
}

fn first_sentence(doc: &str) -> String {
    let paragraph = doc.split("\n\n").next().unwrap_or_default();
    let words: Vec<&str> = paragraph.split_whitespace().collect();
    let end = words
        .iter()
        .position(|w| w.ends_with('.') && !w.ends_with(".."))
        .map_or(words.len(), |i| i + 1);
    words[..end].join(" ")
}

pub fn preview_key(ed: &Editor, keys: &str) -> Option<String> {
    let menu = top(ed)?;
    let item = visible_item(menu, &menu.conditions, &canonical(keys)?)?;
    preview(ed, item, true)
}

pub(super) fn show_preview(cx: &mut Cx<'_>, item: Option<MenuKey>) {
    let menus = cx.editor().ext.get_or_default::<Menus>();
    if menus.bottom == item {
        return;
    }
    menus.bottom = item;
    redraw(cx);
}

fn dispatch(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let keys = inv.keys.to_string();
        act(&core, &inv, &keys).await
    })
}

pub(super) async fn act(core: &AsyncCx, inv: &Invocation, keys: &str) -> CmdResult {
    if core.update(|cx| take_help(cx, inv))? {
        return describe_item(core, inv, keys).await;
    }
    let pressed = core.update(|cx| press(cx, keys))??;
    match pressed {
        Pressed::NeedsValue {
            option,
            prompt,
            source,
            multi,
            initial,
        } => {
            let (reading, reader, id, literal) = core
                .update(|cx| {
                    let reading = begin_read(cx)?;
                    let ed = cx.editor();
                    let top = ed.ext.get_mut::<Menus>()?.open.last_mut()?;
                    top.reading = Some(option);
                    let current = top.spec.options.get(option)?;
                    let id = Arc::clone(&current.id);
                    let literal = top.spec.literal_values.contains(&current.arg.as_ref());
                    let reader = source.as_deref().and_then(|name| {
                        ed.ext
                            .get::<ValueReaders>()?
                            .0
                            .get(name)?
                            .last()
                            .map(|(_, reader)| *reader)
                    });
                    Some((reading, reader, id, literal))
                })?
                .ok_or_else(|| CmdError::user("No menu is open"))?;
            let answer = if let Some(read) = reader {
                read(core.clone(), inv.clone(), prompt).await
            } else if let Some(resolver) = core.read(|r| r.editor().reg.hooks.dispatch.args.clone())? {
                let spec = value_spec(prompt, source, multi, initial);
                resolver.resolve(core.clone(), inv.clone(), spec).await
            } else {
                Err(CmdError::user("No prompt is available to read this value"))
            };
            core.update(|cx| finish_read(cx, &reading))??;
            let values = match answer? {
                ArgValue::Value(Value::List(items)) if multi => {
                    items.iter().filter_map(|v| v.as_str().map(Arc::from)).collect()
                }
                ArgValue::Text(t) => answered_values(&t, multi, literal),
                ArgValue::Path(path) => vec![Arc::from(ned_platform::path::shown(&path).as_ref())],
                _ => Vec::new(),
            };
            // An edit while the value was read can move or remove the option.
            core.update(|cx| {
                let option = top(cx.editor())
                    .and_then(|menu| menu.spec.options.iter().position(|o| o.id == id))
                    .ok_or_else(|| CmdError::user(format!("{id} left the menu while its value was read")))?;
                set_option_values(cx, option, &values)
            })?
        }
        Pressed::Suffix {
            menu,
            action: SuffixAction::Command(name),
            args,
            plain,
        } => {
            let id = core
                .read(|r| r.editor().reg.commands.id(&name))?
                .ok_or_else(|| CmdError::user(format!("{name} is not defined")))?;
            let at = core.update(|cx| crate::prompt::launch::placed(cx, inv, id))??;
            let call = Rc::new(MenuCall {
                name: menu,
                command: name,
                args,
            });
            let result = MENU_CALL
                .scope(call, run_nested(core, &at, id, InvokeOrigin::Menu, None))
                .await;
            if !plain {
                core.update(|cx| crate::command::dispatch::prevent_repeat(cx, &at))?;
            }
            result
        }
        Pressed::Suffix {
            action: SuffixAction::Call(callback),
            args,
            ..
        } => {
            let args = Value::List(args.into_iter().map(Value::Str).collect());
            core.update(|cx| cx.fire(&callback, vec![args], None))?;
            Ok(())
        }
        Pressed::Suffix {
            action: SuffixAction::Menu(name),
            ..
        } => super::edit::open_submenu(core, inv, &name).await,
        Pressed::Switch { .. } | Pressed::Option { .. } => Ok(()),
    }
}

const DESCRIBE_COMMAND: &str = "help.describe_command";
const HELP: &str = "menu.help";
const QUIT: &str = "menu.quit";
const RESUME: &str = "menu.resume";

pub const RESUME_MAP: &str = "help-page-from-menu";

/// Consumes the help request. Keys that run their own commands must check this too.
pub fn take_help(cx: &mut Cx<'_>, inv: &Invocation) -> bool {
    let help = cx.editor().reg.commands.id(HELP);
    let top = cx.editor().ext.get_or_default::<Menus>().open.last_mut();
    let asked = top.is_some_and(|menu| std::mem::take(&mut menu.help));
    asked && help.is_some() && inv.last == help
}

enum Described {
    Command(Arc<str>, (Arc<str>, Arc<str>)),
    Text(String),
}

async fn describe_item(core: &AsyncCx, inv: &Invocation, keys: &str) -> CmdResult {
    let described = core.update(|cx| -> Result<Described, CmdError> {
        let (menu, item, _) = item_at(cx, keys)?;
        let spec = &menu.spec;
        let missing = || CmdError::user(format!("{keys} is undefined in this menu"));
        let text = |id: &str, key: &str, description: String| {
            let edit = super::edit::edit_line(&spec.name, id, key);
            Described::Text(format!("{description}  {edit}"))
        };
        Ok(match item {
            MenuKey::Switch(i) => {
                let s = spec.switches.get(i).ok_or_else(missing)?;
                text(
                    &s.id,
                    &s.key,
                    format!("{keys}: the switch {} ({})", s.arg, s.desc),
                )
            }
            MenuKey::Option(i) => {
                let o = spec.options.get(i).ok_or_else(missing)?;
                let what = match o.kind {
                    OptionKind::Switches => format!("one of the switches {}", o.choices.join(" ")),
                    _ => format!("the option {}", o.arg),
                };
                let set = o.arguments(&o.values(&menu.args));
                let now = if set.is_empty() {
                    String::new()
                } else {
                    format!(", now {}", set.join(" "))
                };
                text(&o.id, &o.key, format!("{keys}: {what} ({}){now}", o.desc))
            }
            MenuKey::Suffix(g, i) => {
                let suffix = spec
                    .groups
                    .get(g)
                    .and_then(|group| group.suffixes.get(i))
                    .ok_or_else(missing)?;
                match &suffix.action {
                    SuffixAction::Menu(name) if cx.editor().reg.commands.id(name).is_none() => text(
                        &suffix.id,
                        &suffix.key,
                        format!("{keys}: {} (menu {name})", suffix.desc),
                    ),
                    SuffixAction::Command(name) | SuffixAction::Menu(name) => Described::Command(
                        Arc::clone(name),
                        (Arc::clone(&spec.name), Arc::clone(&suffix.key)),
                    ),
                    SuffixAction::Call(_) => text(
                        &suffix.id,
                        &suffix.key,
                        format!("{keys}: {} (a Lua function)", suffix.desc),
                    ),
                }
            }
        })
    })??;
    match described {
        Described::Command(command, item) => describe_command(core, inv, &command, Some(item)).await,
        Described::Text(text) => {
            core.update(|cx| cx.editor().message(text))?;
            Ok(())
        }
    }
}

/// Hide the card before saving the underlying windows, but keep the menu arguments
/// available until the help page is built.
async fn describe_command(
    core: &AsyncCx,
    inv: &Invocation,
    name: &str,
    item: Option<(Arc<str>, Arc<str>)>,
) -> CmdResult {
    let (describe, command) = core.read(|r| {
        let ed = r.editor();
        let commands = &ed.reg.commands;
        let name = if item.is_none() && super::settings::owner(ed, name).is_some() {
            "settings.menu"
        } else {
            name
        };
        (commands.id(DESCRIBE_COMMAND), commands.id(name))
    })?;
    let describe = describe.ok_or_else(|| CmdError::user("Help is not available"))?;
    let command = command.ok_or_else(|| CmdError::user(format!("{name} is not a command")))?;
    let args = Args(smallvec::smallvec![ArgValue::Command(command)]);
    core.update(|cx| hide_for_help(cx, item))?;
    let shown = run_nested(core, inv, describe, InvokeOrigin::Menu, Some(args)).await;
    core.update(|cx| suspend_for_help(cx, shown.is_ok()))?;
    shown
}

pub fn show_key_help(cx: &mut Cx<'_>, show: impl FnOnce(&mut Cx<'_>) -> CmdResult) -> CmdResult {
    if top(cx.editor()).is_none() {
        return show(cx);
    }
    hide_for_help(cx, None);
    let result = show(cx);
    suspend_for_help(cx, result.is_ok());
    result
}

fn hide_for_help(cx: &mut Cx<'_>, item: Option<(Arc<str>, Arc<str>)>) {
    let ed = cx.editor();
    let Some(frame) = ed.focused_frame().filter(|_| depth(ed) > 0) else {
        return;
    };
    let focus = navigate::focus(ed);
    navigate::end(cx);
    let menus = cx.editor().ext.get_or_default::<Menus>();
    menus.bottom = None;
    let mut views: SmallVec<[ViewId; 1]> = menus.open.iter_mut().filter_map(|m| m.view.take()).collect();
    views.dedup();
    for view in views {
        float::close(cx.editor(), view);
    }
    let ed = cx.editor();
    let windows = ed
        .frames
        .get(frame)
        .and_then(|f| f.tab())
        .map(|tab| WindowConfig::of_tab(ed, tab));
    ed.ext.get_or_default::<Menus>().suspended = windows.map(|windows| Suspended {
        menus: Vec::new(),
        focus,
        frame,
        windows,
        item,
        help: None,
        transient: None,
    });
}

fn suspend_for_help(cx: &mut Cx<'_>, shown: bool) {
    let ed = cx.editor();
    let help = ed
        .focused_frame()
        .and_then(|frame| selected(ed, frame))
        .and_then(|view| Some((view, ed.views.get(view)?.buffer)));
    let menus = ed.ext.get_or_default::<Menus>();
    let Some(mut suspended) = menus.suspended.take() else {
        return;
    };
    let Some((_, buffer)) = help.filter(|_| shown) else {
        show_again(cx, suspended.focus.as_ref());
        return;
    };
    let mut open = std::mem::take(&mut menus.open);
    for menu in &mut open {
        menu.help = false;
        // Taken first, so the transient's end does not close the menu.
        if let Some(id) = menu.transient.take() {
            pop_transient(cx, id);
        }
    }
    suspended.menus = open;
    suspended.help = help;
    cx.editor().ext.get_or_default::<Menus>().suspended = Some(suspended);
    let transient = push_resume_keys(cx);
    let ed = cx.editor();
    if let Some(suspended) = ed.ext.get_or_default::<Menus>().suspended.as_mut() {
        suspended.transient = transient;
    }
    let key = describe::KeyNames::new(ed, buffer).key(RESUME);
    ed.message(format!("Type {key} to resume the menu"));
}

fn push_resume_keys(cx: &mut Cx<'_>) -> Option<TransientId> {
    let keymap = cx.editor().reg.keymaps.id(RESUME_MAP)?;
    let in_help = |ed: &Editor| {
        ed.ext
            .get::<Menus>()
            .and_then(|m| m.suspended.as_ref())
            .is_some_and(|s| s.in_help(ed))
    };
    Some(push_transient(
        cx,
        Transient {
            keymap,
            keep: Keep::Pred(Rc::new(in_help)),
            timeout: None,
            on_exit: None,
            echo: None,
        },
    ))
}

fn show_again(cx: &mut Cx<'_>, focus: Option<&Focus>) {
    redraw(cx);
    show_top(cx);
    navigate::refocus(cx, focus);
}

fn take_suspended(cx: &mut Cx<'_>) -> Option<Suspended> {
    let suspended = cx.editor().ext.get_mut::<Menus>()?.suspended.take()?;
    if let Some(id) = suspended.transient {
        pop_transient(cx, id);
    }
    Some(suspended)
}

/// Use current definitions on resume. Generated menus can change while help is open.
pub fn resume_menus(cx: &mut Cx<'_>) -> CmdResult {
    let suspended = take_suspended(cx).ok_or_else(|| CmdError::user("No menu is suspended"))?;
    config::restore_current(cx.editor(), suspended.frame, &suspended.windows);
    for mut menu in suspended.menus {
        if let Some((spec, keys)) = definition(cx.editor(), &menu.spec.name) {
            menu.replace_definition(spec, keys);
        }
        menu.transient = keymap_of(cx.editor(), &menu.spec.name).map(|keymap| push_keys(cx, keymap));
        cx.editor().ext.get_or_default::<Menus>().open.push(menu);
    }
    show_again(cx, suspended.focus.as_ref());
    Ok(())
}

pub fn described(ed: &Editor) -> Option<(Arc<str>, Arc<str>)> {
    ed.ext.get::<Menus>()?.suspended.as_ref()?.item.clone()
}

/// While help is being built, key names must refer to the buffer under the menu.
pub fn suspended_for_help(ed: &Editor) -> bool {
    ed.ext
        .get::<Menus>()
        .is_some_and(|menus| menus.suspended.is_some())
}

struct HelpWatch;

impl PostInvocationHook for HelpWatch {
    fn after(&self, cx: &mut Cx<'_>, ended: &CommandEnd<'_>) {
        let outcome = &ended.outcome;
        let ed = cx.editor();
        let Some(suspended) = ed.ext.get::<Menus>().and_then(|m| m.suspended.as_ref()) else {
            return;
        };
        if !suspended.in_help(ed) || matches!(outcome, Err(CmdError::Quit)) {
            take_suspended(cx);
        }
    }
}

impl Suspended {
    fn in_help(&self, ed: &Editor) -> bool {
        let Some((view, buffer)) = self.help else {
            return true;
        };
        ed.focused_frame() == Some(self.frame)
            && selected(ed, self.frame) == Some(view)
            && ed.views.get(view).is_some_and(|v| v.buffer == buffer)
    }
}

fn help(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let again = core.update(|cx| {
            let asked = take_help(cx, &inv);
            let menu = cx.editor().ext.get_or_default::<Menus>().open.last_mut()?;
            menu.help = !asked;
            Some((asked, Arc::clone(&menu.spec.help_command)))
        })?;
        match again {
            None => Err(CmdError::user("No menu is open")),
            Some((true, name)) => {
                let settings = core.read(|r| super::settings::owner(r.editor(), &name).is_some())?;
                let command = if settings { "settings.menu" } else { name.as_ref() };
                describe_command(&core, &inv, command, None).await
            }
            Some((false, _)) => {
                core.update(|cx| {
                    cx.editor().message(
                        "Type a key of the menu for its help (\\<menu>\\[menu.help] again: the menu's own)",
                    );
                })?;
                Ok(())
            }
        }
    })
}

type MenuCommand = fn(&mut Cx<'_>, &Invocation, &Args) -> CmdResult;

fn quit(cx: &mut Cx<'_>, _: &Invocation, _: &Args) -> CmdResult {
    close(cx);
    Ok(())
}

fn resume_suspended(cx: &mut Cx<'_>, _: &Invocation, _: &Args) -> CmdResult {
    resume_menus(cx)
}

fn quit_all(cx: &mut Cx<'_>, _: &Invocation, _: &Args) -> CmdResult {
    close_all(cx);
    Ok(())
}

fn set(cx: &mut Cx<'_>, _: &Invocation, _: &Args) -> CmdResult {
    set_value(cx);
    Ok(())
}

fn save(cx: &mut Cx<'_>, _: &Invocation, _: &Args) -> CmdResult {
    save_value(cx);
    Ok(())
}

fn reset(cx: &mut Cx<'_>, _: &Invocation, _: &Args) -> CmdResult {
    reset_value(cx);
    Ok(())
}

fn older(cx: &mut Cx<'_>, _: &Invocation, _: &Args) -> CmdResult {
    history_step(cx, true);
    Ok(())
}

fn newer(cx: &mut Cx<'_>, _: &Invocation, _: &Args) -> CmdResult {
    history_step(cx, false);
    Ok(())
}

const COMMANDS: [(&str, StaticPlace, &str, MenuCommand); 8] = [
    (
        "menu.quit",
        StaticPlace::States(&["menu"]),
        "In an open menu (such as `git.dispatch`): close the innermost menu.",
        quit,
    ),
    (
        RESUME,
        StaticPlace::States(&["help-page-from-menu"]),
        "In a help page a menu opened (`menu.help`): bring back the menus it suspended, as they were (`\\<help-page>\\[help.quit]` \
         there).",
        resume_suspended,
    ),
    (
        "menu.quit_all",
        StaticPlace::States(&["menu"]),
        "In an open menu (such as `git.dispatch`): close every open menu.",
        quit_all,
    ),
    (
        "menu.set",
        StaticPlace::States(&["menu"]),
        "In an open menu with arguments (such as `git.commit`): use the menu's arguments as its value for \
         this session.",
        set,
    ),
    (
        "menu.save",
        StaticPlace::States(&["menu"]),
        "In an open menu with arguments (such as `git.commit`): save the menu's arguments as its value.",
        save,
    ),
    (
        "menu.reset",
        StaticPlace::States(&["menu"]),
        "In an open menu with arguments (such as `git.commit`): forget the menu's set and saved values.",
        reset,
    ),
    (
        "menu.history_previous",
        StaticPlace::States(&["menu"]),
        "In an open menu with arguments (such as `git.commit`): use the menu's previous arguments.",
        older,
    ),
    (
        "menu.history_next",
        StaticPlace::States(&["menu"]),
        "In an open menu with arguments (such as `git.commit`): use the menu's next arguments.",
        newer,
    ),
];

fn palette(fg: &str, bold: bool) -> FaceSpec {
    FaceSpec {
        weight: bold.then_some(Weight(700)),
        ..palette_face(Some(fg), None)
    }
}

fn preload(cx: &mut Cx<'_>, _: &[Value]) -> Result<Value, CmdError> {
    history::preload(&cx.services().store);
    Ok(Value::Nil)
}

/// Request the document before the store loads so the first menu sees its saved values.
fn preload_at_startup(ed: &mut Editor) {
    let starting = ed.phase() == CorePhase::Starting;
    let menus = ed.ext.get_or_default::<Menus>();
    if menus.preloading || !starting {
        return;
    }
    menus.preloading = true;
    let owner = ed.units.open("menu values");
    ed.subscribe(Subscription {
        id: SubId::default(),
        kind: EventKind::StartupDone,
        priority: 0,
        scope: Scope::Global,
        once: true,
        is_async: false,
        callback: Callback::Rust(Rc::new(preload)),
        owner,
    });
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    reg.command(
        CommandDef::at(
            StaticPlace::Internal,
            "menu.dispatch",
            "In an open menu (such as `git.dispatch`): act on the menu item of the key that ran it.",
            Handler::Async(dispatch),
        )
        .with_flags(CmdFlags::NO_REPEAT),
    )?;
    reg.command(CommandDef::at(
        StaticPlace::States(&["menu"]),
        HELP,
        "In an open menu (such as `git.dispatch`): describe the menu item of the next key; typed twice, the \
         menu's own command.",
        Handler::Async(help),
    ))?;
    for (name, place, doc, run) in COMMANDS {
        reg.command(CommandDef::at(place, name, doc, Handler::Sync(run)))?;
    }
    reg.keymap(MENU_MAP);
    define_predicate(reg, "menu.letter", Predicate::Key(menu_letter))?;
    reg.keymap(RESUME_MAP);
    reg.post_invocation(Rc::new(HelpWatch));
    let owner = reg.unit();
    reg.on(Subscription {
        id: SubId::default(),
        kind: EventKind::LayoutChanged,
        priority: 0,
        scope: Scope::Global,
        once: false,
        is_async: false,
        callback: Callback::Rust(Rc::new(on_layout)),
        owner,
    });
    reg.face(KEY_FACE, palette("accent", false));
    reg.face(INACTIVE_FACE, palette("fg-dim", false));
    reg.face(TITLE_FACE, palette("fg", true));
    reg.face(
        GROUP_FACE,
        FaceSpec {
            weight: Some(Weight(400)),
            ..palette_face(Some("cyan"), None)
        },
    );
    reg.face(FLAG_FACE, palette("fg", false));
    for (name, parent) in [(TOGGLE_FACE, KEY_FACE), (HINT_FACE, INACTIVE_FACE)] {
        let parent = ensure_face(reg.editor(), parent);
        reg.face(
            name,
            FaceSpec {
                inherit: smallvec::smallvec![parent],
                ..FaceSpec::default()
            },
        );
    }
    Ok(())
}
