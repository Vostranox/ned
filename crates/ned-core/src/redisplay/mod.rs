// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Build at most one snapshot per batch. Reuse unchanged views and individual rows.
//! The budget is under 1 ms per changed view.

pub mod echo;
pub mod floats;
pub mod frame_layout;
pub mod images;
pub mod index;
pub mod modeline;
pub mod publish;
pub mod shot;
pub mod sig;
mod spinner;
pub mod view;

use std::collections::HashMap;
use std::ops::Range;
use std::sync::{Arc, Weak};
use std::time::Duration;

use ned_base::budget::{self, SpanId, StageTimes};
use ned_base::{BufferId, FaceId, FrameId, InputSeq, ViewId};
use ned_display::snapshot::Presentation;
use ned_display::{
    BufferIndex, CorePhase, CoreStatus, DisplayRow, EchoSnap, FloatShadow, FloatSnap, FrameModeLine,
    FrameSnap, HoverSpan, ImePurpose, ImeRequest, MetricsTable, PaneSide, RectPx, Rgba, RowKind, Run,
    RunFlags, Snapshot, StyleId, TermRoute, Urgency, ViewContent, ViewGeom, ViewSnap, WindowSpec,
    cluster_cells,
};
use ned_text::StyledText;
use smallvec::SmallVec;
use unicode_segmentation::UnicodeSegmentation;

use self::frame_layout::{FrameGeometry, ViewPlace};
use self::index::IndexBuilder;
use self::view::{BuiltView, Look, TextGrid, ViewStyles};
use crate::buffer::Buffer;
use crate::cx::Cx;
use crate::editor::Editor;
use crate::event::EventKind;
use crate::prompt::echo::PromptHost;
use crate::registry::{RegisterError, Registrar};
use crate::runtime::supervisor::Stopwatch;
use crate::server::{self, Frontend};
use crate::value::{Handle, Value};

/// Observe the focused frame after placing floats. Losing visibility ends a reading interval.
pub struct TrackVisibility(pub fn(&mut Editor, Option<&FrameSnap>) -> Vec<Presentation>);

/// Keeps the displayed rows of a buffer while its provider installs a replacement in batches.
/// The last owner releases the display, including when a render is cancelled.
#[derive(Clone, Debug, Default)]
pub struct DisplayUpdate(Arc<()>);

struct PendingDisplay(Weak<()>);

/// Commands depend on the whole document. A render can prune marks or replace a hunk's
/// contents while keeping the section under point and even its heading text.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct SectionTarget {
    document: u64,
    sels: u64,
}

impl SectionTarget {
    fn of(buffer: &Buffer, sels: u64) -> Option<Self> {
        let state = buffer.ext.get::<crate::section::SectionState>()?;
        (state.version == buffer.version()).then_some(Self {
            document: state.table().serial,
            sels,
        })
    }
}

impl DisplayUpdate {
    /// Begin before the first row changes so the previous view stays intact.
    pub fn begin(&self, buffer: &mut Buffer) {
        buffer.ext.insert(PendingDisplay(Arc::downgrade(&self.0)));
    }

    pub fn current(buffer: &Buffer) -> Option<Self> {
        buffer.ext.get::<PendingDisplay>()?.0.upgrade().map(Self)
    }

    /// Commands must still address the section on screen until the replacement frame is built.
    pub(crate) fn target_changed(ed: &mut Editor, view: ViewId, buffer: BufferId) -> bool {
        if ed
            .buffers
            .get(buffer)
            .and_then(|b| b.ext.get::<PendingDisplay>())
            .is_none()
        {
            return false;
        }
        ed.flush(buffer);
        let Some(v) = ed.views.get(view).filter(|v| v.visible.is_some()) else {
            return false;
        };
        let target = ed
            .buffers
            .get(buffer)
            .and_then(|b| SectionTarget::of(b, sig::selections_hash(&v.sels)));
        target.is_none() || target != v.shown_section
    }
}

/// What changed since the last snapshot beyond what signatures see.
#[derive(Clone, Debug, Default)]
pub(crate) struct Dirty {
    pub(crate) all: bool,
    pub(crate) geometry: bool,
}

#[derive(Clone, Debug)]
struct FrameMemo {
    geometry: FrameGeometry,
    size_px: (u32, u32),
    focused: Option<ViewId>,
    message: Option<Arc<str>>,
    look: Option<crate::prompt::echo::EchoLook>,
    echo: Arc<EchoSnap>,
    /// The appearance of a float can change independently of its view.
    floats: Vec<Arc<FloatSnap>>,
    minimize: u32,
    raise: u32,
    /// Repeat the token in every snapshot because any of them may create the window.
    activation: Option<Arc<str>>,
    mode_line: Option<FrameModeLine>,
    window: WindowSpec,
    vc_bar_width: u8,
}

/// Phase, taint, input gate holder and last interrupt sequence.
type StatusKey = (CorePhase, bool, Option<Arc<str>>, u64);

#[derive(Debug, Default)]
pub struct Redisplay {
    pub(crate) spinners: spinner::Spinners,
    seq: u64,
    views: HashMap<ViewId, BuiltView>,
    frames: HashMap<FrameId, FrameMemo>,
    status: Option<StatusKey>,
    index: IndexBuilder,
    buffers: Arc<BufferIndex>,
    input_seq: InputSeq,
    shown_input: InputSeq,
    times: StageTimes,
    sizes: Vec<((u64, u16), Arc<ned_layout::SizeTable>)>,
    panel_grids: Vec<((u64, u16), Arc<TextGrid>)>,
    panel_grids_built: u64,
    term_route: Option<(u64, Option<Arc<TermRoute>>)>,
    /// Parked frames can come and go without any other visible change.
    windowless: bool,
    /// Hover changes affect the UI's pointer shape.
    hover: Option<HoverSpan>,
    offscreen: bool,
    slowest_view: Option<(Arc<str>, Duration)>,
}

