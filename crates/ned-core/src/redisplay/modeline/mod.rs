// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Each frame shows its selected window's mode line. Lua segments can replace built-ins.
//! Keep the head position separate so cursor motion can reuse the other measured segments.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::hash::{Hash, Hasher};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use ned_base::{
    BufferId, CancelToken, FaceId, FrameId, InvocationId, Pos, SessionId, SubId, TimerId, UnitId, Version,
    ViewId,
};
use ned_display::{
    DisplayRow, Hit, HitArea, HitTarget, InputEvent, MapStop, MetricsTable, MouseButton, PointerKind,
    RowKind, RowMap, Run, RunFlags, StyleId, ViewGeom, cluster_cells,
};
use ned_text::{ChangeSet, Text};
use rustc_hash::FxHasher;
use smallvec::SmallVec;
use unicode_segmentation::UnicodeSegmentation;

use crate::buffer::{Buffer, BufferFlags};
use crate::command::def::{CmdError, CmdResult};
use crate::command::dispatch::PointerSink;
use crate::cx::{AsyncCx, Cx};
use crate::editor::Editor;

use crate::event::{EventKind, Runner, Scope, Subscription};
use crate::face::spec::{FaceSpec, Height, Weight, parse_color};
use crate::face::{self, FaceRemap};
use crate::option::{OptType, OptValue, TAB_WIDTH, opt};
use crate::registry::{RegisterError, Registrar};
use crate::runtime::defer::ScriptCall;
use crate::space::SpaceId;
use crate::term;
use crate::value::{Callback, Handle, ScriptError, ScriptFn, ScriptTask, SourceLoc, Value};
use crate::view::tab::Tab;
use crate::view::view::View;

mod activity;
mod bar;
mod column;
mod commands;
mod core_lighters;
mod lua;
mod parts;
mod place;
mod pointer;
mod segments;
mod style;

pub(crate) use self::activity::RunningNotice;
#[cfg(test)]
pub(crate) use self::activity::reveal_running;
pub use self::activity::{
    Activity, RUNNING_SHOWN_AFTER, RunningActivity, SharedActivity, WorkNotice, WorkerActivity, activity,
    define_buffer_activity, running, set_activity,
};
pub use self::bar::icon_text;
pub use self::column::MARK_SPACING;
pub use self::commands::{MINOR_MODE_MENU, TOGGLE_MINOR_MODES};
pub use self::parts::{Indicator, indicators};
pub(crate) use self::pointer::refresh_agent_echo;
pub(super) use self::pointer::refresh_hover;
pub use self::pointer::{ModeLinePointer, clicked};
pub use self::segments::{
    AgentDots, Dep, Lighter, LighterDef, MarkState, MarkStates, ModeLineProcess, Placement, RustSegment,
    SegmentAbout, SegmentCx, Span, TurnOff, define_lighter, define_mark_states, define_rust_segment,
    define_segment, define_segment_about, feature_lighter, feature_names, loose_state, parse_dep,
    remove_segment, set_process, set_running_process, space_state, tab_state,
};
pub(crate) use self::style::HAIRLINE_FACE;
pub use self::style::{
    BUSY_MARK, CONFLICT_MARK, ENCODING, EncodingShown, GAP, GIT_BRANCH, ICONS, MINOR_MODES_EXPANDED,
    MODIFIED_MARK, PADDING, PATH, POSITION, PathShown, READ_ONLY_MARK, SHOW_STATE, SPACES, STATE_STYLE,
    SpacesShown, StateShown, StateVisibility, TABS, TEXT_SIZE, TabsShown, UNSAVED_COUNT,
};
use self::{column::*, lua::*, parts::*, place::*, segments::*, style::*};

struct Built {
    shown: Shown,
    row: Arc<DisplayRow>,
    placed: Placements,
}

struct Earlier<'a> {
    groups: &'a Groups,
    placed: &'a Placements,
    position: &'a str,
}

