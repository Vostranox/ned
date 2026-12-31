// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! One renderer serves all windows. Replacing the device invalidates every surface.

use std::sync::Arc;
use std::time::{Duration, Instant};

use ned_base::FrameId;
use ned_base::budget::{self, SpanId};
use ned_base::reaper::defer_drop;
use ned_display::{
    BufferIndex, FloatSnap, FrameSnap, ImeRequest, MetricsTable, PointSize, RectPx, Snapshot, TermHandle,
    TextRendering, UiMsg, ViewContent, hit_test, pointer_shape,
};
use ned_platform::gui::clipboard::ClipboardSource;
use ned_platform::gui::display::{self, AdapterId};
use ned_platform::gui::presentation;
use ned_platform::gui::window::WindowOpts;
use ned_render::{Gpu, GpuError, Presented, Renderer, TargetFormat, WindowTarget};
use winit::event_loop::ActiveEventLoop;
use winit::window::{UserAttentionType, WindowId};

use super::{App, FirstWindow, RETRIES, UiError, retry_delay, shown_frame, suspend_input};
use crate::clipboard::ClipService;
use crate::fonts::frame_metrics;
use crate::stall::{DrawWatch, Gate};
use crate::startup::{EarlyConfig, Workers};
use crate::terminals::{Wake, term_key};
use crate::window::{self, DrawInputs, UiWindow};
use crate::{ime, overlay};

impl window::Recovery {
    fn retired() -> Self {
        Self {
            input_suspended: true,
            ..Default::default()
        }
    }

    fn needs_device(&self) -> bool {
        self.surface_failures >= RETRIES
    }

    fn presented(&mut self, result: Presented) {
        self.surface_failures = match result {
            Presented::Lost | Presented::Reconfigured => self.surface_failures.saturating_add(1),
            Presented::Shown | Presented::Skipped => 0,
        };
        self.input_suspended = self.needs_device()
            || suspend_input(self.input_suspended, result, self.failures.saturating_add(1));
    }

    fn retry_surface(&mut self, now: Instant, sender: &ned_display::InputSender, reason: &str) {
        if self.failures == 0 {
            sender.send(UiMsg::Note(
                format!("Window input paused while recovering the surface: {reason}").into(),
            ));
        }
        self.missing_surface(now);
    }

    fn missing_surface(&mut self, now: Instant) {
        self.input_suspended = true;
        self.schedule_retry(now, Duration::from_secs(1));
    }

    /// Redraws from other windows or snapshots must respect the retry delay.
    fn attach_due(&self, now: Instant) -> bool {
        self.input_suspended && self.retry_at.is_none_or(|at| at <= now)
    }

    fn schedule_retry(&mut self, now: Instant, delay: Duration) {
        self.failures = self.failures.saturating_add(1);
        let delay = if self.failures > RETRIES {
            Duration::from_secs(1)
        } else {
            delay
        };
        self.retry_at = (!delay.is_zero()).then(|| now + delay);
    }

    fn retry_presentation(&mut self, now: Instant, delay: Duration, sender: &ned_display::InputSender) {
        self.schedule_retry(now, delay);
        if self.failures == RETRIES + 1 {
            sender.send(UiMsg::Note(
                "Window presentation stalled. Input will resume when the window redraws.".into(),
            ));
        }
    }
}

/// Renderer creation fails for the whole device, even if the window used to
/// choose its format closes before the next attempt.
fn needs_renderer<'a>(failed: bool, mut windows: impl Iterator<Item = &'a window::Recovery>) -> bool {
    windows.any(|window| failed || window.needs_device())
}

impl App {
    /// Start the clipboard before focus arrives so smithay-clipboard sees the Wayland focus event.
    pub(super) fn create_first_window(&mut self, event_loop: &ActiveEventLoop) {
        if self.first_window != FirstWindow::Pending || !self.resumed {
            return;
        }
        let Some(config) = self.startup.config() else {
            return;
        };
        let background = (config.background.r, config.background.g, config.background.b);
        match UiWindow::create(event_loop, &config.window, background, &self.sender) {
            Ok(window) => self.windows.push(window),
            Err(err) => return self.fail(event_loop, err),
        }
        self.first_window = FirstWindow::Created;
        self.start_clipboard(event_loop);
        self.follow_frames(event_loop);
        self.finish_setup(event_loop);
    }

    pub(super) fn start_clipboard(&mut self, event_loop: &ActiveEventLoop) {
        if self.clipboard.is_some() {
            return;
        }
        let source = ClipboardSource::new(event_loop.owned_display_handle());
        match ClipService::start(move || source.open()) {
            Ok((service, client)) => {
                self.clipboard = Some(service);
                self.send(UiMsg::Clipboard(client));
            }
            Err(err) => tracing::warn!(target: "ned_ui", %err, "no clipboard: ned-clip did not start"),
        }
    }

    pub(super) fn finish_setup(&mut self, event_loop: &ActiveEventLoop) {
        if self.renderer.is_none() && !self.create_renderer(event_loop) {
            return;
        }
        self.renderer_failed = false;
        let ids: Vec<WindowId> = self.windows.iter().map(UiWindow::id).collect();
        for id in ids {
            self.attach_surface(event_loop, id);
            self.announce(id);
        }
    }

    /// The requested backend can change while the worker creates the device.
    pub(super) fn gpu_made(&mut self, event_loop: &ActiveEventLoop, gpu: Gpu) {
        if gpu.backend() != self.backend {
            drop(gpu);
            return match self.gpu {
                Some(_) => self.remake_gpu(event_loop),
                None => self.start_gpu(event_loop),
            };
        }
        if (self.gpu.is_some() && !self.device_failed()) || gpu.refused().is_some() {
            tracing::info!(target: "ned_ui", backend = gpu.backend().name(), adapter = %gpu.adapter(), "the windows draw on a new device");
            self.send(UiMsg::GpuChanged {
                backend: gpu.backend(),
                adapter: Arc::from(gpu.adapter().to_string()),
                refused: gpu.refused().map(Arc::from),
            });
        }
        #[cfg(feature = "test-hooks")]
        {
            self.devices += 1;
        }
        self.gpu_retry_at = None;
        match self.gpu.replace(gpu) {
            Some(old) => self.replace_gpu(event_loop, old),
            None => self.finish_setup(event_loop),
        }
    }