/// Allow two tables per display scale, one each for frame and text.
const SIZE_TABLES: usize = 8;

impl Redisplay {
    pub fn new() -> Self {
        Self::default()
    }

    /// Offscreen snapshots must leave command targets pointing at the sections on screen.
    pub fn offscreen() -> Self {
        Self {
            offscreen: true,
            ..Self::default()
        }
    }

    /// Returns `None` for no visible change or while waiting for prose metrics.
    /// Urgency affects scheduling only.
    pub fn run(&mut self, cx: &mut Cx<'_>, _why: Urgency) -> Option<Snapshot> {
        let _span = budget::span(SpanId::Redisplay);
        self.slowest_view = None;
        let now = cx.services().clock.now();
        let shared = cx.services().metrics.load_full();
        let gate = cx.gate().holder();
        let mut question = cx.gate().unseen_exit.get();
        let interrupt = cx.services().interrupt.last_interrupt();
        let ed = cx.editor();
        if shared.prose.is_none()
            && ed
                .ext
                .get::<crate::view::frame::InitialFontMetrics>()
                .is_some_and(|m| m.needs_prose)
        {
            return None;
        }
        let status = CoreStatus {
            phase: ed.phase(),
            tainted: ed.is_tainted(),
            gate,
            interrupt,
        };
        // Binding faces can dirty every view, so read the epoch before checking dirtiness.
        // Build the style table last to include stacks realized by views and mode lines.
        let epoch = crate::face::realizer(ed).epoch();
        if std::mem::take(&mut ed.dirty_mut().all) {
            self.forget();
        }
        ed.dirty_mut().geometry = false;
        let view_styles = self.styles(ed, epoch, &shared);
        let status_key = (
            status.phase,
            status.tainted,
            status.gate.clone(),
            status.interrupt.as_ref().map_or(0, |i| i.seq),
        );
        let mut changed = self.shown_input != self.input_seq || self.status.as_ref() != Some(&status_key);
        changed |= self.route_terminal(cx);
        let ed = cx.editor();
        changed |= self.spinners.visibility_changed;
        let mut frames: SmallVec<[FrameSnap; 1]> = SmallVec::new();
        // Detached frames keep their editor windows but must stay out of GUI snapshots.
        let ids: Vec<FrameId> = ed
            .frames
            .keys()
            .filter(|id| server::frontend_of(ed, *id) == Some(Frontend::Gui))
            .collect();
        for &id in &ids {
            // A frame without keyboard focus shows hollow window cursors. Its own flag decides.
            // The fallback in `focused_frame` is for routing keys and messages.
            let focused = ed.frames.get(id).is_some_and(|f| f.focused);
            // Frames on different displays can have different cell sizes.
            let own = ed
                .frames
                .get(id)
                .and_then(|f| f.metrics.clone())
                .filter(|metrics| metrics.epoch != shared.epoch);
            let (snap, frame_changed) = match own {
                Some(metrics) => {
                    let styles = self.styles(ed, epoch, &metrics);
                    self.frame(ed, id, focused, &styles, &metrics)
                }
                None => self.frame(ed, id, focused, &view_styles, &shared),
            };
            changed |= frame_changed;
            if !self.offscreen {
                let shown = snap
                    .as_ref()
                    .filter(|_| focused)
                    .and_then(|f| f.echo.prompt.as_ref())
                    .map(|p| p.id);
                question = crate::prompt::buffer::note_shown(ed, id, shown, now).or(question);
            }
            frames.extend(snap);
        }
        self.views.retain(|id, _| ed.views.contains_key(*id));
        images::ViewImages::retain(ed);
        let shown = self.frames.len();
        self.frames.retain(|id, _| ids.contains(id));
        changed |= self.frames.len() != shown;
        let windowless = frames.is_empty() && server::parked(ed).is_some();
        changed |= windowless != self.windowless;
        let hover = crate::list::mouse::hovered(ed).or_else(|| crate::view::pointer::hovered_button(ed));
        changed |= hover != self.hover;
        if !changed {
            return None;
        }
        let styles = publish::style_table(ed);
        self.spinners.show(ed, &mut frames, &styles, now, self.offscreen);
        self.windowless = windowless;
        self.hover.clone_from(&hover);
        self.seq += 1;
        self.shown_input = self.input_seq;
        self.status = Some(status_key);
        let times = StageTimes {
            built: budget::monotonic_us(),
            ..self.times
        };
        let unseen_question = question.and_then(|id| {
            let view = ed.prompts.get(id)?.view;
            let frame = frames
                .iter()
                .find(|f| f.echo.prompt.as_ref().is_some_and(|p| p.id == view))?;
            Some((frame.id, id))
        });
        let on_present = match ed.ext.get::<TrackVisibility>().map(|hook| hook.0) {
            Some(track) if !self.offscreen => {
                let focused = ed.focused_frame();
                let frame = frames.iter().find(|f| {
                    Some(f.id) == focused
                        && ed.frames.get(f.id).is_some_and(|frame| frame.focused)
                        && self.spinners.visible_frame(f)
                });
                track(ed, frame)
            }
            _ => Vec::new(),
        };
        Some(Snapshot {
            seq: self.seq,
            input_seq: self.input_seq,
            routed_seq: self.input_seq,
            styles,
            frames,
            unseen_question,
            on_present,
            status,
            term_route: self.term_route.as_ref().and_then(|(_, route)| route.clone()),
            buffers: Arc::clone(&self.buffers),
            times,
            windowless,
            hover,
        })
    }

    pub(crate) fn take_slowest_view(&mut self) -> Option<(Arc<str>, Duration)> {
        self.slowest_view.take()
    }

    pub fn seq(&self) -> u64 {
        self.seq
    }

