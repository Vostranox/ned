// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Each snapshot frame gets an OS window. Hidden windows still follow frame options
//! even when the compositor sends no draw callbacks.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use ned_base::FrameId;
use ned_display::{
    Backdrop, EchoSnap, FloatSnap, FrameSnap, InputSender, PointerShape, UiMsg, ViewSnap, WindowSpec,
};
use ned_platform::gui::blur::{self, Applied, Blur, Compositor};
use ned_platform::gui::presentation;
use ned_platform::gui::title_bar::{self, TitleBar};
use ned_platform::gui::window::{self, WindowOpts};
use ned_render::WindowTarget;
use winit::dpi::LogicalSize;
use winit::event_loop::ActiveEventLoop;
use winit::monitor::MonitorHandle;
use winit::window::{CursorIcon, Window, WindowId};

use crate::anim::Glides;
use crate::app::UiError;
use crate::fonts::FrameSizes;
use crate::ime::ImeState;
use crate::quick::QuickWindow;
use crate::stall::Held;

/// After this delay the background can show before the first frame, once the backdrop is ready.
pub const REVEAL_WAIT: Duration = Duration::from_millis(500);

/// Compositors usually answer activation within a frame or two, if at all.
pub const RAISE_WAIT: Duration = Duration::from_millis(300);

/// Assume 60 Hz when neither the monitor nor the compositor reports a rate.
const FALLBACK_REFRESH: Duration = Duration::from_micros(16_667);

/// Estimated time to prepare and present a frame before the compositor latches it.
const PACE_LEAD: Duration = Duration::from_millis(2);

/// Allow 2% for winit's whole hertz against the compositor's exact period.
fn same_rate(a: Duration, b: Duration) -> bool {
    a.abs_diff(b) * 50 <= a.max(b)
}

#[derive(Debug, Default)]
pub(crate) struct Recovery {
    pub failures: u32,
    pub surface_failures: u32,
    pub retry_at: Option<Instant>,
    pub input_suspended: bool,
}

/// A lost commit callback must not keep a window or a quick panel hidden.
fn first_commit(
    ready: Result<bool, String>,
    now: Instant,
    veil: Option<Instant>,
    deadline: &mut Option<Instant>,
) -> Result<bool, Option<String>> {
    if matches!(ready, Ok(false)) {
        let until = deadline.get_or_insert_with(|| veil.unwrap_or(now + REVEAL_WAIT));
        if now < *until {
            return Ok(false);
        }
        *deadline = None;
        return Err(None);
    }
    *deadline = None;
    ready.map_err(Some)
}

fn slot_after(last: Instant, refresh: Duration, vblank: Option<(Instant, Duration)>) -> Instant {
    match vblank {
        Some((at, period)) if !period.is_zero() && same_rate(refresh, period) => {
            let lead = period / 2 + PACE_LEAD;
            let point = first_at_or_after(at, period, last + period / 2 + lead);
            point.checked_sub(lead).unwrap_or(last + period)
        }
        _ => last + refresh,
    }
}

/// The first of the points `anchor + k * period` (any whole `k`) at or after `after`.
fn first_at_or_after(anchor: Instant, period: Duration, after: Instant) -> Instant {
    let step = period.as_nanos().max(1);
    let times = |periods: u128| Duration::from_nanos(u64::try_from(periods * step).unwrap_or(u64::MAX));
    if anchor >= after {
        anchor - times((anchor - after).as_nanos() / step)
    } else {
        anchor + times((after - anchor).as_nanos().div_ceil(step))
    }
}

pub(crate) fn opts_for(base: &WindowOpts, spec: &WindowSpec) -> WindowOpts {
    WindowOpts {
        opacity: opacity(spec.opacity),
        backdrop: spec.backdrop,
        blur: spec.blur,
        decorations: spec.decorations,
        maximized: spec.maximized,
        app_id: spec.class.to_string(),
        inner_size: spec
            .size
            .map(|(w, h)| (f64::from(w), f64::from(h)))
            .or(base.inner_size),
        padding: spec.padding,
        // The quick terminal's window shows when it slides in.
        visible: spec.quick.is_none(),
        ..base.clone()
    }
}

