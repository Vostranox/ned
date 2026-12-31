// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The first matching display rule wins. User rules come first, newest first within each
//! owner class. Matching runs inside `AsyncCx::update` and must never call Lua.
//! Notify `Editor::routing_changed` after window or selection changes.

use std::sync::Arc;

use ned_base::{BufferId, FrameId, ModeId, OptionId, ViewId};
use ned_display::MetricsTable;

use super::float::{self, FloatAnchor};
use super::frame::metrics_of;
use super::ops::{self, Layouts, Place};
use super::side::{self, Side};
use super::tab::{self, SideSlot, Tab};
use super::view::{Dedication, ViewRole};
use super::window::{
    Axis, MIN_ROWS, SPLIT_DIRECTION, SPLIT_HEIGHT_THRESHOLD, SPLIT_MAX_WINDOWS, SPLIT_WIDTH_THRESHOLD,
    SplitDirection,
};
use crate::buffer::Role;
use crate::cx::Cx;
use crate::editor::Editor;
use crate::option::OptType;
use crate::registry::{OwnerClass, RegisterError, Registrar};
use crate::value::Value;

crate::declare_options! {
    /// The most rows a popup takes: the panel below the windows that shows help, compilations, lists and
    /// the other buffers the popup rules place there. A popup fits its buffer's lines up to that many;
    /// output that streams in (a compilation, a shell command) takes them all at once, so the popup does
    /// not grow as it arrives. A rule's own `fit` or `rows` wins
    /// (`ned.popup.match{ mode = "help-page", fit = 15 }`), and the windows and the echo area keep their rows.
    /// A terminal shown as a popup keeps its own 25 rows. A change resizes the popup shown.
    pub POPUP_MAX_ROWS: usize = "popup.max_rows", default usize::from(POPUP_ROWS), scopes GLOBAL,
        flags PERSIST, type OptType::Int { min: 3, max: i64::MAX }, example 15;
}

const POPUP_ROWS: u16 = 25;

#[derive(Clone, Debug)]
pub struct DisplayRule {
    pub when: BufferMatch,
    pub action: DisplayAction,
    pub params: DisplayParams,
}