    /// The UI bypasses the core only with a route from the current epoch.
    fn route_terminal(&mut self, cx: &mut Cx<'_>) -> bool {
        let ed = cx.editor();
        let epoch = ed.route().load();
        if self.term_route.as_ref().is_some_and(|(asked, _)| *asked == epoch) {
            return false;
        }
        let route = ed
            .reg
            .hooks
            .term_router
            .as_ref()
            .and_then(|router| router.route(ed, epoch));
        let route = route.filter(|_| cx.gate().pending_menu().is_none());
        let was = self
            .term_route
            .replace((epoch, route.clone()))
            .and_then(|(_, route)| route);
        match (was, route) {
            (None, None) => false,
            (Some(was), Some(route)) => !Arc::ptr_eq(&was, &route),
            _ => true,
        }
    }

    fn styles(&mut self, ed: &Editor, epoch: u64, metrics: &MetricsTable) -> ViewStyles {
        let pct = crate::face::scale::text_pct(ed);
        let text = self.grid(metrics, pct);
        ViewStyles {
            on_screen: !self.offscreen,
            ..ViewStyles::of(ed, epoch, self.sizes(metrics, 100), metrics.epoch, text)
        }
    }

    /// Only laid-out sections need taller rows. They share a grid per metrics epoch and text scale.
    fn panel_grid(
        &mut self,
        pct: u16,
        metrics: &MetricsTable,
        sizes: &Arc<ned_layout::SizeTable>,
    ) -> Arc<TextGrid> {
        let key = (metrics.epoch, pct);
        if let Some((_, found)) = self.panel_grids.iter().find(|(k, _)| *k == key) {
            return Arc::clone(found);
        }
        let panel = Arc::new(match self.grid(metrics, pct) {
            Some(grid) => grid.panel(),
            None => TextGrid {
                pct: 100,
                metrics: metrics.clone(),
                sizes: Arc::clone(sizes),
            }
            .panel(),
        });
        self.panel_grids_built += 1;
        if self.panel_grids.len() == SIZE_TABLES {
            self.panel_grids.remove(0);
        }
        self.panel_grids.push((key, Arc::clone(&panel)));
        panel
    }

    fn grid(&mut self, metrics: &MetricsTable, pct: u16) -> Option<TextGrid> {
        metrics.scaled(pct).map(|scaled| TextGrid {
            pct,
            sizes: self.sizes(&scaled, pct),
            metrics: scaled,
        })
    }

    /// Cache several scales so frames on different displays can reuse their tables.
    fn sizes(&mut self, metrics: &MetricsTable, pct: u16) -> Arc<ned_layout::SizeTable> {
        let key = (metrics.epoch, pct);
        if let Some(at) = self.sizes.iter().position(|(k, _)| *k == key) {
            let kept = self.sizes.remove(at);
            let sizes = Arc::clone(&kept.1);
            self.sizes.push(kept);
            return sizes;
        }
        let sizes = view::size_table(metrics, pct);
        if self.sizes.len() == SIZE_TABLES {
            self.sizes.remove(0);
        }
        self.sizes.push((key, Arc::clone(&sizes)));
        sizes
    }

    pub(crate) fn note_input(&mut self, seq: InputSeq, times: StageTimes) {
        if seq > self.input_seq {
            self.input_seq = seq;
            self.times = times;
        }
    }

    pub(crate) fn note_dispatched(&mut self, seq: InputSeq, at: u64) {
        if seq == self.input_seq {
            self.times.cmd_done = at;
        }
    }

    /// Update the rescue index every batch, even when skipping redisplay.
    pub(crate) fn index(&mut self, ed: &mut Editor) -> Arc<BufferIndex> {
        self.buffers = self.index.build(ed);
        Arc::clone(&self.buffers)
    }

    /// After a redisplay panic, the next run must rebuild every view.
    pub(crate) fn forget(&mut self) {
        self.views.clear();
        self.frames.clear();
    }