fn spec_of(opts: &WindowOpts) -> WindowSpec {
    WindowSpec {
        attachment: 0,
        opacity: (opts.opacity.clamp(0.0, 1.0) * 100.0).round() as u8,
        backdrop: opts.backdrop,
        blur: opts.blur,
        decorations: opts.decorations,
        maximized: opts.maximized,
        class: Arc::from(opts.app_id.as_str()),
        size: opts.inner_size.map(|(w, h)| (w as u32, h as u32)),
        padding: opts.padding,
        balance: false,
        font_size: None,
        pending_content: false,
        quick: None,
    }
}

/// Allow `init.lua` to resize the startup window only before its first frame.
fn size_due(old: &WindowSpec, new: &WindowSpec, opening: bool) -> Option<(u32, u32)> {
    if !opening || new.maximized || new.size == old.size {
        return None;
    }
    new.size
}

fn opacity(percent: u8) -> f32 {
    f32::from(percent.min(100)) / 100.0
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct DrawInputs {
    /// The style table's epoch: the styles of one epoch never change.
    pub styles: u64,
    /// The font book's generation: fallback faces that arrive later draw glyphs that were blank.
    pub fonts: u64,
    pub scale: u32,
    /// The font size the text is drawn at (a frame's own `font.size`), as bits; 0 the book's.
    pub font_size: u32,
    pub size: (u32, u32),
}

/// Compare shared snapshot parts by identity. Weak references prevent address reuse
/// without keeping the contents alive. Hash UI overlays by value because each draw
/// builds them anew.
#[derive(Debug, Default)]
pub(crate) struct Drawn {
    hash: Option<u64>,
    views: Vec<Weak<ViewSnap>>,
    echo: Weak<EchoSnap>,
    floats: Vec<Weak<FloatSnap>>,
}

impl Drawn {
    pub fn matches(
        &self,
        frame: Option<&FrameSnap>,
        overlays: &[Arc<FloatSnap>],
        inputs: DrawInputs,
    ) -> bool {
        self.hash == Some(value_hash(frame, overlays, inputs))
            && frame.is_none_or(|frame| {
                same(&self.views, &frame.views)
                    && self.echo.as_ptr() == Arc::as_ptr(&frame.echo)
                    && same(&self.floats, &frame.floats)
            })
    }

    pub fn record(&mut self, frame: Option<&FrameSnap>, overlays: &[Arc<FloatSnap>], inputs: DrawInputs) {
        self.hash = Some(value_hash(frame, overlays, inputs));
        self.views.clear();
        self.floats.clear();
        self.echo = Weak::new();
        if let Some(frame) = frame {
            self.views.extend(frame.views.iter().map(Arc::downgrade));
            self.echo = Arc::downgrade(&frame.echo);
            self.floats.extend(frame.floats.iter().map(Arc::downgrade));
        }
    }
}

fn same<T>(drawn: &[Weak<T>], now: &[Arc<T>]) -> bool {
    drawn.len() == now.len() && drawn.iter().zip(now).all(|(d, n)| d.as_ptr() == Arc::as_ptr(n))
}

fn value_hash(frame: Option<&FrameSnap>, overlays: &[Arc<FloatSnap>], inputs: DrawInputs) -> u64 {
    let mut h = DefaultHasher::new();
    inputs.hash(&mut h);
    frame
        .map(|f| (f.size_px, f.clear, &f.dividers, f.vc_bar_width, f.spinner))
        .hash(&mut h);
    frame
        .and_then(|f| f.mode_line.as_ref())
        .map(|bar| (bar.view, bar.rect, bar.row.hash))
        .hash(&mut h);
    overlays.len().hash(&mut h);
    for float in overlays {
        (
            float.z,
            float.rect,
            float.border,
            float.scrollbar,
            float.view,
            float.bar,
        )
            .hash(&mut h);
        (
            float.radius,
            float.shadow,
            float.padding_px,
            float.pane,
            &float.images,
        )
            .hash(&mut h);
        for row in &float.rows {
            row.hash.hash(&mut h);
        }
    }
    h.finish()
}

pub(crate) struct UiWindow {
    pub window: Arc<Window>,
    pub target: Option<WindowTarget>,
    pub frame: Option<FrameId>,
    /// The inner size in physical pixels.
    pub size: (u32, u32),
    pub scale: f64,
    pub occluded: bool,
    /// The last visibility sent to the core, including minimisation and zero-sized windows.
    reported_hidden: bool,
    pub opacity: f32,
    pub title: String,
    pub ime: ImeState,
    pub recovery: Recovery,
    /// Pace background frames ourselves when Mailbox or tearing allows immediate presents.
    pub pace_at: Option<Instant>,
    pub slot: Option<Instant>,
    /// Draw geometry changes immediately. Windows runs no winit timers during a modal resize,
    /// so waiting for a slot can stall until the next mouse message.
    pub reshaped: bool,
    /// The last native resize in this event-loop turn.
    pub pending_resize: Option<UiMsg>,
    pub refresh: Duration,
    pub held: Held,
    pub drawn: Drawn,
    /// First successful presentation of the current rescue overlay in this window.
    pub rescue_since: Option<Instant>,
    /// The last draw had pictures waiting for a free upload worker.
    pub images_queued: bool,
    /// Redraw even an unchanged snapshot when the surface, glyphs or terminal rows change.
    pub stale: bool,
    pub cursor: CursorIcon,
    /// Hold the resize cursor because a divider moves in whole cells during a drag.
    pub resizing: bool,
    pub glides: Glides,
    /// The feed's snapshot count when the pointer's shape was last found over this window's frame.
    pub shaped_at: u64,
    pub minimized: u32,
    pub raised: u32,
    pub raise_wait: Option<Instant>,
    pub spec: WindowSpec,
    pub sizes: FrameSizes,
    /// The core heard that the window shows its frame (`UiMsg::UiReady`).
    pub ready: bool,
    pub blur: Blur,
    compositor: Option<Box<dyn Compositor>>,
    pub backdrop_deadline: Option<Instant>,
    title_bar: Option<TitleBar>,
    pub quick: QuickWindow,
    /// The monitor it was on when last asked ([`UiWindow::monitor_changed`]); `None` before.
    monitor: Option<Option<MonitorHandle>>,
    /// Deadline for revealing a window still waiting for its first frame.
    pub veil: Option<Instant>,
    #[cfg(feature = "test-hooks")]
    pub remaximized: u32,
    #[cfg(feature = "test-hooks")]
    pub first_drawn: Option<(u64, f32)>,
}

impl UiWindow {
    /// On Windows, hide the unpainted window at its final size to avoid a white flash.
    pub fn create(
        event_loop: &ActiveEventLoop,
        opts: &WindowOpts,
        background: (u8, u8, u8),
        sender: &InputSender,
    ) -> Result<UiWindow, UiError> {
        let window = event_loop
            .create_window(window::window_attributes(opts))
            .map_err(|e| UiError::Window(e.to_string()))?;
        let veil = window::prepare(&window, opts, background).then(|| Instant::now() + REVEAL_WAIT);
        // On macOS only a visible window turns a server into a regular application.
        // The quick terminal must show without activating ned.
        if opts.visible {
            ned_platform::gui::lifecycle::window_opened();
        }
        let size = window.inner_size();
        let mut made = UiWindow {
            scale: window.scale_factor(),
            window: Arc::new(window),
            target: None,
            frame: None,
            size: (size.width, size.height),
            occluded: false,
            reported_hidden: false,
            opacity: opts.opacity,
            title: opts.title.clone(),
            ime: ImeState::new(),
            recovery: Recovery::default(),
            pace_at: None,
            slot: None,
            reshaped: true,
            pending_resize: None,
            refresh: FALLBACK_REFRESH,
            held: Held::default(),
            drawn: Drawn::default(),
            rescue_since: None,
            images_queued: false,
            stale: true,
            cursor: CursorIcon::Default,
            resizing: false,
            glides: Glides::default(),
            shaped_at: 0,
            minimized: 0,
            raised: 0,
            raise_wait: None,
            spec: spec_of(opts),
            sizes: FrameSizes::default(),
            ready: false,
            blur: Blur::default(),
            compositor: None,
            backdrop_deadline: None,
            title_bar: None,
            quick: QuickWindow::default(),
            monitor: None,
            veil,
            #[cfg(feature = "test-hooks")]
            remaximized: 0,
            #[cfg(feature = "test-hooks")]
            first_drawn: None,
        };
        made.follow_title_bar(background, true);
        made.follow_blur(sender);
        made.follow_refresh();
        Ok(made)
    }

    fn reveal(&mut self) {
        if self.veil.take().is_some() {
            ned_platform::gui::window::reveal(&self.window);
        }
    }

    pub fn reveal_due(&mut self, now: Instant) {
        if self.veil.is_some_and(|at| now >= at)
            || (self.veil.is_some() && self.target.as_ref().is_some_and(|target| target.presents() > 0))
        {
            self.reveal();
        }
    }

    pub fn monitor_changed(&mut self) -> bool {
        let monitor = self.window.current_monitor();
        let changed = self.monitor.as_ref() != Some(&monitor);
        self.monitor = Some(monitor);
        changed
    }

    /// Querying winit per frame would call `EnumDisplaySettingsExW` each time on Windows.
    /// The compositor's more precise rate can belong to a different monitor.
    pub fn follow_refresh(&mut self) {
        let monitor = self
            .monitor_rate()
            .map(|mhz| Duration::from_nanos(1_000_000_000_000 / u64::from(mhz)));
        let composed = presentation::desktop_refresh();
        self.refresh = match (composed, monitor) {
            (Some(composed), Some(monitor)) if !same_rate(composed, monitor) => monitor,
            (composed, monitor) => composed.or(monitor).unwrap_or(FALLBACK_REFRESH),
        };
    }

    /// The nominal rate reported for the window's current monitor, in millihertz.
    pub(crate) fn monitor_rate(&self) -> Option<u32> {
        self.window
            .current_monitor()
            .as_ref()
            .and_then(MonitorHandle::refresh_rate_millihertz)
            .filter(|mhz| *mhz > 0)
    }

    /// Pace from the previous slot so draw time cannot accumulate. On Windows, lead vblank
    /// by half a refresh plus `PACE_LEAD` to stay clear of the compositor's latch.
    pub fn next_slot(&self, vblank: Option<(Instant, Duration)>) -> Option<Instant> {
        Some(slot_after(self.slot?, self.refresh, vblank))
    }

    pub fn take_slot(&mut self, due: Instant, now: Instant) {
        let late = now.saturating_duration_since(due) >= self.refresh;
        self.slot = Some(if late { now } else { due });
    }

    pub fn id(&self) -> WindowId {
        self.window.id()
    }

    pub fn accepts_input(&self) -> bool {
        !self.spec.pending_content && self.quick.accepts_input(self.spec.quick)
    }

    pub fn drawable(&self) -> bool {
        !self.occluded && self.size.0 > 0 && self.size.1 > 0
    }

    /// Some window managers signal minimisation only by a resize or a focus change.
    pub fn report_visibility(&mut self, sender: &InputSender) {
        let Some(frame) = self.frame else { return };
        let occluded = !self.drawable() || self.window.is_minimized() == Some(true);
        if self.reported_hidden != occluded {
            self.reported_hidden = occluded;
            sender.send(UiMsg::Lifecycle(ned_display::LifecycleEvent::Occluded {
                frame,
                occluded,
            }));
        }
    }

    pub fn can_draw(&self) -> bool {
        self.drawable() && self.target.is_some()
    }

    pub(crate) fn invalidate(&mut self) {
        self.stale = true;
        self.reshaped = true;
        self.window.request_redraw();
    }

    pub fn resize_msg(&self) -> Option<UiMsg> {
        Some(resize_msg(self.frame?, self.cells_size(), self.scale))
    }

    pub fn padding_px(&self) -> (u32, u32) {
        self.spec.padding_px(self.scale)
    }

    pub fn origin(&self, frame: Option<&FrameSnap>) -> (u32, u32) {
        frame.map_or_else(|| self.padding_px(), |f| f.origin(self.scale))
    }

    pub fn cells_size(&self) -> (u32, u32) {
        let (x, y) = self.padding_px();
        (
            self.size.0.saturating_sub(2 * x).max(1),
            self.size.1.saturating_sub(2 * y).max(1),
        )
    }

    pub fn set_title(&mut self, title: &str) {
        if self.title != title {
            title.clone_into(&mut self.title);
            self.window.set_title(title);
        }
    }

    pub fn set_pointer(&mut self, shape: PointerShape) {
        let cursor = cursor_icon(shape);
        if cursor != self.cursor && !self.resizing {
            self.cursor = cursor;
            self.window.set_cursor(cursor);
        }
    }

    pub fn left_button(&mut self, pressed: bool) {
        self.resizing = pressed && is_resize(self.cursor);
    }

    pub fn follow_minimize(&mut self, count: u32) {
        if count_grew(self.minimized, count) {
            self.window.set_minimized(true);
        }
        self.minimized = count;
    }

    /// Wayland clients cannot take focus, so they ask for attention immediately.
    /// The core changes focus only after the window reports it.
    pub fn follow_raise(&mut self, count: u32, now: Instant) {
        if count_grew(self.raised, count) {
            let asked_focus = window::raise(&self.window);
            self.raise_wait = raise_wait(asked_focus, now);
        }
        self.raised = count;
    }

    pub fn focus_changed(&mut self, focused: bool) {
        if focused {
            self.raise_wait = None;
        } else {
            self.resizing = false;
        }
    }

    pub fn raise_due(&mut self, now: Instant) {
        if self.raise_wait.is_some_and(|at| at <= now) {
            self.raise_wait = None;
            window::ask_attention(&self.window);
        }
    }

    /// The window keeps its original class. Decoration changes must preserve maximization.
    pub fn follow(&mut self, spec: &WindowSpec, opening: bool) -> Followed {
        if *spec == self.spec {
            return Followed::default();
        }
        let old = std::mem::replace(&mut self.spec, spec.clone());
        if spec.quick.is_some_and(|q| !q.shown) {
            self.ime.discard();
        }
        let decorations = spec.decorations != old.decorations;
        if decorations && window::set_decorations(&*self.window, spec.decorations) == Some(true) {
            #[cfg(feature = "test-hooks")]
            {
                self.remaximized += 1;
            }
        }
        if spec.maximized != old.maximized {
            self.window.set_maximized(spec.maximized);
        }
        let size = size_due(&old, spec, opening)
            .and_then(|(w, h)| self.window.request_inner_size(LogicalSize::new(w, h)))
            .map(|size| (size.width, size.height))
            .filter(|&size| size != self.size);
        // A zoomed macOS window can gain or lose a title bar without a resize event.
        let size = size.or_else(|| {
            decorations
                .then(|| self.window.inner_size())
                .map(|now| (now.width, now.height))
                .filter(|&now| now != self.size)
        });
        let resized = spec.padding != old.padding;
        let moved = spec.balance != old.balance;
        let opacity = opacity(spec.opacity);
        let opacity_changed = opacity != self.opacity;
        let surface = opacity_changed
            && !self
                .target
                .as_mut()
                .is_some_and(|target| target.update_translucent_opacity(opacity));
        if (opacity < 1.0) != (self.opacity < 1.0) {
            self.window.set_transparent(opacity < 1.0);
        }
        self.opacity = opacity;
        self.stale |= opacity_changed || resized || moved;
        Followed {
            surface,
            resized,
            size,
            renew: true,
            font: spec.font_size != old.font_size,
        }
    }

    pub(crate) fn follow_title_bar(&mut self, clear: (u8, u8, u8), renew: bool) -> bool {
        let bar = TitleBar {
            background: clear,
            alpha: self.opacity,
        };
        if renew || self.title_bar != Some(bar) {
            title_bar::apply(&self.window, &bar);
            self.title_bar = Some(bar);
            return true;
        }
        false
    }

    pub(crate) fn renew_title_bar(&mut self) {
        if let Some(bar) = self.title_bar {
            title_bar::apply(&self.window, &bar);
        }
    }

    pub(crate) fn backdrop_ready(&mut self, sender: &InputSender, now: Instant) -> bool {
        let Some(native) = &mut self.compositor else {
            return true;
        };
        match first_commit(native.ready(), now, self.veil, &mut self.backdrop_deadline) {
            Ok(ready) => ready,
            Err(error) => {
                self.blur.commit_failed(&mut **native);
                if let Some(error) = error {
                    sender.send(UiMsg::Note(error.into()));
                } else {
                    tracing::warn!(target: "ned_ui", "window backdrop commit timed out");
                }
                true
            }
        }
    }

    /// Drops native references to a swapchain before wgpu replaces it.
    pub(crate) fn take_target(&mut self) -> Option<WindowTarget> {
        if blur::USES_SWAPCHAIN
            && let Some(mut compositor) = self.compositor.take()
        {
            self.blur.release(&mut *compositor);
            self.blur = Blur::default();
        }
        self.backdrop_deadline = None;
        self.target.take()
    }

    /// Installs the configured surface before a hidden panel can start its slide.
    pub(crate) fn install_target(&mut self, target: WindowTarget, sender: &InputSender) {
        debug_assert!(self.target.is_none());
        self.target = Some(target);
        self.bind_backdrop_surface(sender);
        self.follow_blur(sender);
    }

    fn bind_backdrop_surface(&mut self, sender: &InputSender) {
        if blur::USES_SWAPCHAIN
            && let (Some(compositor), Some(target)) = (&mut self.compositor, &self.target)
            && let Err(error) = compositor.bind_surface(target.native_surface().as_deref())
        {
            sender.send(UiMsg::Note(error.into()));
        }
    }

    /// AppKit can replace the frame view on resize.
    pub(crate) fn follow_blur(&mut self, sender: &InputSender) {
        use std::sync::Once;
        static GLASS_FALLBACK: Once = Once::new();
        static RADIUS_FALLBACK: Once = Once::new();

        let mode = self.spec.backdrop;
        let wanted = mode != Backdrop::None && self.spec.opacity < 100;
        if wanted && mode == Backdrop::Glass && !blur::glass_offered() {
            GLASS_FALLBACK.call_once(|| {
                sender.send(UiMsg::Note(
                    "frame.backdrop: system glass is unavailable, using blur".into(),
                ))
            });
        }
        if self.compositor.is_none()
            && (!wanted || (self.spec.blur.pixels() == 0.0 && !blur::glass_offered()))
        {
            return;
        }
        if self.compositor.is_none() {
            self.compositor = Some(blur::compositor_of(&self.window));
            self.bind_backdrop_surface(sender);
        }
        let Some(compositor) = self.compositor.as_mut() else {
            return;
        };
        let material = blur::Material {
            radius: self.spec.blur.pixels() * self.scale as f32,
            tint: self.title_bar.map_or((0, 0, 0), |bar| bar.background),
            opacity: self.spec.opacity,
        };
        match self.blur.follow(&mut **compositor, mode, material) {
            Applied::Unsupported(why) => sender.send(UiMsg::Note(why.into())),
            Applied::Failed(why) => sender.send(UiMsg::Note(format!("frame.backdrop: {why}").into())),
            Applied::Asked(blur::Protocol::VisualEffect) => RADIUS_FALLBACK.call_once(|| {
                sender.send(UiMsg::Note(
                    "frame.blur: window server radius unavailable, using the fixed AppKit material".into(),
                ))
            }),
            _ => {}
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Followed {
    pub surface: bool,
    pub resized: bool,
    /// Immediate physical size. Deferred changes arrive via `WindowEvent::Resized`.
    pub size: Option<(u32, u32)>,
    /// On macOS a decoration change can replace the frame view, losing the tint and title bar inset.
    pub renew: bool,
    pub font: bool,
}

impl Drop for UiWindow {
    /// Withdraws its blur request while its surface still exists.
    fn drop(&mut self) {
        if let Some(compositor) = &mut self.compositor {
            self.blur.release(&mut **compositor);
        }
    }
}

fn cursor_icon(shape: PointerShape) -> CursorIcon {
    match shape {
        PointerShape::Arrow => CursorIcon::Default,
        PointerShape::Text => CursorIcon::Text,
        PointerShape::Hand => CursorIcon::Pointer,
        PointerShape::ColResize => CursorIcon::ColResize,
        PointerShape::RowResize => CursorIcon::RowResize,
    }
}

fn is_resize(cursor: CursorIcon) -> bool {
    matches!(cursor, CursorIcon::ColResize | CursorIcon::RowResize)
}

/// Only increments are requests. The window manager can restore or lower windows independently.
fn count_grew(seen: u32, now: u32) -> bool {
    now > seen
}

fn raise_wait(asked_focus: bool, now: Instant) -> Option<Instant> {
    asked_focus.then(|| now + RAISE_WAIT)
}

fn resize_msg(frame: FrameId, size: (u32, u32), scale: f64) -> UiMsg {
    UiMsg::Resize {
        frame,
        size_px: size,
        scale: scale as f32,
    }
}

/// Rescue must be able to draw over the last layout even if the core cannot resize it.
pub(crate) fn layout_ready(
    reshaped: bool,
    frame: Option<FrameId>,
    cells: (u32, u32),
    laid_out: Option<(u32, u32)>,
    rescue: bool,
) -> bool {
    !reshaped || frame.is_none() || laid_out == Some(cells) || (rescue && laid_out.is_some())
}

#[derive(Default)]
pub(crate) struct Windows {
    list: Vec<UiWindow>,
}

impl Windows {
    pub fn get(&self, id: WindowId) -> Option<&UiWindow> {
        self.list.iter().find(|w| w.id() == id)
    }

    pub fn get_mut(&mut self, id: WindowId) -> Option<&mut UiWindow> {
        self.list.iter_mut().find(|w| w.id() == id)
    }

    pub fn first(&self) -> Option<&UiWindow> {
        self.list.first()
    }

    pub fn first_mut(&mut self) -> Option<&mut UiWindow> {
        self.list.first_mut()
    }

    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    pub fn iter(&self) -> std::slice::Iter<'_, UiWindow> {
        self.list.iter()
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = &mut UiWindow> {
        self.list.iter_mut()
    }

    pub fn push(&mut self, window: UiWindow) {
        self.list.push(window);
    }

    pub fn remove(&mut self, id: WindowId) -> Option<UiWindow> {
        let index = self.list.iter().position(|w| w.id() == id)?;
        Some(self.list.remove(index))
    }

    pub fn drain(&mut self) -> impl Iterator<Item = UiWindow> {
        std::mem::take(&mut self.list).into_iter().rev()
    }

    pub fn plan(&self, frames: &[FrameId], shape: Frames) -> Plan {
        let bound: Vec<(WindowId, Option<FrameId>)> = self.list.iter().map(|w| (w.id(), w.frame)).collect();
        plan(&bound, frames, shape)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Plan {
    pub bind: Option<(WindowId, FrameId)>,
    pub open: Vec<FrameId>,
    pub close: Vec<WindowId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Frames {
    /// The core's frames, while the startup window is still to come: it takes the first of them.
    StartupPending,
    Shown,
    Windowless,
}

/// An empty frame list (the core's first publish or its exit) leaves the windows alone unless the
/// snapshot is windowless. A windowless snapshot closes every window, the startup window too.
pub(crate) fn plan(windows: &[(WindowId, Option<FrameId>)], frames: &[FrameId], shape: Frames) -> Plan {
    let mut plan = Plan::default();
    if shape == Frames::Windowless {
        plan.close = windows.iter().map(|(id, _)| *id).collect();
        return plan;
    }
    if frames.is_empty() {
        return plan;
    }
    let shown = |f: &FrameId| windows.iter().any(|(_, bound)| bound.as_ref() == Some(f));
    let mut free: Vec<FrameId> = frames.iter().copied().filter(|f| !shown(f)).collect();
    if let Some((id, _)) = windows.iter().find(|(_, bound)| bound.is_none())
        && !free.is_empty()
    {
        plan.bind = Some((*id, free.remove(0)));
    }
    if !(windows.is_empty() && shape == Frames::StartupPending) {
        plan.open = free;
    }
    plan.close = windows
        .iter()
        .filter(|(_, bound)| bound.is_some_and(|f| !frames.contains(&f)))
        .map(|(id, _)| *id)
        .collect();
    plan
}

#[cfg(test)]
mod tests {
    #[test]
    fn rescue_can_present_the_last_layout_while_resize_waits_for_the_core() {
        let ready = |size, rescue| layout_ready(true, Some(frame_id(1)), (960, 600), size, rescue);
        assert!(!ready(Some((800, 600)), false));
        assert!(ready(Some((800, 600)), true));
        assert!(!ready(None, true));
    }

    #[test]
    fn a_missing_first_commit_expires_by_the_reveal_deadline() {
        let now = Instant::now();
        for veil in [Some(now + super::REVEAL_WAIT / 2), None] {
            let mut deadline = None;
            assert_eq!(
                super::first_commit(Ok(false), now, veil, &mut deadline),
                Ok(false)
            );
            let due = deadline.unwrap();
            assert_eq!(due, veil.unwrap_or(now + super::REVEAL_WAIT));
            assert!(super::first_commit(Ok(false), due, veil, &mut deadline).is_err());
            assert_eq!(deadline, None);
        }
    }

    #[test]
    fn paced_slots_keep_the_cadence_and_the_vblank() {
        use super::{PACE_LEAD, first_at_or_after, same_rate, slot_after};
        let ms = Duration::from_millis;
        let t0 = Instant::now() + ms(1_000);
        assert_eq!(first_at_or_after(t0, ms(4), t0 + ms(9)), t0 + ms(12));
        assert_eq!(first_at_or_after(t0 + ms(40), ms(4), t0 + ms(9)), t0 + ms(12));
        assert_eq!(first_at_or_after(t0, ms(4), t0 + ms(8)), t0 + ms(8), "on a point");
        assert!(same_rate(
            Duration::from_nanos(16_683_350),
            Duration::from_nanos(16_949_152)
        ));
        assert!(!same_rate(ms(4), Duration::from_nanos(16_666_667)));
        assert_eq!(slot_after(t0, ms(4), None), t0 + ms(4));
        assert_eq!(slot_after(t0, ms(4), Some((t0, ms(16)))), t0 + ms(4));
        let period = ms(8);
        let lead = period / 2 + PACE_LEAD;
        let vblank = t0 + ms(100);
        let slot = slot_after(t0, period, Some((vblank, period)));
        assert!(
            slot >= t0 + period / 2 && slot < t0 + period / 2 + period,
            "{:?}",
            slot - t0
        );
        assert_eq!(
            ((slot + lead) - t0).as_nanos() % period.as_nanos(),
            (ms(100).as_nanos()) % period.as_nanos()
        );
        assert_eq!(slot_after(slot, period, Some((vblank, period))), slot + period);
    }

    use super::*;
    use crate::test_support::frame_id;

    fn window_id(n: u64) -> WindowId {
        WindowId::from(n)
    }

    #[test]
    fn a_windowless_snapshot_closes_every_window_and_later_frames_open_their_own() {
        let (a, b) = (frame_id(1), frame_id(2));
        let none: [FrameId; 0] = [];
        assert_eq!(
            plan(
                &[(window_id(1), Some(a)), (window_id(2), None)],
                &none,
                Frames::Windowless
            ),
            Plan {
                bind: None,
                open: vec![],
                close: vec![window_id(1), window_id(2)],
            },
            "the parked frame's window and a startup window still waiting"
        );
        assert_eq!(
            plan(&[], &[a, b], Frames::Shown),
            Plan {
                bind: None,
                open: vec![a, b],
                close: vec![],
            },
            "no startup window to wait for: `ned -c` opens one at once"
        );
        assert_eq!(
            plan(&[(window_id(1), Some(a))], &none, Frames::Shown),
            Plan::default(),
            "a snapshot without frames that is not windowless closes nothing"
        );
    }
}