#[derive(Clone, Debug)]
pub enum BufferMatch {
    /// The buffer's major mode is this mode or derives from it (`compile-output` matches `results` too).
    Mode(ModeId),
    Kind(Arc<str>),
    Role(Role),
    /// The buffer's value of this option, as it resolves without a view, equals this value.
    Opt(OptionId, Value),
    Pred(fn(&Editor, BufferId) -> bool),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DisplayAction {
    /// The selected window, even when another window shows the buffer already. From a side slot or
    /// a dedicated window, falls back to `Other`.
    Same,
    /// Leave the buffer hidden if no window already shows it.
    Reuse,
    /// Prefer another window showing the buffer, then a split, then the least recently used
    /// eligible window. The selected tree window is a last resort. Exclude side slots.
    Other,
    /// A window that shows the buffer already, else the tab's bottom side slot as [`show_side`] fills it.
    BottomPopup,
    /// Use `height`. Fall back to `Other` if too small or at the split limit.
    Below,
    /// Fall back to `Other` if too narrow or at the split limit.
    Right,
    Float(FloatAnchor),
    Tab,
    /// Reuse a window already showing the buffer on that side.
    Side {
        side: Side,
        /// The place among the side's windows, the lowest first (top). The top and bottom have one slot each.
        slot: i32,
        /// Its width (left, right) or height (top, bottom). With `None`, a reused side window keeps
        /// its width. A new one uses the section column's width, then the side's saved width, then
        /// [`side::DEFAULT_COLS`]. The top and bottom slots use [`DisplayParams::height`] by default.
        size: Option<Fit>,
    },
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DisplayParams {
    /// Applies to `Below` and side slots. Reused slots can refit.
    pub height: Fit,
    /// New tabs always take focus. Floats never do.
    pub select: bool,
    pub no_other_window: bool,
    /// Weak dedication also applies to reused side slots.
    pub dedicated: bool,
}

impl DisplayParams {
    pub const POPUP: DisplayParams = DisplayParams {
        height: Fit::Popup,
        select: true,
        no_other_window: true,
        dedicated: false,
    };

    pub const PLAIN: DisplayParams = DisplayParams {
        height: Fit::Max(50),
        select: false,
        no_other_window: false,
        dedicated: false,
    };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum Fit {
    Content {
        max_percent: u8,
    },
    /// This percentage of the frame's rows at once, however few rows the buffer needs.
    Max(u8),
    ContentRows {
        max_rows: u16,
    },
    /// Reserve all rows at once so streaming output never grows the window.
    MaxRows(u16),
    /// Read `popup.max_rows` at fit time.
    Popup,
}

impl Fit {
    pub fn resolve(self, ed: &Editor) -> Fit {
        match self {
            Fit::Popup => {
                let rows = crate::option::opt(ed, POPUP_MAX_ROWS, BufferId::default(), ViewId::default());
                let max_rows = u16::try_from(rows).unwrap_or(u16::MAX);
                Fit::ContentRows { max_rows }
            }
            fit => fit,
        }
    }

    fn follows_frame(self) -> bool {
        matches!(self, Fit::Content { .. } | Fit::Max(_))
    }

    /// Streaming buffers take the cap immediately. Call [`Fit::resolve`] first to use the
    /// configured popup limit instead of the default.
    pub fn rows(self, lines: u32, frame_rows: u32, streams: bool) -> u32 {
        let needed = lines.max(1);
        let percent = |p: u8| frame_rows * u32::from(p.min(100)) / 100;
        let content_rows = |max_rows: u16| {
            let cap = u32::from(max_rows);
            if streams { cap } else { needed.min(cap) }
        };
        match self {
            Fit::Content { max_percent } if streams => percent(max_percent),
            Fit::Content { max_percent } => needed.min(percent(max_percent)),
            Fit::Max(p) => percent(p),
            Fit::ContentRows { max_rows } => content_rows(max_rows),
            Fit::MaxRows(rows) => u32::from(rows),
            Fit::Popup => content_rows(POPUP_ROWS),
        }
        .max(MIN_ROWS)
    }
}

/// Resolve names at match time so modes and options can be registered after the rule.
#[derive(Clone, Debug, PartialEq)]
pub enum NamedMatch {
    Mode(Arc<str>),
    Kind(Arc<str>),
    Role(Role),
    Opt(Arc<str>, Value),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RuleId(pub u64);

#[derive(Debug)]
struct Stored {
    id: RuleId,
    matcher: Matcher,
    action: DisplayAction,
    params: DisplayParams,
    class: OwnerClass,
}

#[derive(Clone, Debug)]
enum Matcher {
    Mode(ModeId),
    ModeNamed(Arc<str>),
    Kind(Arc<str>),
    Role(Role),
    Opt(OptionId, Value),
    OptNamed(Arc<str>, Value),
    Pred(fn(&Editor, BufferId) -> bool),
}

#[derive(Debug, Default)]
pub(crate) struct DisplayRules {
    rules: Vec<Stored>,
    next: u64,
}

impl DisplayRules {
    fn insert(&mut self, rule: Stored) {
        let at = self
            .rules
            .iter()
            .position(|r| r.class <= rule.class)
            .unwrap_or(self.rules.len());
        self.rules.insert(at, rule);
    }
}

pub fn add_rule(reg: &mut Registrar<'_>, rule: DisplayRule) -> RuleId {
    let matcher = match rule.when {
        BufferMatch::Mode(mode) => Matcher::Mode(mode),
        BufferMatch::Kind(kind) => Matcher::Kind(kind),
        BufferMatch::Role(role) => Matcher::Role(role),
        BufferMatch::Opt(option, value) => Matcher::Opt(option, value),
        BufferMatch::Pred(f) => Matcher::Pred(f),
    };
    store(reg, matcher, rule.action, rule.params)
}

pub fn add_named_rule(
    reg: &mut Registrar<'_>,
    when: NamedMatch,
    action: DisplayAction,
    params: DisplayParams,
) -> RuleId {
    let matcher = match when {
        NamedMatch::Mode(name) => Matcher::ModeNamed(name),
        NamedMatch::Kind(kind) => Matcher::Kind(kind),
        NamedMatch::Role(role) => Matcher::Role(role),
        NamedMatch::Opt(name, value) => Matcher::OptNamed(name, value),
    };
    store(reg, matcher, action, params)
}

fn store(reg: &mut Registrar<'_>, matcher: Matcher, action: DisplayAction, params: DisplayParams) -> RuleId {
    let class = reg.class();
    let rules = reg.editor().ext.get_or_default::<DisplayRules>();
    rules.next += 1;
    let id = RuleId(rules.next);
    rules.insert(Stored {
        id,
        matcher,
        action,
        params,
        class,
    });
    reg.record(move |cx| {
        remove_rule(cx.editor(), id);
    });
    id
}

pub fn remove_rule(ed: &mut Editor, id: RuleId) -> bool {
    let Some(rules) = ed.ext.get_mut::<DisplayRules>() else {
        return false;
    };
    let before = rules.rules.len();
    rules.rules.retain(|r| r.id != id);
    rules.rules.len() != before
}

#[derive(Clone, Debug, PartialEq)]
pub struct RuleInfo {
    pub id: RuleId,
    pub when: NamedMatch,
    pub action: DisplayAction,
    pub params: DisplayParams,
}

/// The rules in the order they are consulted, omitting Rust predicates and rules whose mode or option
/// id cannot be resolved.
pub fn rules(ed: &Editor) -> Vec<RuleInfo> {
    let Some(rules) = ed.ext.get::<DisplayRules>() else {
        return Vec::new();
    };
    rules
        .rules
        .iter()
        .filter_map(|r| {
            let when = match &r.matcher {
                Matcher::Mode(mode) => NamedMatch::Mode(Arc::clone(&ed.reg.modes.get(*mode)?.name)),
                Matcher::ModeNamed(name) => NamedMatch::Mode(Arc::clone(name)),
                Matcher::Kind(kind) => NamedMatch::Kind(Arc::clone(kind)),
                Matcher::Role(role) => NamedMatch::Role(*role),
                Matcher::Opt(option, value) => {
                    NamedMatch::Opt(Arc::clone(&ed.reg.options.get(*option)?.name), value.clone())
                }
                Matcher::OptNamed(name, value) => NamedMatch::Opt(Arc::clone(name), value.clone()),
                Matcher::Pred(_) => return None,
            };
            Some(RuleInfo {
                id: r.id,
                when,
                action: r.action,
                params: r.params,
            })
        })
        .collect()
}

pub fn matching(ed: &Editor, buf: BufferId) -> Option<(DisplayAction, DisplayParams)> {
    let rules = ed.ext.get::<DisplayRules>()?;
    rules
        .rules
        .iter()
        .find(|r| matches(ed, buf, &r.matcher))
        .map(|r| (r.action, r.params))
}

fn matches(ed: &Editor, buf: BufferId, matcher: &Matcher) -> bool {
    let Some(b) = ed.buffers.get(buf) else {
        return false;
    };
    match matcher {
        Matcher::Mode(mode) => crate::mode::def::derived_p(&ed.reg.modes, b.major, *mode),
        Matcher::ModeNamed(name) => crate::mode::named(ed, name)
            .is_some_and(|mode| crate::mode::def::derived_p(&ed.reg.modes, b.major, mode)),
        Matcher::Kind(kind) => b.props.kind == *kind,
        Matcher::Role(role) => b.props.role == *role,
        Matcher::Opt(option, value) => option_value(ed, buf, *option).as_ref() == Some(value),
        Matcher::OptNamed(name, value) => ed
            .reg
            .options
            .id(name)
            .is_some_and(|option| option_value(ed, buf, option).as_ref() == Some(value)),
        Matcher::Pred(f) => f(ed, buf),
    }
}

fn option_value(ed: &Editor, buf: BufferId, option: OptionId) -> Option<Value> {
    ed.reg.options.get(option)?;
    Some(crate::option::store::value(ed, option, Some(buf), None))
}

/// Use `action` and `params` only when no rule matches. Returns `None` for a missing buffer,
/// a suppressed display or a placement that found no window.
pub fn display_buffer(
    cx: &mut Cx<'_>,
    buf: BufferId,
    action: DisplayAction,
    params: DisplayParams,
) -> Option<ViewId> {
    display(cx, buf, action, params, Counted::Mains)
}

/// Reuse an existing view in the sender's tab before consulting display rules.
/// Place in the sender's tab without switching tabs or replacing the sender or selected window.
pub fn display_unselected(
    cx: &mut Cx<'_>,
    sender: ViewId,
    buf: BufferId,
    action: DisplayAction,
    params: DisplayParams,
) -> Option<ViewId> {
    let ed = cx.editor();
    let loc = ops::locate(ed, sender)?;
    let f = ed.frames.get(loc.frame)?;
    let tab = ops::tab_at(ed, loc)?;
    if let Some(view) = reuse(ed, tab, buf).or_else(|| {
        f.floats
            .iter()
            .map(|float| float.view)
            .find(|&view| ed.views.get(view).is_some_and(|v| v.buffer == buf))
    }) {
        ed.set_panel_dir(view, buf, ed.panel_dir(buf, sender));
        return Some(view);
    }

    beside_sender(cx, sender, buf, action, params)
}

fn beside_sender(
    cx: &mut Cx<'_>,
    sender: ViewId,
    buf: BufferId,
    action: DisplayAction,
    params: DisplayParams,
) -> Option<ViewId> {
    let ed = cx.editor();
    let loc = ops::locate(ed, sender)?;
    let f = ed.frames.get(loc.frame)?;
    let tab = ops::tab_at(ed, loc)?;
    let rule = matching(ed, buf);
    let (action, mut params) = rule.unwrap_or((action, params));
    let protected = |v| v == sender || v == tab.selected;
    let slot_protected = |top| tab.slot(top).is_some_and(|slot| protected(slot.view));
    let fallback = [false, true].into_iter().find(|top| !slot_protected(*top));
    let takes_sender = match action {
        DisplayAction::Same | DisplayAction::Tab => true,
        DisplayAction::Reuse => reuse(ed, tab, buf).is_some_and(protected),
        // Floats cover the whole frame, including the tab the user moved to.
        DisplayAction::Float(_) => loc.tab != f.current,
        DisplayAction::BottomPopup => slot_protected(false),
        DisplayAction::Side { side, slot, .. } => match side.slot_top() {
            Some(top) => slot_protected(top),
            None => side::destination(ed, side::windows(ed, loc.frame, loc.tab), buf, side, slot)
                .is_some_and(|w| protected(w.view)),
        },
        _ => false,
    };
    let action = if takes_sender {
        // A default popup becomes an ordinary window. Keep any parameters the user chose.
        if rule.is_none() {
            params = DisplayParams::PLAIN;
        }
        DisplayAction::Other
    } else {
        action
    };
    params.select = false;
    let dest = Destination {
        frame: loc.frame,
        index: loc.tab,
        counted: Counted::KeepSender(sender),
    };
    let shown = place(cx, dest, buf, action, params);
    // A split can run out of room. The free popup slot still leaves the sender visible.
    if shown.is_none()
        && matches!(
            action,
            DisplayAction::Other | DisplayAction::Below | DisplayAction::Right
        )
    {
        let side = if fallback? { Side::Top } else { Side::Bottom };
        return place(
            cx,
            dest,
            buf,
            DisplayAction::Side {
                side,
                slot: 0,
                size: None,
            },
            params,
        );
    }
    shown
}

/// Count a list's side window or slot toward the split limit so a two-window limit
/// lets the item reuse the sole main window.
pub fn display_from_list(
    cx: &mut Cx<'_>,
    buf: BufferId,
    params: DisplayParams,
    keep: Option<ViewId>,
) -> Option<ViewId> {
    if let Some(sender) = keep {
        let view = beside_sender(cx, sender, buf, DisplayAction::Other, params)?;
        if params.select {
            ops::select(cx.editor(), view).ok()?;
        }
        return Some(view);
    }
    display(cx, buf, DisplayAction::Other, params, Counted::WithOrigin)
}

/// Bypass rules so a help page can open beside the list even if both use the bottom slot.
pub fn display_beside_list(cx: &mut Cx<'_>, buf: BufferId, params: DisplayParams) -> Option<ViewId> {
    let dest = Destination::focused(cx.editor(), Counted::WithOrigin)?;
    place(cx, dest, buf, DisplayAction::Other, params)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Counted {
    Mains,
    WithOrigin,
    /// Count the sending window and preserve both it and the selected window.
    KeepSender(ViewId),
}

impl Counted {
    fn origin(self, tab: &Tab) -> ViewId {
        match self {
            Self::KeepSender(view) => view,
            Self::Mains | Self::WithOrigin => tab.selected,
        }
    }
}

/// A display acts on one tab throughout, even when its frame is showing another.
#[derive(Clone, Copy)]
struct Destination {
    frame: FrameId,
    index: usize,
    counted: Counted,
}

impl Destination {
    fn focused(ed: &Editor, counted: Counted) -> Option<Self> {
        let frame = ed.focused_frame()?;
        let index = ed.frames.get(frame)?.current;
        Some(Self {
            frame,
            index,
            counted,
        })
    }

    fn tab(self, ed: &Editor) -> Option<&Tab> {
        ed.frames.get(self.frame)?.tabs.get(self.index)
    }
}

fn display(
    cx: &mut Cx<'_>,
    buf: BufferId,
    action: DisplayAction,
    params: DisplayParams,
    counted: Counted,
) -> Option<ViewId> {
    let (action, params) = matching(cx.editor(), buf).unwrap_or((action, params));
    let dest = Destination::focused(cx.editor(), counted)?;
    place(cx, dest, buf, action, params)
}

fn place(
    cx: &mut Cx<'_>,
    dest: Destination,
    buf: BufferId,
    action: DisplayAction,
    params: DisplayParams,
) -> Option<ViewId> {
    let origin = dest.counted.origin(dest.tab(cx.editor())?);
    let dir = cx.editor().panel_dir(buf, origin);
    let view = place_window(cx, dest, buf, action, params)?;
    cx.editor().set_panel_dir(view, buf, dir);
    Some(view)
}

fn place_window(
    cx: &mut Cx<'_>,
    dest: Destination,
    buf: BufferId,
    action: DisplayAction,
    params: DisplayParams,
) -> Option<ViewId> {
    let ed = cx.editor();
    ed.buffers.get(buf)?;
    let frame = dest.frame;
    let tab = dest.tab(ed)?;
    // Side slots apply their own flags. Elsewhere a display marks only a window it opens.
    let before = tab.windows();
    let view = match action {
        DisplayAction::Same => same(cx, dest, buf),
        DisplayAction::Reuse => reuse(ed, tab, buf),
        DisplayAction::Other => other(cx, dest, buf),
        DisplayAction::BottomPopup => {
            let Some(view) = reuse(ed, tab, buf) else {
                return show_slot_at(cx, (frame, dest.index), buf, params, false);
            };
            Some(view)
        }
        DisplayAction::Below => below(cx, dest, buf, params),
        DisplayAction::Right => right(cx, dest, buf),
        DisplayAction::Float(anchor) => {
            let view = float::open(cx.editor(), frame, buf, anchor, anchor.default_z())?;
            float::card(cx.editor(), view);
            return Some(view);
        }
        DisplayAction::Tab => {
            let ed = cx.editor();
            let index = tab::new_tab(ed, frame, None, buf).ok()?;
            ed.frames.get(frame)?.tabs.get(index).map(|t| t.selected)
        }
        DisplayAction::Side { side, slot, size } => {
            let view = side::show(cx, (frame, dest.index), buf, side, slot, size, params);
            if side.slot_top().is_some() {
                // `show_slot_at` already applied the flags and selected the slot when requested.
                return view;
            }
            view
        }
        DisplayAction::None => None,
    }?;
    apply(cx.editor(), view, params, !before.contains(&view));
    Some(view)
}

fn apply(ed: &mut Editor, view: ViewId, params: DisplayParams, opened: bool) {
    if opened && let Some(v) = ed.views.get_mut(view) {
        if params.dedicated && v.dedicated == Dedication::None {
            v.dedicated = Dedication::Weak;
        }
        v.no_other_window |= params.no_other_window;
    }
    if params.select {
        let _ = ops::select(ed, view);
    }
}

fn reuse(ed: &Editor, tab: &Tab, buf: BufferId) -> Option<ViewId> {
    let shows = |v: &ViewId| ed.views.get(*v).is_some_and(|view| view.buffer == buf);
    std::iter::once(tab.selected)
        .chain(tab.windows())
        .find(|v| tab.shows(*v) && shows(v))
}

fn same(cx: &mut Cx<'_>, dest: Destination, buf: BufferId) -> Option<ViewId> {
    let ed = cx.editor();
    let selected = dest.tab(ed)?.selected;
    let place = ops::locate(ed, selected).map(|l| l.place);
    let dedicated = ed
        .views
        .get(selected)
        .is_none_or(|v| v.dedicated != Dedication::None);
    if place != Some(Place::Window) || dedicated {
        return other(cx, dest, buf);
    }
    ops::show(cx.editor(), selected, buf).ok()
}

fn other(cx: &mut Cx<'_>, dest: Destination, buf: BufferId) -> Option<ViewId> {
    let ed = cx.editor();
    let tab = dest.tab(ed)?;
    let selected = tab.selected;
    let showing = tab.root.views().into_iter().find(|v| {
        *v != selected
            && dest.counted != Counted::KeepSender(*v)
            && ed.views.get(*v).is_some_and(|view| view.buffer == buf)
    });
    if showing.is_some() {
        return showing;
    }
    if let Some(view) = pop_up(cx, dest, buf) {
        return Some(view);
    }
    let ed = cx.editor();
    let tab = dest.tab(ed)?;
    let counted = dest.counted;
    let target = ops::least_recent_matching(ed, tab, |v| v != selected && counted != Counted::KeepSender(v))
        .or_else(|| {
            (!matches!(counted, Counted::KeepSender(_)) && tab.root.contains(selected)).then_some(selected)
        })?;
    ops::show(ed, target, buf).ok()
}

fn pop_up(cx: &mut Cx<'_>, dest: Destination, buf: BufferId) -> Option<ViewId> {
    let Destination {
        frame,
        index,
        counted,
    } = dest;
    let metrics = metrics_of(cx, frame);
    let ed = cx.editor();
    let tab = dest.tab(ed)?;
    let mains = side::main_count(ed, frame, index, tab);
    if counted_windows(ed, frame, index, tab, counted) >= max_windows(ed, tab) {
        return None;
    }
    let cells = ops::window_cells(ed, frame, index, &metrics);
    let usable = |v: &ViewId| {
        ed.views
            .get(*v)
            .is_some_and(|view| view.dedicated == Dedication::None && !view.skipped_by_other())
    };
    let area = |v: ViewId| {
        cells
            .iter()
            .find(|(w, _)| *w == v)
            .map_or(0, |(_, c)| c.cols * c.rows)
    };
    // On ties prefer the selected window, then the first after it in cyclic order.
    let (largest, _) =
        ops::from_selected(tab)
            .into_iter()
            .filter(usable)
            .fold((None, 0), |(best, most), v| {
                let size = area(v);
                if size > most {
                    (Some(v), size)
                } else {
                    (best, most)
                }
            });
    let alone = mains == 1;
    let plans: Vec<(ViewId, Axis)> = largest
        .into_iter()
        .chain(ops::least_recent(ed, tab, None))
        .filter_map(|window| split_axis(ed, window, alone, &metrics).map(|axis| (window, axis)))
        .collect();
    plans
        .into_iter()
        .find_map(|(window, axis)| ops::split_showing(cx, window, axis, true, None, buf).ok())
}

fn max_windows(ed: &Editor, tab: &Tab) -> usize {
    let limit = match ed.views.get(tab.selected) {
        Some(view) => crate::option::opt(ed, SPLIT_MAX_WINDOWS, view.buffer, tab.selected),
        None => (SPLIT_MAX_WINDOWS.default)(),
    };
    usize::try_from(limit).unwrap_or(usize::MAX)
}

fn counted_windows(ed: &Editor, frame: FrameId, index: usize, tab: &Tab, counted: Counted) -> usize {
    let on_side = |view| tab.slot_of(view).is_some() || side::find(ed, frame, index, view).is_some();
    let from_side = match counted {
        Counted::Mains => false,
        Counted::WithOrigin => on_side(tab.selected),
        Counted::KeepSender(sender) => on_side(sender) || on_side(tab.selected),
    };
    side::main_count(ed, frame, index, tab) + usize::from(from_side)
}

fn at_window_limit(ed: &Editor, dest: Destination) -> bool {
    dest.tab(ed).is_none_or(|tab| {
        counted_windows(ed, dest.frame, dest.index, tab, dest.counted) >= max_windows(ed, tab)
    })
}

/// In `auto`, the sole main window may split below even under the height threshold.
fn split_axis(ed: &Editor, window: ViewId, alone: bool, metrics: &MetricsTable) -> Option<Axis> {
    let buffer = ed.views.get(window)?.buffer;
    let splittable = |axis| ops::splittable(ed, window, axis, metrics);
    let first_of = |first: Axis| {
        [first, first.flipped()]
            .into_iter()
            .find(|axis| splittable(*axis))
    };
    match crate::option::opt(ed, SPLIT_DIRECTION, buffer, window) {
        SplitDirection::Right => first_of(Axis::Horizontal),
        SplitDirection::Below => first_of(Axis::Vertical),
        SplitDirection::Auto => {
            let cells = ops::cells_of(ed, window, metrics)?;
            let height = crate::option::opt(ed, SPLIT_HEIGHT_THRESHOLD, buffer, window);
            let width = crate::option::opt(ed, SPLIT_WIDTH_THRESHOLD, buffer, window);
            let vertical = splittable(Axis::Vertical);
            if vertical && cells.rows >= height {
                Some(Axis::Vertical)
            } else if splittable(Axis::Horizontal) && cells.cols >= width {
                Some(Axis::Horizontal)
            } else if alone && vertical {
                Some(Axis::Vertical)
            } else {
                None
            }
        }
    }
}

fn below(cx: &mut Cx<'_>, dest: Destination, buf: BufferId, params: DisplayParams) -> Option<ViewId> {
    let frame = dest.frame;
    let metrics = metrics_of(cx, frame);
    let streaming = streams(cx, buf);
    let ed = cx.editor();
    if at_window_limit(ed, dest) {
        return other(cx, dest, buf);
    }
    let selected = dest.counted.origin(dest.tab(ed)?);
    let rows = ops::cells_of(ed, selected, &metrics).map(|cells| {
        let (_, frame_rows) = ed.frames.get(frame).map_or((1, 2), |f| f.cells(&metrics));
        params
            .height
            .resolve(ed)
            .rows(lines(ed, buf), frame_rows, streaming)
            .min(cells.rows)
    });
    rows.and_then(|rows| ops::split_showing(cx, selected, Axis::Vertical, true, Some(rows), buf).ok())
        .or_else(|| other(cx, dest, buf))
}

fn right(cx: &mut Cx<'_>, dest: Destination, buf: BufferId) -> Option<ViewId> {
    let ed = cx.editor();
    if at_window_limit(ed, dest) {
        return other(cx, dest, buf);
    }
    let selected = dest.counted.origin(dest.tab(ed)?);
    ops::split_showing(cx, selected, Axis::Horizontal, true, None, buf)
        .ok()
        .or_else(|| other(cx, dest, buf))
}

fn lines(ed: &Editor, buf: BufferId) -> u32 {
    let text = ed.buffers.get(buf).map_or(1, |b| b.text().line_count().max(1));
    text + crate::list::look::extra_rows(ed, buf) + crate::list::table::extra_rows(ed, buf)
}

/// Clear this marker for exports so the popup fits the exported rows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StreamsOutput;

fn streams(cx: &mut Cx<'_>, buf: BufferId) -> bool {
    let owner = ned_proc::Owner::Buffer(buf);
    let running = cx.services().jobs.list().iter().any(|job| job.owner == owner);
    running
        || cx
            .editor()
            .buffers
            .get(buf)
            .is_some_and(|b| b.ext.get::<StreamsOutput>().is_some())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SlotFit {
    /// The original fit, before resolving options.
    pub fit: Fit,
    pub resolved: Fit,
    /// The line count at the last fit, including extra rows for lists and tables.
    pub lines: u32,
    /// Keep the slot at its cap across refits even after the process exits.
    pub streaming: bool,
    pub frame_rows: u32,
}

impl SlotFit {
    /// Keep the request even when the frame can only show part of it.
    fn rows(self) -> u16 {
        let rows = self.resolved.rows(self.lines, self.frame_rows, self.streaming);
        u16::try_from(rows).unwrap_or(u16::MAX)
    }
}

/// Run before frame layout. A user-sized slot has no fit and keeps its rows.
/// A slot that loses its last row gives up focus.
pub fn refit_side(ed: &mut Editor, frame: FrameId, metrics: &MetricsTable) {
    side::refit(ed, frame, metrics);
    refit_slot(ed, frame, false, metrics);
    refit_slot(ed, frame, true, metrics);
    ops::ensure_slot_focus(ed, frame);
}

fn refit_slot(ed: &mut Editor, frame: FrameId, top: bool, metrics: &MetricsTable) {
    let Some(slot) = ed
        .frames
        .get(frame)
        .and_then(|f| f.tab())
        .and_then(|t| t.slot(top))
    else {
        return;
    };
    let (Some(fitted), Some(buf)) = (slot.fit, ed.views.get(slot.view).map(|v| v.buffer)) else {
        return;
    };
    if ed.has_pending_flush() {
        ed.flush(buf);
    }
    let lines = lines(ed, buf);
    let resolved = fitted.fit.resolve(ed);
    let frame_rows = ed.frames[frame].cells(metrics).1;
    let resized = resolved.follows_frame() && frame_rows != fitted.frame_rows;
    if (fitted.streaming || lines == fitted.lines) && resolved == fitted.resolved && !resized {
        return;
    }
    let fit = SlotFit {
        resolved,
        lines,
        frame_rows,
        ..fitted
    };
    let rows = fit.rows();
    if let Some(side) = ed
        .frames
        .get_mut(frame)
        .and_then(|f| f.tab_mut())
        .and_then(|t| t.slot_mut(top).as_mut())
    {
        side.rows = rows;
        side.fit = Some(fit);
    }
    if rows != slot.rows {
        ops::layout_changed(ed, frame);
    }
}

/// Bypass rules for the bottom slot. Reuse the view only for the same buffer so an old
/// handle cannot hide its replacement.
pub fn show_side(cx: &mut Cx<'_>, buf: BufferId, params: DisplayParams) -> Option<ViewId> {
    let frame = cx.editor().focused_frame()?;
    show_slot(cx, frame, buf, params, false)
}

/// The top slot leaves `popup.toggle`'s last buffer unchanged.
pub fn show_slot(
    cx: &mut Cx<'_>,
    frame: FrameId,
    buf: BufferId,
    params: DisplayParams,
    top: bool,
) -> Option<ViewId> {
    let index = cx.editor().frames.get(frame)?.current;
    let dest = Destination {
        frame,
        index,
        counted: Counted::Mains,
    };
    let side = if top { Side::Top } else { Side::Bottom };
    place(
        cx,
        dest,
        buf,
        DisplayAction::Side {
            side,
            slot: 0,
            size: None,
        },
        params,
    )
}

pub(super) fn show_slot_at(
    cx: &mut Cx<'_>,
    (frame, index): (FrameId, usize),
    buf: BufferId,
    params: DisplayParams,
    top: bool,
) -> Option<ViewId> {
    let metrics = metrics_of(cx, frame);
    let streaming = streams(cx, buf);
    let ed = cx.editor();
    ed.buffers.get(buf)?;
    let f = ed.frames.get(frame)?;
    let frame_rows = f.cells(&metrics).1;
    let count = f.tabs.len();
    let tab = f.tabs.get(index)?;
    let old = tab.slot(top);
    let old_selected = old.is_some_and(|s| tab.selected == s.view);
    let kept = old.filter(|s| ed.views.get(s.view).is_some_and(|v| v.buffer == buf));
    let view = match kept {
        Some(slot) => {
            ed.flush(buf);
            slot.view
        }
        None => {
            tab::before_change_at(ed, frame, index);
            let role = ViewRole::Popup {
                no_other_window: params.no_other_window,
            };
            let view = ops::open_view(ed, buf, role);
            if let Some(old) = old {
                ops::close_view(ed, old.view);
            }
            view
        }
    };
    let fit = SlotFit {
        fit: params.height,
        resolved: params.height.resolve(ed),
        lines: lines(ed, buf),
        streaming,
        frame_rows,
    };
    if let Some(t) = ed.frames.get_mut(frame).and_then(|f| f.tabs.get_mut(index)) {
        *t.slot_mut(top) = Some(SideSlot {
            view,
            rows: fit.rows(),
            fit: Some(fit),
        });
        if old_selected {
            // Focus belongs to the slot even when its view is replaced.
            t.selected = view;
        }
    }
    if !top && let Some(state) = ed.ext.get_or_default::<Layouts>().tab(frame, index, count) {
        state.last_popup = Some((buf, None));
    }
    ops::layout_changed(ed, frame);
    // Apply flags even to a reused slot.
    apply(ed, view, params, true);
    Some(view)
}

/// Keep the buffer alive. If the slot had focus, prefer the most recently used main window.
pub fn hide_side(cx: &mut Cx<'_>, view: ViewId) {
    let ed = cx.editor();
    if let Some(loc) = ops::locate(ed, view).filter(|l| l.place == Place::Side) {
        ops::close_side(ed, loc, view);
    }
}

pub fn last_popup(ed: &mut Editor, frame: FrameId) -> Option<BufferId> {
    let (buffer, _) = saved_popup(ed, frame)?;
    ed.buffers.get(buffer).map(|_| buffer)
}

fn saved_popup(ed: &mut Editor, frame: FrameId) -> Option<(BufferId, Option<u16>)> {
    let (index, count) = ed.frames.get(frame).map(|f| (f.current, f.tabs.len()))?;
    ed.ext
        .get_or_default::<Layouts>()
        .tab(frame, index, count)?
        .last_popup
}

fn reopen_popup(cx: &mut Cx<'_>, frame: FrameId) -> Option<ViewId> {
    let (buffer, rows) = saved_popup(cx.editor(), frame)?;
    let mut params = DisplayParams::POPUP;
    if let Some(rows) = rows {
        params.height = Fit::MaxRows(rows);
    }
    let view = show_side(cx, buffer, params)?;
    if rows.is_some()
        && let Some(tab) = cx.editor().frames.get_mut(frame).and_then(|f| f.tab_mut())
        && let Some(slot) = &mut tab.side
    {
        slot.fit = None;
    }
    Some(view)
}

fn open_popup(ed: &Editor) -> Option<(FrameId, Option<ViewId>)> {
    let frame = ed.focused_frame()?;
    Some((frame, ed.frames.get(frame)?.tab()?.side.map(|s| s.view)))
}

pub fn toggle_popup(cx: &mut Cx<'_>) -> Option<ViewId> {
    let (frame, open) = open_popup(cx.editor())?;
    if let Some(view) = open {
        hide_side(cx, view);
        return None;
    }
    reopen_popup(cx, frame)
}

pub fn select_popup(cx: &mut Cx<'_>) -> Option<ViewId> {
    let (frame, open) = open_popup(cx.editor())?;
    if let Some(view) = open {
        ops::select(cx.editor(), view).ok()?;
        return Some(view);
    }
    reopen_popup(cx, frame)
}

/// Switch between a bottom popup and a main window. The top slot cannot be converted.
pub fn toggle_type(cx: &mut Cx<'_>) -> Option<ViewId> {
    let frame = cx.editor().focused_frame()?;
    let metrics = metrics_of(cx, frame);
    let ed = cx.editor();
    let selected = ops::selected(ed, frame)?;
    let loc = ops::locate(ed, selected)?;
    let buffer = ed.views.get(selected)?.buffer;
    let position = super::view::ViewPosition::capture(ed, selected)?;
    let view = match loc.place {
        Place::Side => {
            let f = ed.frames.get(frame)?;
            let areas = f.areas(&metrics);
            let (_, cells) = areas.side.filter(|(view, _)| *view == selected)?;
            let room = areas.windows.rows + cells.rows;
            let share = cells.rows as f32 / room as f32;
            hide_side(cx, selected);
            let ed = cx.editor();
            tab::before_change(ed, frame);
            let view = ops::open_view(ed, buffer, ViewRole::Window);
            let index = ed.frames.get(frame)?.current;
            // Below the main windows: the side windows keep the frame's height.
            side::with_main(ed, frame, index, |main| {
                main.split_root(view, Axis::Vertical, true, share)
            });
            ops::layout_changed(ed, frame);
            ops::select(ed, view).ok()?;
            Some(view)
        }
        Place::Window => {
            let f = ed.frames.get(frame)?;
            let alone = side::main_count(ed, frame, f.current, f.tab()?) == 1;
            if alone {
                // Without another buffer the window keeps this one.
                let _ = super::history::give_up(ed, selected);
            } else {
                ops::delete(ed, selected).ok()?;
            }
            show_side(cx, buffer, DisplayParams::POPUP)
        }
        Place::Float | Place::Prompt => None,
    }?;
    position.restore(&mut cx.editor().views[view]);
    Some(view)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)
}