    /// On macOS a dropped surface leaves its layer and last image behind.
    /// Remove old layers before creating the new surfaces.
    fn replace_gpu(&mut self, event_loop: &ActiveEventLoop, old: Gpu) {
        for window in self.windows.iter_mut() {
            self.stats.retire(u64::from(window.id()));
            window.recovery = window::Recovery::retired();
            drop(window.take_target());
        }
        if let Some(renderer) = self.renderer.take() {
            self.fonts = Some(renderer.into_fonts());
        }
        self.format = None;
        drop(old);
        for window in self.windows.iter() {
            ned_platform::gui::layers::drop_surfaces(&window.window);
        }
        self.finish_setup(event_loop);
    }

    pub(super) fn gpu_kept(&mut self, err: &GpuError) {
        let Some(gpu) = &self.gpu else {
            return;
        };
        tracing::warn!(target: "ned_ui", %err, adapter = %gpu.adapter(), "no new device; the windows keep theirs");
        if self.device_failed() {
            self.gpu_retry_at = Some(Instant::now() + Duration::from_secs(1));
            return;
        }
        let asked = std::mem::replace(&mut self.backend, gpu.backend());
        let adapter = Arc::from(gpu.adapter().to_string());
        self.send(UiMsg::GpuChanged {
            backend: asked,
            adapter,
            refused: Some(Arc::from(err.to_string())),
        });
    }

    pub(super) fn remake_gpu(&mut self, event_loop: &ActiveEventLoop) {
        if self.gpu.as_ref().is_some_and(Gpu::lost) {
            for window in self.windows.iter_mut() {
                window.recovery.input_suspended = true;
            }
        }
        if self.device_due()
            && !self.workers.gpu_making()
            && self.gpu_retry_at.is_none_or(|at| at <= Instant::now())
        {
            self.gpu_retry_at = None;
            self.start_gpu(event_loop);
        }
    }

    pub(super) fn device_due(&self) -> bool {
        self.device_failed()
            || self.gpu.as_ref().is_some_and(|gpu| gpu.backend() != self.backend)
            || self.display_due().is_some()
    }

    pub(super) fn device_failed(&self) -> bool {
        self.gpu.as_ref().is_some_and(Gpu::lost)
            || needs_renderer(self.renderer_failed, self.windows.iter().map(|w| &w.recovery))
    }

    /// Drawing on a GPU other than the display's can add a cross-adapter copy to every frame.
    fn display_due(&self) -> Option<AdapterId> {
        let display = self.display?;
        let elsewhere = self.gpu.as_ref().is_some_and(|gpu| !gpu.drives(display));
        (elsewhere && self.display_asked != Some(display)).then_some(display)
    }

    pub(super) fn follow_display(&mut self, event_loop: &ActiveEventLoop, id: WindowId) {
        let Some(window) = self.windows.get_mut(id) else {
            return;
        };
        // The refresh rate can change on the same monitor.
        window.follow_refresh();
        if !window.monitor_changed() {
            return;
        }
        let Some(shown_by) = display::window_adapter(&*window.window) else {
            return;
        };
        if self.display != Some(shown_by) {
            tracing::debug!(target: "ned_ui", ?shown_by, "a window shows on a display another GPU drives");
            self.display = Some(shown_by);
            self.display_asked = None;
        }
        self.remake_gpu(event_loop);
    }

    fn start_gpu(&mut self, event_loop: &ActiveEventLoop) {
        let display = self.display_due();
        if display.is_some() {
            self.display_asked = display;
        }
        // Keep backend changes on the window's GPU.
        if let Err(err) = self.workers.start_gpu(self.backend, display.or(self.display)) {
            self.fail(event_loop, UiError::Thread(err));
        }
    }

    fn create_renderer(&mut self, event_loop: &ActiveEventLoop) -> bool {
        let Some(id) = self.windows.first().map(UiWindow::id) else {
            return self.prebuild_renderer();
        };
        self.follow_display(event_loop, id);
        if self.display_due().is_some() {
            self.remake_gpu(event_loop);
            return false;
        }
        let (Some(window), Some(gpu), Some(_)) = (self.windows.first_mut(), &mut self.gpu, &self.fonts)
        else {
            return false;
        };
        let target = match WindowTarget::new(gpu, Arc::clone(&window.window), window.size, window.opacity) {
            Ok(target) => target,
            Err(err) if window.recovery.input_suspended => {
                tracing::warn!(target: "ned_ui", %err, "the replacement device cannot draw yet");
                self.renderer_failed = true;
                self.gpu_retry_at = Some(Instant::now() + Duration::from_secs(1));
                return false;
            }
            Err(err) => {
                self.fail(event_loop, UiError::Gpu(err));
                return false;
            }
        };
        let Some(fonts) = self.fonts.take() else {
            return false;
        };
        let mut renderer = Renderer::new(gpu, target.format(), fonts, window.scale as f32);
        set_up(&mut renderer, &self.workers, self.text, self.startup.config());
        self.format = Some(target.format());
        self.format_expected = false;
        window.install_target(target, &self.sender);
        window.invalidate();
        self.renderer = Some(renderer);
        self.send_metrics();
        // Frames bound before renderer setup may need their own size.
        let ids: Vec<WindowId> = self.windows.iter().map(UiWindow::id).collect();
        for id in ids {
            self.prewarm_size(id);
        }
        true
    }

    /// A server can prebuild the renderer by predicting the first surface format.
    fn prebuild_renderer(&mut self) -> bool {
        let (Some(gpu), FirstWindow::Skipped) = (&self.gpu, self.first_window) else {
            return false;
        };
        let Some(fonts) = self.fonts.take() else {
            return false;
        };
        let scale = self.startup.config().map_or(1.0, |config| config.scale_hint);
        let format = TargetFormat::SURFACE;
        let mut renderer = Renderer::new(gpu, format, fonts, scale);
        set_up(&mut renderer, &self.workers, self.text, self.startup.config());
        self.renderer = Some(renderer);
        self.format = Some(format);
        self.format_expected = true;
        self.send_metrics();
        true
    }