impl Built {
    fn reusable_for(&self, groups: &Groups, metrics: (u64, u16, u16), faces: u64) -> Option<Earlier<'_>> {
        let old = &self.shown.groups;
        (self.shown.faces == faces && self.shown.metrics == metrics && old.remap == groups.remap).then_some(
            Earlier {
                groups: old,
                placed: &self.placed,
                position: &self.shown.position,
            },
        )
    }
}

#[derive(PartialEq, Eq)]
struct Shown {
    groups: Groups,
    position: String,
    width_px: u32,
    metrics: (u64, u16, u16),
    faces: u64,
}

#[derive(Default)]
pub struct ModeLines {
    lua: BTreeMap<Arc<str>, LuaSegment>,
    rust: BTreeMap<Arc<str>, (RustSegment, UnitId)>,
    /// Show front lighters newest first and trailing lighters oldest first.
    features: Vec<(LighterDef, UnitId)>,
    marks: Option<(MarkStates, UnitId)>,
    abouts: BTreeMap<Arc<str>, (SegmentAbout, UnitId)>,
    /// A press on a lighter cancels the pending menu.
    menu: Option<(InvocationId, CancelToken)>,
    rows: HashMap<ViewId, Built>,
    /// Registering or rolling back a face advances the epoch and invalidates cached IDs.
    roles: Option<(u64, Roles)>,
    /// Initial states and keys change independently of buffers entering or leaving normal state.
    normal_configured: bar::StateCheck<(u64, u64, u64)>,
    normal_in_use: bar::StateCheck<(u64, u64, usize)>,
    /// Keep the most recent line first so trimming evicts the oldest one.
    columns: HashMap<ViewId, Vec<ColumnMarks>>,
    generation: u64,
    hovered: Option<(ViewId, HitTarget)>,
    tab_wheel: Option<(FrameId, f32)>,
    /// Frame pixels of the pointer on the bar, to hit-test again when the row changes.
    pointer: Option<(FrameId, (f32, f32))>,
    mark_echo: Option<(FrameId, Arc<str>)>,
    described_mark: Option<pointer::MarkDescription>,
}

impl std::fmt::Debug for ModeLines {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModeLines")
            .field("lua", &self.lua.keys().collect::<Vec<_>>())
            .field("rust", &self.rust.keys().collect::<Vec<_>>())
            .field(
                "features",
                &self.features.iter().map(|(def, _)| def.name).collect::<Vec<_>>(),
            )
            .finish_non_exhaustive()
    }
}

fn state(ed: &mut Editor) -> &mut ModeLines {
    ed.ext.get_or_default::<ModeLines>()
}

struct Window {
    view: ViewId,
    buffer: BufferId,
    selected: bool,
    dimmed: bool,
    frame: Option<FrameId>,
}

/// Views outside all current tabs have no frame here.
fn window(ed: &Editor, view: ViewId) -> Option<Window> {
    let buffer = ed.views.get(view)?.buffer;
    let placed = ed.frames.iter().find_map(|(id, frame)| {
        let tab = frame.tab()?;
        let shown = tab.shows(view);
        shown.then_some((id, frame, tab))
    });
    let Some((id, frame, tab)) = placed else {
        return Some(Window {
            view,
            buffer,
            selected: false,
            dimmed: false,
            frame: None,
        });
    };
    Some(Window {
        view,
        buffer,
        selected: tab.selected == view,
        dimmed: !frame.echo.prompts.is_empty(),
        frame: Some(id),
    })
}

fn windows(ed: &Editor) -> Vec<ViewId> {
    let mut out = Vec::new();
    for (_, frame) in ed.frames.iter() {
        if let Some(tab) = frame.tab() {
            out.extend(tab.windows());
        }
    }
    out
}