    fn frame(
        &mut self,
        ed: &mut Editor,
        id: FrameId,
        focused: bool,
        styles: &ViewStyles,
        metrics: &MetricsTable,
    ) -> (Option<FrameSnap>, bool) {
        // The side slot's height depends on its current line count, so refit before layout.
        crate::view::display_rule::refit_side(ed, id, metrics);
        let Some(frame) = ed.frames.get(id) else {
            return (None, true);
        };
        let mut geometry = frame_layout::layout(frame, metrics, &|view| mode_line_rows(ed, view));
        for side in crate::view::side::windows(ed, id, frame.current) {
            if let Some(place) = geometry.views.iter_mut().find(|p| p.view == side.view) {
                place.section = side.section;
            }
        }
        let size_px = frame.size_px;
        let scale = f64::from(frame.scale);
        let prompt_view = frame
            .echo
            .prompts
            .last()
            .and_then(|p| ed.prompts.get(*p))
            .map(|p| p.view);
        let host = prompt_view.and_then(|view| frame.echo.host_of(view));
        let list = (frame.echo.above, frame.echo.below);
        let focus = ed.focused_view(id);
        let focused_view = focus.filter(|_| focused);
        let previous = self.frames.get(&id).cloned();
        let mut changed = previous.as_ref().is_none_or(|p| p.focused != focused_view);
        let mut views = Vec::with_capacity(geometry.views.len());
        let selected = frame.tab().map(|tab| tab.selected);
        let mut keep_mode_line = false;
        for place in &geometry.views {
            let view_focused = focused_view == Some(place.view);
            if let Some(snap) = self.retained_view(ed, place, view_focused, styles) {
                views.push(snap);
                keep_mode_line |= selected == Some(place.view);
                continue;
            }
            if let Some(snap) = self.view(
                ed,
                place,
                Look::Window,
                view_focused,
                styles,
                metrics,
                &mut changed,
            ) {
                views.push(snap);
            }
        }
        // Build the hosted prompt before placing floats anchored to its line.
        let card = host.and_then(|host| floats::alone_place(ed.frames.get(id)?, host.float, metrics));
        let prompt = prompt_view.and_then(|view| {
            let place = match (host, &card) {
                (None, _) => prompt_place(view, geometry.echo, list, geometry.fringe, metrics),
                (Some(host), Some(card)) => hosted_place(host, &card.geom, metrics),
                (Some(_), None) => return None,
            };
            self.view(
                ed,
                &place,
                Look::Echo,
                focused_view == Some(view),
                styles,
                metrics,
                &mut changed,
            )
        });
        let float_places = ed
            .frames
            .get(id)
            .map(|frame| floats::places(frame, &views, prompt.as_ref(), metrics))
            .unwrap_or_default();
        let hosted = host.and_then(|host| {
            let (float, _) = float_places.iter().find(|(f, _)| f.view == host.float)?;
            Some(float.z)
        });
        let mut floats = Vec::with_capacity(float_places.len());
        let bar = ed
            .reg
            .faces
            .id(SCROLLBAR_FACE)
            .map_or(StyleId::DEFAULT, publish::style_for);
        for (float, place) in &float_places {
            if let Some(snap) = self.view(ed, place, Look::Prompt, false, styles, metrics, &mut changed) {
                let thumb = crate::view::float::thumb_of(ed, float);
                floats.push(float_snap(float, thumb, place, &snap, bar));
            }
        }
        changed |= previous.as_ref().is_none_or(|p| p.floats != floats);
        let mut mode_line = geometry.mode_line.and_then(|rect| {
            let view = selected?;
            let row = previous
                .as_ref()
                .and_then(|p| p.mode_line.as_ref())
                .filter(|bar| keep_mode_line && bar.view == view)
                .map(|bar| Arc::clone(&bar.row))
                .or_else(|| modeline::frame_row(ed, id, rect.w, metrics))?;
            Some(FrameModeLine {
                view,
                rect,
                row,
                hairline: RectPx { h: 1, ..rect },
                hairline_style: publish::style_of(ed, modeline::HAIRLINE_FACE),
            })
        });
        if modeline::refresh_hover(ed, id, mode_line.as_ref(), geometry.echo, metrics)
            && !keep_mode_line
            && let Some(bar) = &mut mode_line
            && let Some(lit) = modeline::frame_row(ed, id, bar.rect.w, metrics)
        {
            bar.row = lit;
        }
        let frame = &ed.frames[id];
        let message = frame
            .echo
            .message
            .clone()
            .or_else(|| frame.echo.shown().map(|text| Arc::from(text.as_ref())));
        let look = frame.echo.shown_look().cloned();
        // Opening a prompt clears the echo area, so any message is newer and takes
        // the prompt's place. Prompts in cards remain visible.
        let shown_prompt = prompt.clone().filter(|_| message.is_none() || hosted.is_some());
        let messages = within_fringes(
            match (&shown_prompt, hosted) {
                (Some(_), None) => geometry.echo,
                _ => prompt_line(geometry.echo, list, metrics),
            },
            geometry.fringe,
        );
        let echo = match &previous {
            Some(p)
                if p.message == message
                    && p.look == look
                    && p.echo.rect == messages
                    && p.echo.over == hosted
                    && same_view(p.echo.prompt.as_ref(), shown_prompt.as_ref()) =>
            {
                Arc::clone(&p.echo)
            }
            _ => {
                changed = true;
                let rows = match (&shown_prompt, hosted) {
                    (Some(_), None) => Vec::new(),
                    _ => echo::message_rows(
                        message.as_deref(),
                        look.as_ref(),
                        messages,
                        messages.h / u32::from(metrics.cell_h.max(1)),
                        StyleId::DEFAULT,
                        metrics,
                    ),
                };
                Arc::new(EchoSnap {
                    rect: messages,
                    rows,
                    prompt: shown_prompt,
                    over: hosted,
                })
            }
        };
        let minimize = ed.frames.get(id).map_or(0, |f| f.minimize);
        changed |= previous.as_ref().is_none_or(|p| p.minimize != minimize);
        let raise = ed.frames.get(id).map_or(0, |f| f.raise);
        changed |= previous.as_ref().is_none_or(|p| p.raise != raise);
        // Offscreen snapshots must leave the activation token for the UI.
        let activation = match &previous {
            Some(p) => p.activation.clone(),
            None if self.offscreen => None,
            None => crate::server::take_activation_token(ed, id),
        };
        let window = crate::view::frame::window_spec(ed, id);
        let (left, right, top, _) = window.cell_padding(scale, size_px, echo.rect);
        geometry.extend_dividers(left, right, top);
        changed |= previous
            .as_ref()
            .is_none_or(|p| p.geometry != geometry || p.size_px != size_px || p.window != window);
        let vc_bar_width = frame_layout::vc_bar_width(ed, id);
        changed |= previous.as_ref().is_none_or(|p| p.vc_bar_width != vc_bar_width);
        changed |= previous
            .as_ref()
            .is_none_or(|p| !same_bar(p.mode_line.as_ref(), mode_line.as_ref()));
        let ime = ime_request(ed, focus, &views, prompt.as_ref());
        let title = focus_title(ed, focus);
        let clear = background(ed);
        self.frames.insert(
            id,
            FrameMemo {
                geometry: geometry.clone(),
                size_px,
                focused: focused_view,
                message,
                look,
                echo: Arc::clone(&echo),
                floats: floats.clone(),
                minimize,
                raise,
                activation: activation.clone(),
                mode_line: mode_line.clone(),
                window: window.clone(),
                vc_bar_width,
            },
        );
        let snap = FrameSnap {
            id,
            size_px,
            clear,
            title,
            views,
            dividers: geometry.dividers,
            mode_line,
            echo,
            floats,
            ime,
            divider: publish::style_of(ed, DIVIDER_FACE),
            vc_bar_width,
            minimize,
            raise,
            activation,
            window,
            spinner: None,
            metrics_epoch: metrics.epoch,
        };
        (Some(snap), changed)
    }