    /// Only a server that guessed the format before its first surface can rebuild for another format.
    pub(super) fn attach_surface(&mut self, event_loop: &ActiveEventLoop, id: WindowId) {
        let (Some(gpu), Some(format)) = (&self.gpu, self.format) else {
            return;
        };
        let Some(window) = self.windows.get_mut(id) else {
            return;
        };
        if window.target.is_some() {
            return;
        }
        let (target, replacement) =
            match WindowTarget::for_renderer(gpu, Arc::clone(&window.window), window.size, window.opacity) {
                Ok(target) => target,
                Err(error) => {
                    self.surface_failed(id, error.to_string());
                    return;
                }
            };
        if let Some(device) = replacement {
            // Switching back and forth cannot serve incompatible displays.
            drop(target);
            if self
                .windows
                .iter()
                .filter_map(|w| w.target.as_ref())
                .all(|target| target.supported_by(&device))
            {
                self.gpu_made(event_loop, device);
            } else {
                self.surface_failed(id, "The window surface format is unsupported".into());
            }
            return;
        }
        if target.format() != format {
            if !self.format_expected {
                self.surface_failed(id, "The window surface format is unsupported".into());
                return;
            }
            tracing::info!(target: "ned_ui", "the first surface offers another format than expected; the renderer is built again");
            if let Some(old) = self.renderer.take() {
                let mut renderer = Renderer::new(gpu, target.format(), old.into_fonts(), window.scale as f32);
                set_up(&mut renderer, &self.workers, self.text, self.startup.config());
                self.renderer = Some(renderer);
            }
            self.format = Some(target.format());
        }
        self.format_expected = false;
        window.install_target(target, &self.sender);
        window.invalidate();
    }

    fn announce(&mut self, id: WindowId) {
        let Some(window) = self.windows.get_mut(id) else {
            return;
        };
        if let (Some(frame), Some(_), false) = (window.frame, &window.target, window.ready) {
            window.ready = true;
            self.sender.send(UiMsg::UiReady {
                frame,
                attachment: window.spec.attachment,
            });
        }
    }

    /// The shared metrics have the lowest epoch, which `FontWait` uses to track layout.
    /// Windows at the same scale without a size override can reuse that layout.
    pub(super) fn send_metrics(&mut self) -> Option<u64> {
        let scale = match (self.windows.first(), self.startup.config()) {
            (Some(window), _) => window.scale as f32,
            (None, Some(config)) => config.scale_hint,
            (None, None) => 1.0,
        };
        let fonts = match (self.pending_fonts.book(), &self.renderer, &self.fonts) {
            (Some(fonts), _, _) => fonts,
            (None, Some(renderer), _) => renderer.fonts(),
            (None, None, Some(fonts)) => fonts,
            (None, None, None) => return None,
        };
        self.metrics_epoch += 1;
        let epoch = self.metrics_epoch;
        let table = Arc::new(fonts.metrics_table(scale, epoch));
        self.metrics = Some(Arc::clone(&table));
        let mut frames = Vec::new();
        for window in self.windows.iter_mut() {
            let Some(frame) = window.frame else {
                continue;
            };
            let size = window.spec.font_size;
            let table = frame_metrics(fonts, &table, window.scale as f32, size, || {
                self.metrics_epoch += 1;
                self.metrics_epoch
            });
            let laid_out = shown_frame(self.feed.shown(), Some(frame)).map(|shown| shown.metrics_epoch);
            window.sizes.sent(size, Arc::clone(&table), laid_out);
            frames.push(UiMsg::FrameMetrics { frame, table });
        }
        self.send(UiMsg::Metrics(table));
        for msg in frames {
            self.send(msg);
        }
        if let Some(renderer) = &mut self.renderer
            && (renderer.scale() - scale).abs() > f32::EPSILON
        {
            renderer.set_scale(scale);
            self.invalidate_all();
        }
        Some(epoch)
    }

    pub(super) fn follow_frames(&mut self, event_loop: &ActiveEventLoop) {
        if self.resumed {
            self.follow_windows(event_loop);
            self.follow_specs();
            let wanted = crate::tray::wanted(
                self.first_window != FirstWindow::Pending,
                self.windows.iter().map(|w| w.spec.quick.is_some()),
            );
            self.tray.follow(wanted);
        }
    }

    /// Do not recreate a destroyed window while the core is closing its frame.
    fn follow_windows(&mut self, event_loop: &ActiveEventLoop) {
        let Some(snapshot) = self.feed.shown() else {
            return;
        };
        if snapshot.windowless && self.first_window == FirstWindow::Pending {
            self.first_window = FirstWindow::Skipped;
        }
        let has_frame = |id: FrameId| snapshot.frames.iter().any(|f| f.id == id);
        self.orphans.retain(|&(id, attachment)| {
            shown_frame(Some(snapshot), Some(id)).is_some_and(|f| f.window.attachment == attachment)
        });
        let orphan = |id| self.orphans.iter().any(|&(frame, _)| frame == id);
        // Avoid allocating a plan on every draw when all frames already have windows.
        let has_window = |id: FrameId| orphan(id) || self.windows.iter().any(|w| w.frame == Some(id));
        if snapshot.frames.iter().all(|f| has_window(f.id))
            && self.windows.iter().all(|w| w.frame.is_some_and(has_frame))
        {
            return;
        }
        let frames: Vec<FrameId> = snapshot
            .frames
            .iter()
            .map(|f| f.id)
            .filter(|id| !orphan(*id))
            .collect();
        let plan = self.windows.plan(&frames, self.frames_of(snapshot));
        if let Some((id, frame)) = plan.bind {
            self.bind(id, frame);
        }
        for frame in plan.open {
            self.open_window(event_loop, frame);
        }
        for id in plan.close {
            drop(self.remove_window(id));
        }
    }

    pub(super) fn remove_window(&mut self, id: WindowId) -> Option<UiWindow> {
        let mut window = self.windows.remove(id)?;
        if window.window.has_focus() {
            self.release_keys();
        }
        self.stats.retire(u64::from(id));
        drop(window.take_target());
        if let Some(renderer) = &mut self.renderer {
            renderer.drop_surface(u64::from(id));
        }
        Some(window)
    }