pub fn row(ed: &mut Editor, view: ViewId, width_px: u32, metrics: &MetricsTable) -> Option<Arc<DisplayRow>> {
    let win = window(ed, view)?;
    let faces = face::realizer(ed).epoch();
    let roles = roles(ed, faces)?;
    let earlier = state(ed).rows.remove(&view);
    let at = (width_px, (metrics.epoch, metrics.cell_w, metrics.cell_h), faces);
    let built = bar_row(ed, &win, &roles, earlier, at, metrics)?;
    let row = Arc::clone(&built.row);
    let Editor { views, ext, .. } = ed;
    let state = ext.get_or_default::<ModeLines>();
    state.rows.retain(|v, _| views.contains_key(*v));
    state.columns.retain(|v, _| views.contains_key(*v));
    state.rows.insert(view, built);
    Some(row)
}

/// Whether a new frame shows the mode line.
pub fn global(_ed: &Editor) -> bool {
    true
}

/// Padding on each side in fractions of a row.
pub fn padding(ed: &Editor) -> f32 {
    opt(ed, PADDING, BufferId::default(), ViewId::default()) as f32
}

/// Gap above the hairline in fractions of a row.
pub fn gap(ed: &Editor) -> f32 {
    opt(ed, GAP, BufferId::default(), ViewId::default()) as f32
}

pub fn frame_row(
    ed: &mut Editor,
    frame: FrameId,
    width_px: u32,
    metrics: &MetricsTable,
) -> Option<Arc<DisplayRow>> {
    let view = ed.frames.get(frame)?.tab()?.selected;
    row(ed, view, width_px, metrics)
}

/// Where a row is built: its width in pixels, the metrics' epoch and cell size, the faces' epoch.
type Place = (u32, (u64, u16, u16), u64);

/// A matching fingerprint lets us reuse the groups. Even rebuilt groups can
/// reuse individual placements if faces, remap and metrics still match.
fn bar_row(
    ed: &mut Editor,
    win: &Window,
    roles: &Roles,
    earlier: Option<Built>,
    (width_px, metrics_key, faces): Place,
    metrics: &MetricsTable,
) -> Option<Built> {
    let at = line_col(ed, win.view)?;
    // Inline comparison rows report the other buffer's position.
    let position = match crate::view::rows::position(ed, win.view) {
        Some((label, at)) => bar::marked_position_text(&label, at),
        None => bar::position_text(at),
    };
    let buffer = ed.buffers.get(win.buffer)?;
    let view = ed.views.get(win.view)?;
    let reported = Reported::read(ed, win, view, buffer);
    let print = fingerprint(ed, win, view, buffer, &reported, faces);
    let (groups, kept) = match earlier {
        Some(Built {
            shown:
                Shown {
                    groups,
                    position: before,
                    width_px: width_before,
                    metrics: metrics_before,
                    faces,
                },
            row,
            placed,
        }) if groups.fingerprint == print => {
            if (&before, width_before, metrics_before) == (&position, width_px, metrics_key) {
                let shown = Shown {
                    groups,
                    position: before,
                    width_px,
                    metrics: metrics_key,
                    faces,
                };
                return Some(Built { shown, row, placed });
            }
            let kept = (metrics_before == metrics_key).then_some((placed, before));
            (groups, Kept::Same(kept))
        }
        earlier => (
            groups(ed, win, buffer, roles, &reported, print)?,
            Kept::Equal(earlier.map(Box::new)),
        ),
    };
    let placed = match kept {
        Kept::Same(Some((mut placed, before))) => {
            if before != position {
                place_positions(ed, &groups, &mut placed, &position, metrics);
            }
            placed
        }
        Kept::Same(None) | Kept::Equal(None) => place_all(ed, &groups, &Keep::Nothing, &position, metrics),
        Kept::Equal(Some(built)) => {
            let keep = built
                .reusable_for(&groups, metrics_key, faces)
                .map_or(Keep::Nothing, Keep::Equal);
            place_all(ed, &groups, &keep, &position, metrics)
        }
    };
    let row = lay_out(ed, &groups, &placed, &position, width_px, metrics);
    let shown = Shown {
        groups,
        position,
        width_px,
        metrics: metrics_key,
        faces,
    };
    Some(Built {
        shown,
        row: Arc::new(row),
        placed,
    })
}