    /// On resize the renderer clips the retained rows. Leave the layout and signature intact.
    fn retained_view(
        &self,
        ed: &mut Editor,
        place: &ViewPlace,
        focused: bool,
        styles: &ViewStyles,
    ) -> Option<Arc<ViewSnap>> {
        let buffer = ed.views.get(place.view)?.buffer;
        let pending = ed.buffers.get(buffer)?.ext.get::<PendingDisplay>()?;
        if pending.0.strong_count() == 0 {
            // Only a visible replacement can release the old command target.
            if !self.offscreen {
                ed.buffers.get_mut(buffer)?.ext.remove::<PendingDisplay>();
            }
            return None;
        }
        let memo = self.views.get(&place.view)?;
        if memo.sig.buffer != buffer
            || memo.sig.style_epoch != styles.epoch
            || memo.sig.metrics_epoch != styles.metrics_epoch
        {
            return None;
        }
        let mut snap = Arc::clone(&memo.snap);
        if snap.selected != focused || snap.geom.rect != place.geom.rect {
            let view = Arc::make_mut(&mut snap);
            view.geom.rect = place.geom.rect;
            if view.selected != focused
                && let ViewContent::Text(text) = &mut view.content
                && let Some(cursor) = text.cursors.iter_mut().find(|cursor| cursor.primary)
            {
                cursor.shape =
                    view::cursor_shape(ed, buffer, (Look::Window, place.section.is_some()), focused);
            }
            view.selected = focused;
        }
        Some(snap)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the view's place, look and the batch's shared inputs"
    )]
    fn view(
        &mut self,
        ed: &mut Editor,
        place: &ViewPlace,
        look: Look,
        focused: bool,
        styles: &ViewStyles,
        metrics: &MetricsTable,
        changed: &mut bool,
    ) -> Option<Arc<ViewSnap>> {
        let _span = budget::span(SpanId::BuildView);
        let build = Stopwatch::start();
        let panel;
        let shared;
        let grid = if look != Look::Window {
            None
        } else {
            let buffer = ed.views.get(place.view)?.buffer;
            if place.section.is_some() {
                let pct = crate::face::scale::buffer_text_pct(ed, buffer);
                panel = self.panel_grid(pct, metrics, &styles.sizes);
                Some(panel.as_ref())
            } else if let Some(share) = crate::face::scale::share_of(ed, buffer) {
                let pct = crate::face::scale::shared_pct(crate::face::scale::text_pct(ed), share);
                shared = self.grid(metrics, pct);
                shared.as_ref()
            } else {
                styles.text.as_ref()
            }
        };
        let memo = self.views.get(&place.view);
        let built = view::build(ed, place, look, focused, styles, (metrics, grid), memo)?;
        if memo.is_none_or(|m| !Arc::ptr_eq(&m.snap, &built.snap)) {
            *changed = true;
        }
        // Deliver only the newest `view.selection_changed` per view after publication.
        if memo.is_some_and(|m| m.sig.buffer == built.sig.buffer && m.sig.sels != built.sig.sels) {
            ed.queue_event(
                EventKind::ViewSelectionChanged,
                Some(built.sig.buffer),
                vec![Value::Handle(Handle::View(place.view))],
            );
        }
        let busy = build.busy();
        if self.slowest_view.as_ref().is_none_or(|(_, worst)| busy > *worst)
            && let Some(buffer) = ed.buffers.get(built.sig.buffer)
        {
            self.slowest_view = Some((Arc::clone(buffer.name()), busy));
        }
        let snap = Arc::clone(&built.snap);
        self.views.insert(place.view, built);
        Some(snap)
    }
}

fn same_view(a: Option<&Arc<ViewSnap>>, b: Option<&Arc<ViewSnap>>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
        (None, None) => true,
        _ => false,
    }
}

fn prompt_place(
    view: ViewId,
    echo: RectPx,
    list: (u16, u16),
    fringe: u16,
    metrics: &MetricsTable,
) -> ViewPlace {
    let rect = prompt_line(echo, list, metrics);
    ViewPlace {
        view,
        geom: ViewGeom {
            rect,
            fringe_w: [fringe, fringe],
            margin_w: [0, 0],
            gutter_w: 0,
            cell_w: metrics.cell_w.max(1),
            advance: Some(metrics.grid()),
            cell_h: metrics.cell_h,
            text_scale: None,
            scaled_header: false,
        },
        rows: rect.h / u32::from(metrics.cell_h.max(1)),
        cols: metrics.cols_in(within_fringes(rect, fringe).w).max(1),
        right_divider: 0,
        partial_width: None,
        section: None,
    }
}

fn hosted_place(host: PromptHost, card: &ViewGeom, metrics: &MetricsTable) -> ViewPlace {
    let (cell_w, cell_h) = (metrics.cell_w.max(1), metrics.cell_h.max(1));
    let cols = u32::from(host.size.0.max(1))
        .min(metrics.cols_in(card.rect.w))
        .max(1);
    let rows = u32::from(host.size.1.max(1))
        .min(card.rect.h / u32::from(cell_h))
        .max(1);
    ViewPlace {
        view: host.prompt,
        geom: ViewGeom {
            rect: RectPx {
                w: metrics.col_x(cols),
                h: rows * u32::from(cell_h),
                ..card.rect
            },
            fringe_w: [0, 0],
            margin_w: [0, 0],
            gutter_w: 0,
            cell_w,
            advance: Some(metrics.grid()),
            cell_h: metrics.cell_h,
            text_scale: None,
            scaled_header: false,
        },
        rows,
        cols,
        right_divider: 0,
        partial_width: None,
        section: None,
    }
}

pub(crate) fn hosted_cells(
    frame: &crate::view::frame::Frame,
    host: PromptHost,
    metrics: &MetricsTable,
) -> Option<(u32, u32)> {
    let card = floats::alone_place(frame, host.float, metrics)?;
    let place = hosted_place(host, &card.geom, metrics);
    Some((place.cols, place.rows))
}