    fn bind(&mut self, id: WindowId, frame: FrameId) {
        // A parked frame may carry old minimize or raise requests. Only later increments count.
        let Some(shown) = shown_frame(self.feed.shown(), Some(frame)) else {
            return;
        };
        let Some(window) = self.windows.get_mut(id) else {
            return;
        };
        window.frame = Some(frame);
        window.spec.attachment = shown.window.attachment;
        window.ready = false;
        window.report_visibility(&self.sender);
        window.minimized = shown.minimize;
        window.raised = shown.raise;
        window.raise_wait = None;
        // The first metrics we send must already reflect the frame's own font size.
        window.spec.font_size = shown.window.font_size;
        if let Some(resize) = window.resize_msg() {
            self.sender.send(resize);
        }
        // The focus may have come before the frame did.
        if window.window.has_focus() {
            let focus = self.input.focus(frame, true);
            self.send_unnumbered(UiMsg::Input(focus));
        }
        self.send_metrics();
        self.prewarm_size(id);
        self.announce(id);
    }

    fn prewarm_size(&mut self, id: WindowId) {
        let (Some(renderer), Some(window)) = (&mut self.renderer, self.windows.get(id)) else {
            return;
        };
        if let Some(size) = window.spec.font_size {
            renderer.prewarm_size(size.points(), window.scale as f32, window.opacity >= 1.0);
            self.workers.rasterize(renderer.take_raster_jobs());
        }
    }

    /// Ask for attention in case the compositor prevents focus stealing.
    fn open_window(&mut self, event_loop: &ActiveEventLoop, frame: FrameId) {
        if self.startup.config().is_none() {
            tracing::warn!(target: "ned_ui", "a window opens before the early configuration; using defaults");
            self.configure(EarlyConfig::default());
        }
        // A native window can take input as soon as it exists. Keep the request in the
        // snapshot until the server has a font book to draw with.
        if self.first_window == FirstWindow::Skipped
            && !self
                .font_wait
                .can_open_window(|request| self.workers.load_fonts(request))
        {
            return;
        }
        let Some(config) = self.startup.config() else {
            return;
        };
        let shown = shown_frame(self.feed.shown(), Some(frame));
        let spec = shown.map_or_else(Default::default, |f| f.window.clone());
        let opts = WindowOpts {
            // The token of the client the frame opened for lets the compositor focus the new window.
            activation: shown.and_then(|f| f.activation.as_deref()).map(str::to_owned),
            ..window::opts_for(&config.window, &spec)
        };
        let clear = shown.map_or(config.background, |f| f.clear);
        self.bring_up(event_loop, true);
        // The quick terminal becomes a macOS panel with its first spec.
        if spec.quick.is_some() {
            ned_platform::gui::quick::prepare(event_loop);
        }
        match UiWindow::create(event_loop, &opts, (clear.r, clear.g, clear.b), &self.sender) {
            Ok(mut window) => {
                let id = window.id();
                if self.renderer_failed {
                    window.recovery = window::Recovery::retired();
                }
                // The user summons the quick terminal directly.
                if spec.quick.is_none() {
                    window
                        .window
                        .request_user_attention(Some(UserAttentionType::Informational));
                }
                self.windows.push(window);
                self.bind(id, frame);
                if self.renderer.is_some() {
                    self.attach_surface(event_loop, id);
                    self.announce(id);
                } else {
                    self.finish_setup(event_loop);
                }
            }
            Err(error) => {
                if spec.quick.is_some() {
                    ned_platform::gui::quick::cancel();
                }
                self.refuse_window(frame, spec.attachment, error.to_string());
                tracing::error!(target: "ned_ui", %error, "no window for a new frame");
            }
        }
    }

    fn follow_specs(&mut self) {
        let opening = self.startup.first_frame().is_none();
        let snapshot = self.feed.shown();
        let now = Instant::now();
        let mut due = Vec::new();
        let mut font = Vec::new();
        let mut rebound = Vec::new();
        for window in self.windows.iter_mut() {
            let Some(frame) = shown_frame(snapshot, window.frame) else {
                continue;
            };
            // The latest snapshot can already show a parked frame again in the same window.
            if window.spec.attachment != frame.window.attachment {
                rebound.push((window.id(), frame.id));
            }
            // Hidden windows may get no draw callbacks. A deferred minimize could undo a later raise.
            window.follow_minimize(frame.minimize);
            window.follow_raise(frame.raise, now);
            let followed = window.follow(&frame.window, opening);
            let clear = (frame.clear.r, frame.clear.g, frame.clear.b);
            let tint_changed = window.follow_title_bar(clear, followed.renew);
            if tint_changed && (!followed.surface || window.target.is_none()) {
                window.follow_blur(&self.sender);
            }
            if followed.font && opening && window.spec.font_size.is_some() {
                // Wait for layout at the requested size to avoid flashing the old font on first draw.
                window.sizes.clear();
            }
            if followed.font {
                font.push(window.id());
            }
            if followed.resized
                && let Some(resize) = window.resize_msg()
            {
                self.sender.send(resize);
            }
            let surface = followed.surface && window.target.is_some();
            if surface || followed.size.is_some() {
                due.push((window.id(), followed.size, surface));
            }
        }
        for (id, frame) in rebound {
            self.bind(id, frame);
        }
        for (id, size, surface) in due {
            if let Some(size) = size {
                self.resized(id, size);
            }
            if surface {
                self.follow_opacity(id);
            }
        }
        if !font.is_empty() {
            self.send_metrics();
        }
        for id in font {
            self.prewarm_size(id);
        }
    }

    fn follow_opacity(&mut self, id: WindowId) {
        let (Some(window), Some(gpu)) = (self.windows.get_mut(id), &self.gpu) else {
            return;
        };
        let Some(target) = window.take_target() else {
            return;
        };
        match target.set_opacity(gpu, Arc::clone(&window.window), window.opacity) {
            Ok(target) => window.install_target(target, &self.sender),
            Err(error) => {
                tracing::error!(target: "ned_ui", %error, "the window has no surface");
                self.sender.send(UiMsg::Note(
                    format!("Window display failed: {error}. Editing is paused.").into(),
                ));
                self.stats.retire(u64::from(id));
                window.recovery.missing_surface(Instant::now());
                return;
            }
        }
        window.invalidate();
    }