enum Kept {
    /// Unchanged groups retain placements only with matching metrics.
    Same(Option<(Placements, String)>),
    /// Previous groups differ. Box the row to keep the enum small.
    Equal(Option<Box<Built>>),
}

fn roles(ed: &mut Editor, epoch: u64) -> Option<Roles> {
    if let Some((at, roles)) = state(ed).roles
        && at == epoch
    {
        return Some(roles);
    }
    let roles = Roles::of(ed)?;
    state(ed).roles = Some((epoch, roles));
    Some(roles)
}

/// Zero-based line and display column, using the terminal cursor while the program has the keys.
fn line_col(ed: &mut Editor, view: ViewId) -> Option<(u32, u32)> {
    let b = ed.views.get(view)?.buffer;
    if let Some(at) = ed.buffers.get(b).and_then(term::cursor_of) {
        return Some(at);
    }
    let tab = opt(ed, TAB_WIDTH, b, view);
    let Editor {
        buffers, views, ext, ..
    } = ed;
    let v = views.get(view)?;
    let buffer = buffers.get(v.buffer)?;
    let text = buffer.text();
    let head = v.sels.primary().head.min(text.len());
    let line = text.line_of(head);
    let range = text.line_range(line);
    let cut = text.floor_char_boundary(head.min(range.end));
    let lines = ext.get_or_default::<ModeLines>().columns.entry(view).or_default();
    match lines.iter().position(|m| m.of(buffer.id, tab, range.start)) {
        Some(i) => lines[..=i].rotate_right(1),
        None => {
            lines.truncate(LINES_MARKED - 1);
            lines.insert(0, ColumnMarks::new(buffer.id, tab, range.start, buffer.version()));
        }
    }
    let marks = &mut lines[0];
    if marks.version != buffer.version() {
        let first = buffer
            .changes()
            .since(marks.version)
            .map(|changes| first_edit(&changes));
        marks.rebase(buffer.version(), first);
    }
    // An open transaction's edits are not in the change log yet: marks at and after its first edit wait.
    let pending = buffer.open_tx().map(|tx| first_edit(tx.applied()));
    let (col, _) = marks.column(text, cut, pending.unwrap_or(Pos::MAX), pending.is_none());
    Some((line, col))
}

pub fn format(ed: &mut Editor, view: ViewId, metrics: &MetricsTable) -> Option<String> {
    let width = ed.frames.iter().find_map(|(_, frame)| {
        let geometry = super::frame_layout::layout(frame, metrics, &|v| super::mode_line_rows(ed, v));
        let place = geometry.views.iter().find(|place| place.view == view)?;
        Some(geometry.mode_line.map_or(place.geom.rect.w, |bar| bar.w))
    })?;
    let row = row(ed, view, width, metrics)?;
    let geom = ViewGeom {
        cell_w: metrics.cell_w.max(1),
        advance: Some(metrics.grid()),
        ..ViewGeom::default()
    };
    let frame = crate::files::marks::spinner_frame(ed);
    let text =
        ned_layout::screen_text::with_spinner(std::slice::from_ref(&row), &geom, &face::table(ed), frame);
    Some(text.trim_end_matches('\n').to_owned())
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    commands::install(reg)?;
    core_lighters::install(reg);
    for (name, spec) in role_faces() {
        if reg.editor().reg.faces.id(name).is_none() {
            reg.face(name, spec);
        }
    }
    for (name, parent) in PART_FACES {
        if reg.editor().reg.faces.id(name).is_none() {
            let inherit = parent.map(|parent| face::ensure_face(reg.editor(), parent));
            let spec = FaceSpec {
                inherit: inherit.into_iter().collect(),
                ..FaceSpec::default()
            };
            reg.face(name, spec);
        }
    }
    set_text_size(reg.editor());
    reg.pointer_sink(Rc::new(ModeLinePointer));
    Ok(())
}

#[cfg(test)]
mod tests;