/// Keep one prompt row even before the echo area grows to fit the list.
fn prompt_line(echo: RectPx, list: (u16, u16), metrics: &MetricsTable) -> RectPx {
    let cell_h = u32::from(metrics.cell_h.max(1));
    let (above, below) = (u32::from(list.0), u32::from(list.1));
    let total = echo.h / cell_h;
    let rows = total.saturating_sub(above + below).max(1);
    let top = above.min(total.saturating_sub(rows));
    RectPx {
        y: echo.y + i32::try_from(top * cell_h).unwrap_or(0),
        h: rows * cell_h,
        ..echo
    }
}

const FLOAT_BORDER_PX: u8 = 1;

/// `floats::places` measures content. `FloatSnap::rect` includes padding and border.
fn float_snap(
    float: &crate::view::float::Float,
    thumb: Option<(u16, u16)>,
    place: &ViewPlace,
    snap: &ViewSnap,
    bar: StyleId,
) -> Arc<FloatSnap> {
    let (rows, images, terminal) = match &snap.content {
        ViewContent::Text(text) => (text.rows.clone(), text.images.clone(), None),
        ViewContent::Terminal(term) => (Vec::new(), Vec::new(), Some(term.clone())),
    };
    let border = float
        .border
        .map(|face| (publish::style_for(face), FLOAT_BORDER_PX));
    let look = float.look;
    let frame_px = border.map_or(0, |(_, width)| u16::from(width));
    let rect = outset(place.geom.rect, frame_px.saturating_add(look.padding_px));
    let shadow = look.shadow.map(|s| FloatShadow {
        style: publish::style_for(s.face),
        blur_px: s.blur_px,
        offset_px: s.offset_px,
    });
    Arc::new(FloatSnap {
        z: float.z,
        rect,
        border,
        rows,
        scrollbar: thumb,
        view: Some(float.view),
        source: match &snap.content {
            ViewContent::Text(text) => Some((text.buffer, text.version)),
            ViewContent::Terminal(_) => None,
        },
        bar: if thumb.is_some() { bar } else { StyleId::DEFAULT },
        radius: look.radius,
        shadow,
        padding_px: look.padding_px,
        fill: look.fill.map_or(StyleId::DEFAULT, publish::style_for),
        pane: float.pane.map(|(side, cells)| {
            let at = match side {
                PaneSide::Right => place.geom.grid().col_x(u32::from(cells)),
                // Match the spacing of the vertical divider.
                PaneSide::Below => {
                    let cell_h = u32::from(place.geom.cell_h);
                    u32::from(cells) * cell_h + cell_h / 2
                }
            };
            (side, at)
        }),
        terminal: terminal.map(|term| (term, (place.geom.cell_w, place.geom.cell_h))),
        images,
    })
}

fn outset(rect: RectPx, by: u16) -> RectPx {
    let (by, twice) = (i32::from(by), 2 * u32::from(by));
    RectPx {
        x: rect.x.saturating_sub(by),
        y: rect.y.saturating_sub(by),
        w: rect.w.saturating_add(twice),
        h: rect.h.saturating_add(twice),
    }
}

fn within_fringes(rect: RectPx, fringe: u16) -> RectPx {
    let fringe_px = u32::from(fringe).min(rect.w / 2);
    RectPx {
        x: rect.x.saturating_add(i32::try_from(fringe_px).unwrap_or(0)),
        w: rect.w - 2 * fringe_px,
        ..rect
    }
}

fn background(ed: &mut Editor) -> Rgba {
    crate::face::realizer(ed)
        .style(StyleId::DEFAULT)
        .and_then(|style| style.bg)
        .unwrap_or(publish::DEFAULT_BG)
}

fn focus_title(ed: &Editor, focus: Option<ViewId>) -> Arc<str> {
    let at = focus.and_then(|view| Some((ed.buffers.get(ed.views.get(view)?.buffer)?, view)));
    let Some((buffer, view)) = at else {
        return Arc::from(ned_platform::PRODUCT_NAME);
    };
    let title = crate::option::opt(ed, crate::view::frame::FRAME_TITLE, buffer.id, view);
    if title.is_empty() {
        return title;
    }
    let title = title.replace("%b", buffer.name());
    let marks = crate::files::marks::icons(ed, buffer, view);
    if marks.contains(&crate::files::marks::FileMark::Modified) {
        Arc::from(format!("{} {title}", ned_display::Icon::DOT.glyph))
    } else {
        Arc::from(title)
    }
}

fn cursor_rect(v: &ViewSnap) -> Option<RectPx> {
    let ViewContent::Text(text) = &v.content else {
        return None;
    };
    let cursor = text.cursors.iter().find(|c| c.primary)?;
    // Match `ned-render`'s `place_view`, including the header, scroll offset and variable row heights.
    let row = usize::try_from(cursor.row).ok()?;
    let header = v.header.as_ref().map_or(0, |h| i32::from(h.height));
    let measured: i32 = text.rows.iter().take(row).map(|r| i32::from(r.height)).sum();
    let missing = i32::try_from(row.saturating_sub(text.rows.len())).ok()?;
    let above = measured + missing.checked_mul(i32::from(v.geom.cell_h))?;
    let h = text.rows.get(row).map_or(v.geom.cell_h, |r| r.height);
    Some(RectPx {
        x: v.geom.rect.x + i32::try_from(v.geom.text_x() + cursor.x).ok()?,
        y: v.geom.rect.y + header + text.top_px + above,
        w: cursor.w,
        h: u32::from(h),
    })
}