    fn drawable(&self, id: WindowId) -> bool {
        self.gpu.is_some() && self.renderer.is_some() && self.windows.get(id).is_some_and(UiWindow::can_draw)
    }

    /// While a key waits, a background draw may have pushed the next callback a refresh away.
    pub(super) fn draw_input_now(&mut self, event_loop: &ActiveEventLoop) {
        let at_once: Vec<WindowId> = self
            .windows
            .iter()
            .filter(|w| w.target.as_ref().is_some_and(WindowTarget::presents_at_once))
            .map(UiWindow::id)
            .collect();
        for id in at_once {
            self.redraw(event_loop, id);
        }
    }

    /// Key presses and geometry changes bypass background pacing on unthrottled surfaces.
    fn paced_until(&mut self, id: WindowId, now: Instant) -> Option<Instant> {
        let awaits_key = self.stats.awaits_key();
        let window = self.windows.get_mut(id)?;
        if window.target.as_ref().is_none_or(WindowTarget::waits_for_display) {
            return None;
        }
        if awaits_key || window.reshaped {
            window.slot = Some(now);
            return None;
        }
        let Some(due) = window.next_slot(presentation::desktop_vblank()) else {
            window.slot = Some(now);
            return None;
        };
        if due > now {
            return Some(due);
        }
        window.take_slot(due, now);
        None
    }

    pub(super) fn redraw(&mut self, event_loop: &ActiveEventLoop, id: WindowId) {
        if self.renderer_failed
            || self.gpu.as_ref().is_some_and(Gpu::lost)
            || self.windows.get(id).is_some_and(|w| w.recovery.needs_device())
        {
            self.remake_gpu(event_loop);
            return;
        }
        if self
            .windows
            .get(id)
            .is_some_and(|w| w.target.is_none() && w.recovery.attach_due(Instant::now()))
        {
            self.attach_surface(event_loop, id);
            self.announce(id);
        }
        if let Some(at) = self.paced_until(id, Instant::now()) {
            if let Some(window) = self.windows.get_mut(id) {
                window.pace_at = Some(window.pace_at.map_or(at, |due| due.min(at)));
            }
            return;
        }
        let Some(snapshot) = self.feed.for_frame(self.drawable(id)) else {
            let occluded = self.windows.get(id).is_some_and(|window| window.occluded);
            self.hold(id, if occluded { Gate::Occluded } else { Gate::NoSurface });
            return;
        };
        self.follow_frames(event_loop);
        if self.windows.get(id).is_some_and(|w| {
            let size = shown_frame(Some(&snapshot), w.frame).map(|frame| frame.size_px);
            w.spec.pending_content
                || !window::layout_ready(
                    w.reshaped,
                    w.frame,
                    w.cells_size(),
                    size,
                    self.rescue.shown().is_some(),
                )
        }) {
            self.hold(id, Gate::Layout);
            return;
        }
        self.follow_pointer(id, &snapshot);
        let Some(size) = self.drawn_size(id, &snapshot) else {
            self.hold(id, Gate::Layout);
            return;
        };
        let ready = self.font_wait.ready(self.laid_out(id, &snapshot)) && !self.device_due();
        if !self
            .startup
            .may_show(snapshot.status.phase, ready, Instant::now())
        {
            return;
        }
        self.take_due_fonts(id, &snapshot);
        let Some((mut presented, rescue)) = self.draw(id, &snapshot, size) else {
            if let Some(window) = self.windows.get_mut(id) {
                window.held.release(id, Instant::now());
            }
            return;
        };
        if let Some(error) = self.gpu.as_ref().and_then(Gpu::take_error) {
            tracing::warn!(target: "ned_ui", %error, "drawing failed; making the surface again");
            presented = Presented::Lost;
        }
        self.after_present(id, presented, &snapshot, rescue);
        if self.device_failed() {
            self.remake_gpu(event_loop);
        }
    }

    pub(super) fn hold(&mut self, id: WindowId, gate: Gate) {
        if self.startup.first_frame().is_none() {
            return;
        }
        if let Some(window) = self.windows.get_mut(id) {
            window.held.hold(id, gate, Instant::now());
        }
    }

    fn laid_out(&self, id: WindowId, snapshot: &Snapshot) -> Option<u64> {
        self.windows
            .get(id)
            .and_then(|window| shown_frame(Some(snapshot), window.frame))
            .map(|frame| frame.metrics_epoch)
    }

    /// `None` waits for layout. `Some(None)` draws at the book's size.
    fn drawn_size(&mut self, id: WindowId, snapshot: &Snapshot) -> Option<Option<PointSize>> {
        let laid_out = self.laid_out(id, snapshot);
        let window = self.windows.get_mut(id)?;
        match laid_out {
            Some(epoch) => window.sizes.drawn(epoch),
            None => Some(None),
        }
    }

    /// Keep the old book until a frame uses the new metrics.
    fn take_due_fonts(&mut self, id: WindowId, snapshot: &Snapshot) {
        let laid_out = self.laid_out(id, snapshot);
        let (Some(renderer), Some(gpu)) = (&mut self.renderer, &self.gpu) else {
            return;
        };
        let Some(fonts) = laid_out.and_then(|epoch| self.pending_fonts.due(epoch)) else {
            return;
        };
        let started = Instant::now();
        defer_drop(renderer.set_fonts(gpu, fonts));
        renderer.prewarm_tones();
        self.workers.rasterize(renderer.take_raster_jobs());
        tracing::debug!(target: "ned_ui", took = ?started.elapsed(), "the windows draw with the new font");
        self.invalidate_all();
    }

    fn draw(
        &mut self,
        id: WindowId,
        snapshot: &Snapshot,
        size: Option<PointSize>,
    ) -> Option<(Presented, bool)> {
        // The IME and the renderer must use the same terminal cursor.
        let now = Instant::now();
        self.term_copies
            .refresh(drawable_frames(&self.windows, Some(snapshot)), now);
        let ime = self.ime_request(id, snapshot);
        let overlays = self.overlays(id, snapshot, ime.as_ref());
        // The rescue overlay takes the keys: no input method composes while it is up.
        let follow_ime = self.rescue.shown().is_none();
        let glide = self.smooth_scroll;
        let (Some(renderer), Some(gpu)) = (&mut self.renderer, &self.gpu) else {
            return None;
        };
        let window = self.windows.get_mut(id)?;
        // Each window keeps its own rows: drawing another window meanwhile rebuilds none of this one's.
        renderer.select_surface(gpu, u64::from(id));
        let scale = window.scale as f32;
        if (renderer.scale() - scale).abs() > f32::EPSILON {
            renderer.set_scale(scale);
        }
        let size = size.map(PointSize::points);
        if renderer.font_size() != size {
            renderer.set_font_size(size);
        }
        let frame = shown_frame(Some(snapshot), window.frame);
        if let Some(frame) = frame {
            if follow_ime && let Some(ime) = &ime {
                // The IME expects window coordinates. The frame's cursor excludes the padding.
                let (x, y) = window.origin(Some(frame));
                let area = ime.area.map(|a| RectPx {
                    x: a.x + i32::try_from(x).unwrap_or(0),
                    y: a.y + i32::try_from(y).unwrap_or(0),
                    ..a
                });
                window.ime.follow(&*window.window, &ImeRequest { area, ..*ime });
            }
            window.set_title(&frame.title);
        }
        let target = window.target.as_mut()?;
        // Subpixel text needs an opaque window; a translucent one draws grayscale.
        renderer.set_opaque(target.opaque());
        let inputs = DrawInputs {
            styles: snapshot.styles.epoch,
            fonts: renderer.fonts().generation(),
            scale: renderer.scale().to_bits(),
            font_size: size.map_or(0, f32::to_bits),
            size: target.size(),
        };
        let gliding = window.glides.follow(frame, glide, now);
        if !window.stale && !gliding && window.drawn.matches(frame, &overlays, inputs) {
            return None;
        }
        let glided = frame.and_then(|f| window.glides.compose(f, glide, now));
        let composed = glided
            .as_ref()
            .or(frame)
            .map(|f| overlay::with_floats(f, &overlays));
        let watch = self.draw_watch.get_or_init(DrawWatch::start).as_ref();
        let step = |name| {
            if let Some(watch) = watch {
                watch.enter(name);
            }
        };
        step("preparing a frame");
        self.stats.last_prepare = {
            let _span = budget::span(SpanId::UiPrepare);
            renderer.prepare_with(
                gpu,
                target.size(),
                composed.as_deref(),
                &snapshot.styles,
                &self.term_copies,
            )
        };
        if self.present_timing && !target.timed() {
            target.time_presents(&*window.window);
        }
        if target.tearing() != self.tearing {
            target.set_tearing(gpu, self.tearing);
        }
        step("acquiring, encoding and submitting a frame");
        let presented = target.present(gpu, renderer, || {
            step("presenting a frame");
            window.window.pre_present_notify();
        });
        if let Some(watch) = watch {
            watch.leave();
        }
        self.workers.load_faces(renderer.fonts_mut().take_pending_loads());
        self.workers.rasterize(renderer.take_raster_jobs());
        window.drawn.record(frame, &overlays, inputs);
        window.images_queued = renderer.images_queued();
        if window.glides.running() {
            if window.target.as_ref().is_none_or(WindowTarget::waits_for_display) {
                window.window.request_redraw();
            } else {
                match window.next_slot(presentation::desktop_vblank()) {
                    Some(due) if due > Instant::now() => window.pace_at = Some(due),
                    _ => window.window.request_redraw(),
                }
            }
        }
        let drawn = self.terms.drawn(now, frame.into_iter().flat_map(terminals));
        if !drawn.is_empty() {
            self.redraw_terminals(&drawn, Some(id));
        }
        // Retry a missed terminal lock even if no more output arrives.
        if self.term_copies.missed() {
            for term in drawable_frames(&self.windows, Some(snapshot)).flat_map(terminals) {
                if self.term_copies.missed_by(term) {
                    self.terms.dirty(term_key(term), now);
                }
            }
        }
        let rescue = frame.is_some() && overlays.iter().any(|f| f.z == overlay::Z_RESCUE);
        Some((presented, rescue))
    }

    /// Scrolling can change the hit target under a stationary pointer.
    fn follow_pointer(&mut self, id: WindowId, snapshot: &Snapshot) {
        if self.pointer_in != Some(id) {
            return;
        }
        let takes = self.feed.takes();
        let (x, y) = self.input.position();
        let Some(window) = self.windows.get_mut(id) else {
            return;
        };
        if window.shaped_at == takes {
            return;
        }
        window.shaped_at = takes;
        let hit = shown_frame(Some(snapshot), window.frame).and_then(|f| hit_test(f, x, y));
        window.set_pointer(pointer_shape(hit.as_ref(), snapshot.hover.as_ref()));
    }

    fn ime_request(&self, id: WindowId, snapshot: &Snapshot) -> Option<ImeRequest> {
        let frame = shown_frame(Some(snapshot), self.windows.get(id)?.frame)?;
        Some(ime::terminal_area(&frame.ime, &frame.views, |term| {
            self.term_copies.cursor(term)
        }))
    }

    fn overlays(&self, id: WindowId, snapshot: &Snapshot, ime: Option<&ImeRequest>) -> Vec<Arc<FloatSnap>> {
        let Some(window) = self.windows.get(id) else {
            return Vec::new();
        };
        let frame = shown_frame(Some(snapshot), window.frame);
        let Some(metrics) = self.metrics_of(window, frame) else {
            return Vec::new();
        };
        let mut floats = Vec::new();
        if let Some(request) = ime
            && let Some(preedit) = window.ime.overlay(request, metrics)
        {
            floats.push(Arc::new(preedit));
        }
        if let Some(rescue) = self.rescue_overlay(window.cells_size(), metrics) {
            floats.push(Arc::new(rescue));
        }
        floats
    }