/// Request terminal purpose even when IME is disabled. Only the UI knows the
/// program's cursor position and can place the candidate area there.
fn ime_request(
    ed: &Editor,
    focus: Option<ViewId>,
    views: &[Arc<ViewSnap>],
    prompt: Option<&Arc<ViewSnap>>,
) -> ImeRequest {
    let Some(focus) = focus else {
        return ImeRequest::default();
    };
    let snap = views.iter().chain(prompt).find(|v| v.id == focus);
    let terminal = snap.is_some_and(|v| matches!(v.content, ViewContent::Terminal(_)));
    let allowed = ed
        .views
        .get(focus)
        .is_some_and(|v| crate::modal::accepts_ime_at(ed, v, terminal));
    let area = snap.and_then(|v| cursor_rect(v));
    ImeRequest {
        allowed,
        purpose: if terminal {
            ImePurpose::Terminal
        } else {
            ImePurpose::Normal
        },
        area,
        // A text view or prompt shows the preedit sink's composition inline. The UI draws a terminal's.
        style: publish::style_of(ed, crate::decor::preedit::PREEDIT_FACE),
        segment: publish::style_of(ed, crate::decor::preedit::SEGMENT_FACE),
    }
}

/// Builds a row from styled byte ranges, truncating at a whole grapheme within `max_cells`.
/// Later spans take precedence. The base style fills uncovered text and extends to the edge.
pub(crate) fn styled_row(
    kind: RowKind,
    text: &str,
    spans: &[(std::ops::Range<usize>, StyleId)],
    style: StyleId,
    max_cells: u32,
    metrics: &MetricsTable,
) -> DisplayRow {
    let mut parts = RowParts::default();
    parts.push(text, spans, style, (0, max_cells), metrics);
    parts.into_row(kind, style, metrics)
}

#[derive(Default)]
pub(crate) struct RowParts {
    text: String,
    runs: Vec<Run>,
}

impl RowParts {
    /// Spans use byte offsets. Return the number of cells drawn.
    /// Later spans win where they overlap.
    pub(crate) fn push(
        &mut self,
        text: &str,
        spans: &[(std::ops::Range<usize>, StyleId)],
        style: StyleId,
        (col, max_cells): (u32, u32),
        metrics: &MetricsTable,
    ) -> u32 {
        let style_at = |at: usize| {
            spans
                .iter()
                .rev()
                .find(|(range, _)| range.contains(&at))
                .map_or(style, |(_, style)| *style)
        };
        let at = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
        let (base, first) = (self.text.len(), self.runs.len());
        let mut cells = 0_u32;
        let mut end = 0;
        for (i, cluster) in text.grapheme_indices(true) {
            let w = u32::from(cluster_cells(cluster));
            if cells + w > max_cells {
                break;
            }
            let shown = style_at(i);
            let x = col + cells;
            match self.runs[first..].last_mut() {
                Some(run) if run.style == shown => {
                    run.w = metrics.col_x(x + w) - run.x;
                    run.cells = run.cells.saturating_add(u16::try_from(w).unwrap_or(u16::MAX));
                    run.text.1 = at(base + i + cluster.len());
                }
                _ => self.runs.push(Run {
                    x: metrics.col_x(x),
                    w: metrics.span(x, w).1,
                    cells: u16::try_from(w).unwrap_or(u16::MAX),
                    text: (at(base + i), at(base + i + cluster.len())),
                    style: shown,
                    fg: None,
                    bg: None,
                    flags: RunFlags::empty(),
                    marks: StyleId::DEFAULT,
                }),
            }
            cells += w;
            end = i + cluster.len();
        }
        self.text.push_str(&text[..end]);
        cells
    }

    pub(crate) fn push_prose(&mut self, text: &str, style: StyleId, (x, w, cells): (u32, u32, u32)) {
        let at = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
        let base = self.text.len();
        self.text.push_str(text);
        self.runs.push(Run {
            x,
            w,
            cells: u16::try_from(cells).unwrap_or(u16::MAX),
            text: (at(base), at(self.text.len())),
            style,
            fg: None,
            bg: None,
            flags: RunFlags::PROSE,
            marks: StyleId::DEFAULT,
        });
    }

    pub(crate) fn set_prose(&mut self) {
        for run in &mut self.runs {
            run.flags |= RunFlags::PROSE;
        }
    }

    pub(crate) fn into_row(mut self, kind: RowKind, style: StyleId, metrics: &MetricsTable) -> DisplayRow {
        let mut row = DisplayRow::new(kind, metrics.cell_h, metrics.baseline);
        if !self.text.is_empty() {
            for run in &mut self.runs {
                let (start, end) = (run.text.0 as usize, run.text.1 as usize);
                if run.flags.is_empty() && self.text[start..end].is_ascii() {
                    run.flags = RunFlags::ASCII;
                }
            }
            self.runs.sort_by_key(|run| run.x);
            row.text = Box::from(self.text);
            row.runs = self.runs.into_boxed_slice();
        }
        row.extend = Some(style);
        row.sealed()
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    for (name, spec) in frame_faces() {
        if reg.editor().reg.faces.id(name).is_none() {
            reg.face(name, spec);
        }
    }
    Ok(())
}

pub const DIVIDER_FACE: &str = "window-divider";

pub const SCROLLBAR_FACE: &str = "completion-popup-bar";

pub const HEADER_LINE_FACE: &str = "header-line";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct NoCursor;

/// The frame owns the only mode line. Layout and `image::show` must agree on this count.
pub fn mode_line_rows(_ed: &Editor, _view: ViewId) -> u32 {
    0
}

fn same_bar(a: Option<&FrameModeLine>, b: Option<&FrameModeLine>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => {
            a.view == b.view
                && a.rect == b.rect
                && a.hairline_style == b.hairline_style
                && Arc::ptr_eq(&a.row, &b.row)
        }
        (None, None) => true,
        _ => false,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct HeaderAction {
    pub view: ViewId,
    pub buffer: BufferId,
    pub section: crate::view::side::SectionState,
    pub focused: bool,
}

impl HeaderAction {
    pub const COMMAND: &'static str = "window.side_collapse";

    pub(crate) fn of(ed: &Editor, view: ViewId) -> Option<Self> {
        let buffer = ed.views.get(view)?.buffer;
        let section = crate::view::side::side_of(ed, view).and_then(|w| w.section);
        Self::for_window(view, buffer, section, false)
    }

    fn for_window(
        view: ViewId,
        buffer: BufferId,
        section: Option<crate::view::side::SectionState>,
        focused: bool,
    ) -> Option<Self> {
        let section = section.filter(|s| s.kind.title().is_some())?;
        Some(Self {
            view,
            buffer,
            section,
            focused,
        })
    }
}

/// A fixed header above scrolling text. `right` starts after the middle divider.
/// `end` is right-aligned and takes priority when space is short.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct HeaderLine {
    pub left: StyledText,
    pub right: Option<StyledText>,
    pub end: Option<StyledText>,
    /// Use the narrowest comparison window's width so dividers align with the rows.
    pub width: Option<u32>,
    pub face: Option<FaceId>,
    pub rule: Option<FaceId>,
    pub follow_text_scale: bool,
    pub prose: bool,
}

pub(crate) fn cells(text: &str) -> usize {
    // Laying out a menu measures thousands of short ASCII labels.
    if text.bytes().all(|b| matches!(b, b' '..=b'~')) {
        return text.len();
    }
    text.graphemes(true).map(|g| usize::from(cluster_cells(g))).sum()
}

pub(crate) fn cut(text: &str, width: usize) -> String {
    if cells(text) <= width {
        return text.to_owned();
    }
    ellipsized(text, width)
}

pub(crate) fn ellipsized(text: &str, width: usize) -> String {
    let mut out = String::new();
    let mut used = 0;
    for g in text.graphemes(true) {
        let w = usize::from(cluster_cells(g));
        if used + w + 1 > width {
            break;
        }
        used += w;
        out.push_str(g);
    }
    out.push('…');
    out
}

fn push_styled(
    out: &mut String,
    faces: &mut Vec<(Range<u32>, FaceId)>,
    piece: &StyledText,
    limit: usize,
) -> usize {
    if limit == 0 {
        return 0;
    }
    let at = out.len();
    let width = cells(&piece.text);
    let (shown, cells) = if width <= limit {
        (piece.text.len(), width)
    } else {
        let mut cells = 0;
        let mut end = 0;
        for (i, cluster) in piece.text.grapheme_indices(true) {
            let w = usize::from(cluster_cells(cluster));
            if cells + w > limit.saturating_sub(1) {
                break;
            }
            cells += w;
            end = i + cluster.len();
        }
        (end, cells + 1)
    };
    out.push_str(&piece.text[..shown]);
    let offset = |n: u32| u32::try_from(at).unwrap_or(u32::MAX).saturating_add(n);
    let shown = u32::try_from(shown).unwrap_or(u32::MAX);
    faces.extend(
        piece
            .faces
            .iter()
            .filter(|(range, _)| range.start < shown)
            .map(|(range, face)| (offset(range.start)..offset(range.end.min(shown)), *face)),
    );
    if width > limit {
        out.push('…');
    }
    cells
}

impl HeaderLine {
    pub fn layout(&self, indent: u32, cols: u32) -> StyledText {
        let cols = self.width.unwrap_or(cols).min(cols) as usize;
        let mut out = " ".repeat(indent as usize);
        let mut faces = Vec::new();
        let end_width = self.end.as_ref().map(|end| cells(&end.text));
        let room = end_width.map_or(usize::MAX, |w| cols.saturating_sub(w + 1));
        let half = cols.saturating_sub(1) / 2;
        let cells = match &self.right {
            Some(right) if half < room => {
                let left = push_styled(&mut out, &mut faces, &self.left, half);
                out.extend(std::iter::repeat_n(' ', half.saturating_sub(left)));
                let at = u32::try_from(out.len()).unwrap_or(u32::MAX);
                out.push('│');
                if let Some(rule) = self.rule {
                    faces.push((at..at + '│'.len_utf8() as u32, rule));
                }
                let used = half + 1;
                used + push_styled(&mut out, &mut faces, right, room - used)
            }
            _ => push_styled(&mut out, &mut faces, &self.left, room),
        };
        if let (Some(end), Some(width)) = (&self.end, end_width) {
            let gap = cols.saturating_sub(cells + width);
            out.extend(std::iter::repeat_n(' ', gap));
            push_styled(&mut out, &mut faces, end, cols.min(width));
        }
        StyledText {
            text: Arc::from(out),
            faces: Arc::from(faces),
        }
    }
}

fn frame_faces() -> [(&'static str, crate::face::spec::FaceSpec); 3] {
    use crate::face::spec::{ColorRef, FaceSpec};
    [
        (
            HEADER_LINE_FACE,
            FaceSpec {
                fg: Some(ColorRef::Palette(Arc::from("fg"))),
                bg: Some(ColorRef::Palette(Arc::from("bg-alt"))),
                ..FaceSpec::default()
            },
        ),
        (
            DIVIDER_FACE,
            FaceSpec {
                fg: Some(ColorRef::Rgba(Rgba::rgb(0x3e, 0x3b, 0x3c))),
                ..FaceSpec::default()
            },
        ),
        (
            SCROLLBAR_FACE,
            FaceSpec {
                bg: Some(ColorRef::Rgba(Rgba::rgb(0x28, 0x28, 0x28))),
                ..FaceSpec::default()
            },
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(text: &str, max_cells: u32) -> DisplayRow {
        let metrics = MetricsTable::fixed(8, 20, 15);
        styled_row(RowKind::Echo, text, &[], StyleId::DEFAULT, max_cells, &metrics)
    }

    #[test]
    fn a_text_row_measures_and_truncates_whole_clusters() {
        let shown = row("cafe\u{301} \u{1f44d}\u{1f3fd}!", 80);
        assert_eq!(
            shown.runs[0].cells, 8,
            "a decomposed é is one cell, a toned emoji two"
        );
        let cut = row("cafe\u{301}!", 4);
        assert_eq!(&*cut.text, "cafe\u{301}", "the accent stays with its letter");
        assert_eq!(cut.runs[0].cells, 4);
    }
}