    pub(super) fn metrics_of<'a>(
        &'a self,
        window: &'a UiWindow,
        frame: Option<&FrameSnap>,
    ) -> Option<&'a MetricsTable> {
        frame
            .and_then(|frame| window.sizes.metrics(frame.metrics_epoch))
            .or(self.metrics.as_ref())
            .map(Arc::as_ref)
    }

    fn rescue_overlay(&self, size: (u32, u32), metrics: &MetricsTable) -> Option<FloatSnap> {
        self.rescue.shown()?;
        let modified = self.rescue_modified();
        self.rescue.overlay(modified, size, metrics)
    }

    /// The core updates the buffer index even while hidden windows take no snapshots.
    pub(super) fn rescue_source(&self) -> Arc<BufferIndex> {
        match &self.rescue_index {
            Some(index) => index.load_full(),
            None => self
                .feed
                .shown()
                .map_or_else(Arc::default, |s| Arc::clone(&s.buffers)),
        }
    }

    #[cfg(feature = "test-hooks")]
    fn note_first_drawn(&mut self, id: WindowId, snapshot: &Snapshot) {
        let laid_out = self.laid_out(id, snapshot);
        let size = self
            .renderer
            .as_ref()
            .map(|r| r.font_size().unwrap_or(r.fonts().config().size_pt));
        if let (Some(window), Some(epoch), Some(size)) = (self.windows.get_mut(id), laid_out, size)
            && window.first_drawn.is_none()
        {
            window.first_drawn = Some((epoch, size));
            if let Some(hook) = crate::WINDOW_SHOWN.get() {
                hook(window.monitor_rate());
            }
        }
    }

    /// Returns whether a window still waits for a report the UI must poll (DXGI or Metal).
    pub(super) fn follow_presentations(&mut self) -> bool {
        if !self.present_timing {
            return false;
        }
        let mut polls = false;
        for window in self.windows.iter_mut() {
            let id = u64::from(window.id());
            let Some(target) = window.target.as_mut() else {
                continue;
            };
            for shown in target.presentations() {
                self.stats.shown(id, &shown);
            }
            polls |= target.polls_presentations();
        }
        polls
    }

    fn after_present(&mut self, id: WindowId, presented: Presented, snapshot: &Snapshot, rescue: bool) {
        let now = Instant::now();
        if let Some(window) = self.windows.get_mut(id) {
            window.recovery.presented(presented);
        }
        let Some(delay) = retry_delay(presented) else {
            if let Some(window) = self.windows.get_mut(id) {
                if !rescue {
                    for pending in &snapshot.on_present {
                        if window.frame == Some(pending.frame) {
                            pending.shown(now);
                        }
                    }
                    if let Some((frame, question)) = snapshot.unseen_question
                        && window.frame == Some(frame)
                    {
                        self.sender.send(UiMsg::QuestionShown(question));
                    }
                }
                window.recovery.failures = 0;
                window.recovery.retry_at = None;
                window.stale = false;
                if rescue {
                    window.rescue_since.get_or_insert(now);
                } else {
                    window.rescue_since = None;
                    window.reshaped = false;
                }
                window.held.release(id, now);
            }
            budget::record(SpanId::UiPresented, Duration::ZERO);
            let timed = self
                .windows
                .get(id)
                .and_then(|window| window.target.as_ref())
                .filter(|target| target.timed())
                .map(|target| (u64::from(id), target.presents()));
            self.stats.presented(snapshot.input_seq, now, timed);
            self.follow_presentations();
            #[cfg(feature = "test-hooks")]
            self.note_first_drawn(id, snapshot);
            if self.startup.first_frame().is_none() {
                #[cfg(feature = "test-hooks")]
                {
                    self.first_frame_epoch = self.laid_out(id, snapshot);
                    self.first_frame_backend = self.gpu.as_ref().map(Gpu::backend);
                }
                self.startup.shown(now);
                self.stats.first_frame = self.startup.first_frame();
                let adapter = self.gpu.as_ref().map(|gpu| gpu.adapter().name.as_str());
                tracing::info!(target: "ned_ui", first_frame = ?self.stats.first_frame, ?adapter, "first frame");
            }
            if self.renderer.as_ref().is_some_and(Renderer::images_pending)
                && let Some(window) = self.windows.get_mut(id)
            {
                // Upload limits can leave pictures for the next draw even without a new snapshot.
                window.stale = true;
                window.window.request_redraw();
            }
            return;
        };
        self.hold(id, Gate::Unpresented(presented));
        if presented == Presented::Lost && (self.device_failed() || !self.recreate_surface(id)) {
            return;
        }
        let Some(window) = self.windows.get_mut(id) else {
            return;
        };
        window.stale = true;
        window.recovery.retry_presentation(now, delay, &self.sender);
        if window.recovery.retry_at.is_none() {
            window.window.request_redraw();
        }
    }

    fn surface_failed(&mut self, id: WindowId, reason: String) {
        let Some(window) = self.windows.get_mut(id) else {
            return;
        };
        if window.ready {
            self.stats.retire(u64::from(id));
            window
                .recovery
                .retry_surface(Instant::now(), &self.sender, &reason);
        } else if let Some(frame) = window.frame {
            let attachment = window.spec.attachment;
            drop(self.remove_window(id));
            self.refuse_window(frame, attachment, reason);
        }
    }

    pub(super) fn refuse_waiting_windows(&mut self, reason: &str) {
        let Some(snapshot) = self.feed.shown() else {
            return;
        };
        let waiting: Vec<_> = snapshot
            .frames
            .iter()
            .map(|f| (f.id, f.window.attachment))
            .collect();
        for (frame, attachment) in waiting {
            self.refuse_window(frame, attachment, reason.to_owned());
        }
    }

    fn refuse_window(&mut self, frame: FrameId, attachment: u64, reason: String) {
        // Another snapshot can arrive before the core rolls the frame back.
        if !self.orphans.contains(&(frame, attachment)) {
            self.orphans.push((frame, attachment));
            self.sender.send(UiMsg::FrameFailed {
                frame,
                attachment,
                reason,
            });
        }
    }

    fn recreate_surface(&mut self, id: WindowId) -> bool {
        let (Some(window), Some(gpu)) = (self.windows.get_mut(id), &self.gpu) else {
            return false;
        };
        let Some(target) = window.take_target() else {
            return false;
        };
        window.recovery.input_suspended = true;
        match target.recreate(gpu, Arc::clone(&window.window)) {
            Ok(target) => window.install_target(target, &self.sender),
            Err(error) => {
                self.surface_failed(id, error.to_string());
                return false;
            }
        }
        window.stale = true;
        window.reshaped = true;
        if let Some(renderer) = &mut self.renderer {
            renderer.invalidate();
        }
        true
    }

    pub(super) fn redraw_all(&self) {
        for window in self.windows.iter() {
            window.window.request_redraw();
        }
    }

    pub(super) fn invalidate_all(&mut self) {
        for window in self.windows.iter_mut() {
            window.invalidate();
        }
    }

    pub(super) fn raises_due(&mut self, now: Instant) {
        for window in self.windows.iter_mut() {
            window.raise_due(now);
        }
    }

    pub(super) fn retry_due(&mut self, now: Instant) {
        for window in self.windows.iter_mut() {
            if window.recovery.retry_at.is_some_and(|at| at <= now) {
                window.recovery.retry_at = None;
                window.window.request_redraw();
            }
            if window.pace_at.is_some_and(|at| at <= now) {
                window.pace_at = None;
                window.window.request_redraw();
            }
        }
    }

    pub(super) fn show_terminals(&mut self) {
        let snapshot = self.feed.shown();
        let terms = drawable_frames(&self.windows, snapshot).flat_map(terminals);
        self.terms.show(terms);
    }

    pub(super) fn terminals_due(&mut self, now: Instant) {
        let mut due = std::mem::take(&mut self.due_terms);
        self.terms.take_due(now, &mut due);
        if !due.is_empty() {
            self.redraw_terminals(&due, None);
        }
        self.due_terms = due;
    }

    pub(super) fn terms_wake(&mut self, now: Instant) -> Option<Instant> {
        match self.terms.next(now) {
            Wake::At(at) => Some(at),
            Wake::Now | Wake::Idle => None,
        }
    }

    /// Terminal rows can change independently of the snapshot.
    fn redraw_terminals(&mut self, due: &[usize], drawn: Option<WindowId>) {
        let snapshot = self.feed.shown();
        for window in self
            .windows
            .iter_mut()
            .filter(|w| w.can_draw() && Some(w.id()) != drawn)
        {
            let shows_due = shown_frame(snapshot, window.frame)
                .is_some_and(|f| terminals(f).any(|t| due.contains(&term_key(t))));
            if shows_due {
                window.stale = true;
                window.window.request_redraw();
            }
        }
    }
}

fn drawable_frames<'a>(
    windows: &'a window::Windows,
    snapshot: Option<&'a Snapshot>,
) -> impl Iterator<Item = &'a FrameSnap> + Clone {
    windows
        .iter()
        .filter(|w| w.can_draw())
        .filter_map(move |w| shown_frame(snapshot, w.frame))
}

fn terminals(frame: &FrameSnap) -> impl Iterator<Item = &TermHandle> + Clone {
    frame
        .views
        .iter()
        .filter_map(|v| match &v.content {
            ViewContent::Terminal(term) => Some(&term.term),
            ViewContent::Text(_) => None,
        })
        .chain(
            frame
                .floats
                .iter()
                .filter_map(|f| Some(&f.terminal.as_ref()?.0.term)),
        )
}

fn set_up(
    renderer: &mut Renderer,
    workers: &Workers,
    text: Option<TextRendering>,
    config: Option<&EarlyConfig>,
) {
    renderer.set_image_waker(workers.image_waker());
    renderer.defer_color_glyphs(true);
    if let Some(text) = text {
        renderer.set_text(text);
    }
    if let Some(config) = config {
        renderer.set_background(config.background);
    }
    renderer.prewarm_tones();
    workers.rasterize(renderer.take_raster_jobs());
}

#[test]
fn losing_the_first_window_keeps_renderer_recovery_for_the_second() {
    let mut windows = vec![window::Recovery::retired(), window::Recovery::retired()];
    assert!(needs_renderer(true, windows.iter()));
    windows.remove(0);
    assert!(needs_renderer(true, windows.iter()));
    assert!(!needs_renderer(false, windows.iter()));
    assert!(windows[0].input_suspended);
    windows[0].presented(Presented::Shown);
    assert!(!windows[0].input_suspended);
}

#[test]
fn each_window_waits_for_its_own_first_present_on_the_new_device() {
    let mut first = window::Recovery::retired();
    let mut second = window::Recovery::retired();
    first.presented(Presented::Shown);
    assert!(!first.input_suspended);
    assert!(second.input_suspended);
    second.presented(Presented::Skipped);
    second.presented(Presented::Reconfigured);
    assert!(second.input_suspended);
    second.presented(Presented::Shown);
    assert!(!second.input_suspended);
}

#[test]
fn only_consecutive_bad_surfaces_call_for_a_new_device() {
    let mut recovery = window::Recovery::default();
    for _ in 0..RETRIES {
        recovery.presented(Presented::Lost);
        recovery.presented(Presented::Skipped);
    }
    assert!(!recovery.needs_device());
    for _ in 0..RETRIES {
        assert!(!recovery.needs_device());
        recovery.presented(Presented::Reconfigured);
    }
    assert!(recovery.needs_device());
    recovery.presented(Presented::Shown);
    assert!(!recovery.needs_device());
}

#[test]
fn a_lost_surface_is_attached_again_only_once_its_retry_is_due() {
    let (sender, _lane) = ned_display::input_lane();
    let mut recovery = window::Recovery::default();
    let now = Instant::now();
    recovery.retry_surface(now, &sender, "display unavailable");
    assert!(
        !recovery.attach_due(now + Duration::from_millis(10)),
        "another window's redraw does not try again"
    );
    assert!(recovery.attach_due(now + Duration::from_secs(1)));
    recovery.retry_at = None;
    assert!(recovery.attach_due(now), "a due retry clears its time");
}
