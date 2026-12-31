// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The core decides whether closing or losing the last window parks the frame or ends the editor.

use std::sync::Arc;
use std::time::Instant;

use ned_base::ViewId;
use ned_base::reaper::defer_drop;
use ned_display::{
    BufferIndex, ImeRequest, InputEvent, KeyInput, LifecycleEvent, PointerKind, TextRendering, UiMsg,
    pointer_shape,
};
use ned_platform::fonts::FontError;
use ned_platform::fs::rescue_format;
use ned_platform::gui::keys;
use ned_render::{FontBook, FontConfig};
use winit::event::{ElementState, Ime, KeyEvent, MouseScrollDelta, WindowEvent};
use winit::event_loop::ActiveEventLoop;
use winit::window::WindowId;

use super::{App, CoreGone, shown_frame, untaken_after};
use crate::fonts::{FontChange, FontRequest};
use crate::input::{self, Scroll};
use crate::rescue::{self, Choice, Why};
use crate::stall::Gate;
use crate::window::UiWindow;

/// Start timing only keys that can reach the core, using the time of receipt.
fn accept_input(
    event: &InputEvent,
    suspended: bool,
    feed: &super::feed::SnapshotFeed,
    stats: &mut crate::stats::UiStats,
    now: Instant,
) -> bool {
    if let InputEvent::Key {
        seq,
        chord,
        interrupt,
        ..
    } = event
    {
        if suspended && interrupt.is_none() && !chord.interrupts(&feed.interrupt_keys()) {
            return false;
        }
        stats.key_sent(*seq, now);
        true
    } else {
        // A release ends what an accepted press began, as the pointer leaving does.
        !suspended
            || matches!(
                event,
                InputEvent::Pointer {
                    kind: PointerKind::Release { .. } | PointerKind::Leave,
                    ..
                }
            )
    }
}

impl App {
    pub(super) fn snapshot_published(&mut self, event_loop: &ActiveEventLoop) {
        let bound = self.bound();
        if self.feed.published(bound) {
            self.follow_frames(event_loop);
        } else if bound && self.untaken.is_none() {
            self.untaken = Some((Instant::now(), self.feed.takes()));
        }
        self.check_rescue(Instant::now());
        if self.stats.awaits_key() {
            self.draw_input_now(event_loop);
        }
        self.redraw_all();
    }

    fn selected_view(&self, id: WindowId) -> Option<ViewId> {
        let frame = self.windows.get(id)?.frame;
        shown_frame(self.feed.shown(), frame)?
            .views
            .iter()
            .find(|v| v.selected)
            .map(|v| v.id)
    }

    fn send_input(&mut self, id: WindowId, mut event: InputEvent, now: Instant) {
        let suspended = self.windows.get(id).is_some_and(|w| w.recovery.input_suspended);
        if !accept_input(&event, suspended, &self.feed, &mut self.stats, now) {
            return;
        }
        if suspended {
            self.bypass.dispatch(&mut event, None, None);
            self.send(UiMsg::Input(event));
            return;
        }
        // A composition the IME ended reaches the core before the input after it.
        if let Some(clear) = self.windows.get_mut(id).and_then(|w| w.ime.flush()) {
            self.send_input(id, clear, now);
        }
        let view = self.selected_view(id);
        if let Some(term) = self.bypass.dispatch(&mut event, self.feed.shown(), view) {
            self.terms.typed(&term, now);
        }
        self.send(UiMsg::Input(event));
    }

    pub(super) fn key(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: &KeyEvent) {
        let key = keys::to_key_input(&keys::fields_of(event), self.input.modifiers());
        self.key_input(event_loop, id, key);
    }

    pub(super) fn key_input(&mut self, event_loop: &ActiveEventLoop, id: WindowId, key: KeyInput) {
        if key.pressed && !self.windows.get(id).is_some_and(|w| w.accepts_input()) {
            return;
        }
        // A release ends an accepted press even if the window stopped taking new input.
        if !key.repeat
            && let Some(up) = self.bypass.held.key_up(&key.code)
        {
            self.send(UiMsg::Input(up));
        }
        if !key.pressed {
            return;
        }
        let now = Instant::now();
        let keys = self.feed.interrupt_keys();
        if self.rescue.shown().is_some() {
            let Some(chord) = self.input.chord(&key) else {
                return;
            };
            // Rescue must still work if the user chose one of its letters to interrupt.
            let shown_for = self
                .windows
                .get(id)
                .and_then(|w| w.rescue_since)
                .map(|at| now.saturating_duration_since(at));
            if let Some(choice) = self
                .rescue
                .choose(&key, &chord, self.rescue_modified(), shown_for)
            {
                self.rescue_choice(event_loop, choice, now);
                return;
            }
            if !chord.interrupts(&keys) {
                return;
            }
        }
        let Some(event) = self.input.key(key, &self.interrupt, &keys) else {
            return;
        };
        if let InputEvent::Key {
            seq,
            chord,
            interrupt: Some(_),
            ..
        } = &event
            && let Some(pressed) = chord.key()
        {
            self.rescue.fired(*seq, pressed, now);
        }
        if self.sender.is_closed() {
            return;
        }
        self.send_input(id, event, now);
    }

    pub(super) fn ime(&mut self, id: WindowId, ime: Ime) {
        if self.rescue.shown().is_some() {
            return;
        }
        let Some(window) = self.windows.get_mut(id) else {
            return;
        };
        if !window.accepts_input() {
            return;
        }
        let input = &mut self.input;
        let event = window.ime.event(ime, || input.next_seq());
        // Terminal preedit can change without a new snapshot from the core.
        window.window.request_redraw();
        if let Some(event) = event {
            self.send_input(id, event, Instant::now());
        }
    }

    pub(super) fn flush_ime(&mut self) {
        let held: Vec<_> = self
            .windows
            .iter_mut()
            .filter_map(|w| Some((w.id(), w.ime.flush()?)))
            .collect();
        let now = Instant::now();
        for (id, clear) in held {
            self.send_input(id, clear, now);
        }
    }

    pub(super) fn pointer(&mut self, id: WindowId, event: WindowEvent) {
        if self.rescue.shown().is_some() {
            return;
        }
        let left = matches!(event, WindowEvent::CursorLeft { .. });
        self.pointer_in = (!left).then_some(id);
        let Some(window) = self.windows.get(id) else {
            return;
        };
        if window.spec.pending_content {
            return;
        }
        let frame = shown_frame(self.feed.shown(), window.frame);
        let cell = self
            .metrics_of(window, frame)
            .map_or((8.0, 20.0), |m| input::cell_at(m, window.scale));
        let origin = window.origin(frame);
        let event = match event {
            WindowEvent::CursorMoved { position, .. } => {
                self.input
                    .moved_in(id, (position.x as f32, position.y as f32), origin, frame)
            }
            WindowEvent::CursorLeft { .. } => self.input.left(frame),
            WindowEvent::MouseInput { state, button, .. } => match input::button(button) {
                Some(button) if state == ElementState::Pressed => {
                    self.input.press(button, Instant::now(), frame)
                }
                Some(button) => self.input.release(button, frame),
                None => None,
            },
            WindowEvent::MouseWheel { delta, .. } => {
                let scroll = match delta {
                    MouseScrollDelta::LineDelta(x, y) => Scroll::Lines(x, y),
                    MouseScrollDelta::PixelDelta(p) => Scroll::Pixels(p.x, p.y),
                };
                self.input.wheel_in(id, origin, scroll, cell, frame, || {
                    ned_platform::gui::window::wheel_position(&window.window)
                })
            }
            _ => None,
        };
        let hover = self.feed.shown().and_then(|s| s.hover.as_ref());
        let shape = pointer_shape(self.input.hover(), hover);
        if let Some(window) = self.windows.get_mut(id) {
            window.set_pointer(shape);
        }
        if let Some(event) = event {
            self.send_input(id, event, Instant::now());
        }
    }

    /// The window with the keyboard loses it: the releases of the keys held down go elsewhere.
    pub(super) fn release_keys(&mut self) {
        for up in self.bypass.held.all_keys_up() {
            self.send(UiMsg::Input(up));
        }
    }

    pub(super) fn focused(&mut self, id: WindowId, focused: bool) {
        if !focused {
            self.release_keys();
        }
        let Some(window) = self.windows.get_mut(id) else {
            return;
        };
        let Some(frame) = window.frame else {
            return;
        };
        window.report_visibility(&self.sender);
        // Track focus even with autohide off. A delayed show can report a loss while
        // the panel still holds the foreground.
        let left = window.quick.focus_changed(focused)
            && window.spec.quick.is_some_and(|q| q.autohide)
            && !ned_platform::gui::quick::holds_foreground(&window.window);
        if left {
            window.ime.discard();
        }
        if !focused && let Some(leave) = self.input.focus_lost(shown_frame(self.feed.shown(), Some(frame))) {
            self.send_input(id, leave, Instant::now());
        }
        let event = self.input.focus(frame, focused);
        self.send_unnumbered(UiMsg::Input(event));
        if left {
            self.send(UiMsg::Lifecycle(LifecycleEvent::QuickTerminalLeft { frame }));
        }
    }

    pub(super) fn set_quick_terminal_key(&mut self, key: Option<ned_display::keys::Key>) {
        let to_core = self.bypass.callback_sender(&self.sender);
        let pressed = Box::new(move || to_core.send(UiMsg::Lifecycle(LifecycleEvent::QuickTerminalKey)));
        if let Err(note) = ned_platform::gui::quick::set_hotkey(key, pressed) {
            self.send(UiMsg::Note(note.into()));
        }
    }

    /// Sends `msg`, which carries no input number but may change the routing: the bypass is fenced.
    pub(super) fn send_unnumbered(&mut self, msg: UiMsg) {
        self.send(msg);
        self.bypass.fence();
    }

    pub(super) fn occluded(&mut self, id: WindowId, occluded: bool) {
        let Some(window) = self.windows.get_mut(id) else {
            return;
        };
        window.occluded = occluded;
        window.report_visibility(&self.sender);
        if !occluded {
            window.invalidate();
        }
    }

    pub(super) fn resized(&mut self, id: WindowId, size: (u32, u32)) {
        let Some(window) = self.windows.get_mut(id) else {
            return;
        };
        window.size = size;
        window.report_visibility(&self.sender);
        // After zoom or full screen, AppKit can replace the frame view, losing the tint
        // and leaving content under the title bar.
        window.renew_title_bar();
        if let (Some(target), Some(gpu)) = (&mut window.target, &self.gpu)
            && size.0 > 0
            && size.1 > 0
        {
            target.resize(gpu, size);
        }
        window.pending_resize = window.resize_msg();
        window.invalidate();
        window.follow_blur(&self.sender);
    }

    pub(super) fn scale_changed(&mut self, id: WindowId, scale: f64) {
        if let Some(window) = self.windows.get_mut(id) {
            window.scale = scale;
            window.follow_blur(&self.sender);
            window.pending_resize = window.resize_msg();
            window.stale = true;
            window.reshaped = true;
            window.follow_refresh();
        }
        self.send_metrics();
    }

    pub(super) fn close_requested(&mut self, event_loop: &ActiveEventLoop, id: WindowId) {
        let Some(window) = self.windows.get(id) else {
            return;
        };
        match window.frame {
            Some(frame) if !self.sender.is_closed() => {
                self.send_unnumbered(UiMsg::Lifecycle(LifecycleEvent::CloseRequested {
                    frame,
                    attachment: window.spec.attachment,
                }));
            }
            _ => self.exit_on_close(event_loop),
        }
    }

    /// Windows the UI closed have already left the list. Only the core can decide to quit.
    pub(super) fn destroyed(&mut self, event_loop: &ActiveEventLoop, id: WindowId) {
        let Some(window) = self.remove_window(id) else {
            return;
        };
        if self.pointer_in == Some(id) {
            self.pointer_in = None;
        }
        tracing::warn!(target: "ned_ui", frame = ?window.frame, "the platform destroyed a window");
        match window.frame {
            Some(frame) if !self.sender.is_closed() => {
                let attachment = window.spec.attachment;
                self.orphans.push((frame, attachment));
                self.send_unnumbered(UiMsg::Lifecycle(LifecycleEvent::WindowLost { frame, attachment }));
            }
            _ if self.windows.is_empty() => self.exit_on_close(event_loop),
            _ => {}
        }
    }

    fn exit_on_close(&mut self, event_loop: &ActiveEventLoop) {
        if self.rescue.shown() == Some(Why::Gone) && !self.rescue_then_end && !event_loop.exiting() {
            self.rescue_without_display();
        }
        event_loop.exit();
    }

    pub(super) fn text_changed(&mut self, text: TextRendering) {
        self.text = Some(text);
        if let Some(renderer) = &mut self.renderer {
            renderer.set_text(text);
        }
        self.invalidate_all();
    }

    /// The early configuration already includes font changes made before it arrives.
    pub(super) fn font_changed(&mut self, change: FontChange) {
        let Some(config) = self.startup.config() else {
            return;
        };
        let (scale, opaque) = match self.windows.first() {
            Some(window) => (window.scale as f32, window.opacity >= 1.0),
            None => (config.scale_hint, config.window.opacity >= 1.0),
        };
        let background = config.background;
        let config = FontConfig {
            family: change.family,
            prose_family: change.prose_family,
            size_pt: change.size_pt,
            px_per_pt: config.font.px_per_pt,
            fallback_lang: change.fallback_lang,
            text: self.text.unwrap_or(config.font.text),
            portable_glyphs: config.font.portable_glyphs,
        };
        self.workers.load_fonts(FontRequest {
            config,
            scale,
            opaque,
            background,
            serial: self.font_wait.ask(),
        });
    }

    pub(super) fn fonts_reloaded(&mut self, fonts: FontBook) {
        if self.renderer.is_some() {
            self.pending_fonts.wait(fonts);
        } else if let Some(old) = self.fonts.replace(fonts) {
            defer_drop(old);
        }
        if let Some(epoch) = self.send_metrics() {
            self.pending_fonts.measured(epoch);
            self.font_wait.measured(epoch);
        }
    }

    pub(super) fn font_kept(&self, err: &FontError, family: &str) {
        tracing::warn!(target: "ned_ui", %err, family, "the windows keep their font");
        self.send(UiMsg::FontKept {
            reason: Arc::from(err.to_string()),
            family: Arc::from(family),
        });
    }

    pub(super) fn term_dirty(&mut self) {
        let now = Instant::now();
        let mut woken = std::mem::take(&mut self.woken_terms);
        self.term_wakes.take(&mut woken);
        for key in woken.drain(..) {
            self.terms.dirty(key, now);
        }
        self.woken_terms = woken;
        self.terminals_due(now);
    }

    pub(super) fn check_rescue(&mut self, now: Instant) {
        // Keep the quit action available if a copy stalls, even if the core resumes.
        if !self.rescue_then_end
            && self
                .rescue
                .check(now, self.interrupt.busy_for(), self.feed.input_seq())
        {
            self.rescue_changed();
        }
    }

    /// Hidden windows may never get a draw callback. New frames still need windows.
    pub(super) fn follow_untaken(&mut self, event_loop: &ActiveEventLoop, now: Instant) {
        let (left, take) = untaken_after(self.untaken, self.feed.takes(), now);
        self.untaken = left;
        if take && self.feed.take_undrawn() {
            let held: Vec<_> = self
                .windows
                .iter()
                .filter(|window| window.frame.is_some())
                .map(|window| (window.id(), gate_of(window)))
                .collect();
            for (id, gate) in held {
                self.hold(id, gate);
            }
            self.follow_frames(event_loop);
        }
    }

    /// Without a visible window, save immediately where the next start will announce the copies.
    pub(super) fn core_failed(&mut self, event_loop: &ActiveEventLoop) {
        let modified = self.rescue_modified();
        let showing = self.windows.iter().map(|w| w.quick.stays(w.spec.quick));
        match CoreGone::of(modified, showing) {
            CoreGone::End => event_loop.exit(),
            CoreGone::WriteAndEnd => {
                if self.rescue_then_end {
                    return;
                }
                tracing::error!(target: "ned_ui", modified, "the core thread failed without a window; writing rescue copies");
                self.rescue_then_end = true;
                if !self.write_rescue(rescue_format::RECOVER, self.rescue_source()) {
                    event_loop.exit();
                }
            }
            CoreGone::Offer => {
                if self.rescue.shown() != Some(Why::Gone) {
                    tracing::error!(target: "ned_ui", modified, "the core thread failed; offering rescue copies");
                }
                if self.rescue.core_gone() {
                    self.rescue_changed();
                }
            }
        }
    }

    /// Skip the final recovery write only if the overlay saved every modified buffer in this version.
    pub(super) fn rescue_without_display(&mut self) {
        let index = self.rescue_source();
        if !self.rescue.copies_written(index.version) {
            rescue::write_unasked(index, self.bare);
        }
    }

    pub(super) fn rescue_modified(&self) -> usize {
        let index = self.rescue_source();
        let modified = index.modified().count();
        super::feed::retire(index);
        modified
    }

    fn rescue_changed(&mut self) {
        let up = self.rescue.shown().is_some();
        let snapshot = self.feed.shown();
        let mut cleared = Vec::new();
        for window in self.windows.iter_mut() {
            window.rescue_since = None;
            window.stale = true;
            if up {
                let input = &mut self.input;
                if let Some(event) = window.ime.suspend(&*window.window, || input.next_seq()) {
                    cleared.push((window.id(), event));
                }
            } else if let Some(frame) = shown_frame(snapshot, window.frame) {
                // The area waits for the draw, which moves it by the window's padding.
                let ime = ImeRequest {
                    area: None,
                    ..frame.ime
                };
                window.ime.follow(&*window.window, &ime);
            }
            window.window.request_redraw();
        }
        let now = Instant::now();
        for (id, event) in cleared {
            self.send_input(id, event, now);
        }
    }

    fn rescue_choice(&mut self, event_loop: &ActiveEventLoop, choice: Choice, now: Instant) {
        match choice {
            Choice::Ignore => return,
            Choice::Write => {
                self.write_rescue(rescue_format::RESCUE, self.rescue_source());
            }
            Choice::Wait => {
                self.rescue_then_end = false;
                self.rescue.keep_waiting(now);
                self.rescue_changed();
            }
            Choice::Quit => {
                tracing::warn!(target: "ned_ui", "quitting from the rescue overlay");
                // A second quit leaves even if the disk has stopped responding.
                if self.rescue_then_end {
                    event_loop.exit();
                    return;
                }
                let index = self.rescue_source();
                let needs_copy = !self.bare
                    && !self.rescue.copies_written(index.version)
                    && index.modified().next().is_some();
                self.rescue_then_end = self.rescue.writing_copies(index.version)
                    || (needs_copy && self.write_rescue(rescue_format::RECOVER, index));
                if !self.rescue_then_end {
                    event_loop.exit();
                }
            }
        }
        self.redraw_all();
    }

    fn write_rescue(&mut self, folder: &'static str, index: Arc<BufferIndex>) -> bool {
        let write = self.rescue.writing(index.version);
        let handle = self.handle.clone();
        match rescue::write_copies(index, folder, self.bare, write, move |outcome| {
            handle.rescue_written(outcome)
        }) {
            Ok(()) => true,
            Err(err) => {
                tracing::error!(target: "ned_ui", %err, "no rescue copies: ned-rescue did not start");
                self.rescue.written(rescue::Outcome {
                    write,
                    result: Err(err.to_string()),
                });
                false
            }
        }
    }

    #[cfg(feature = "test-hooks")]
    pub(super) fn window_report(&self) -> Vec<super::WindowReport> {
        self.windows
            .iter()
            .map(|w| super::WindowReport {
                frame: w.frame,
                // Read the glass before `is_maximized`. On macOS winit temporarily adds a missing
                // title bar, replacing the frame view.
                glass: ned_platform::gui::blur::glass_shown(&w.window),
                content_fits: ned_platform::gui::title_bar::content_fits(&w.window),
                size: w.size,
                maximized: w.window.is_maximized(),
                decorated: w.window.is_decorated(),
                opacity: w.opacity,
                quick: w
                    .spec
                    .quick
                    .and_then(|_| ned_platform::gui::quick::inspect(&w.window))
                    .map(|state| (state, w.quick.slide.is_some(), w.quick.rects)),
                ime_allowed: w.ime.allowed(),
                remaximized: w.remaximized,
                blur: w.blur.asked().map(|p| p.name()),
                first_frame_epoch: self.first_frame_epoch,
                first_frame_backend: self.first_frame_backend,
                first_drawn: w.first_drawn,
                font_epoch: self.font_wait.epoch(),
                device: self
                    .gpu
                    .as_ref()
                    .map(|gpu| (gpu.backend(), gpu.adapter().backend.clone())),
                devices: self.devices,
                frames: self.stats.frames,
                images: self.renderer.as_ref().map_or(0, |r| r.image_textures()),
                making: self.renderer.as_ref().map_or(0, |r| r.image_textures_making()),
            })
            .collect()
    }
}

fn gate_of(window: &UiWindow) -> Gate {
    if window.occluded {
        Gate::Occluded
    } else if window.can_draw() {
        Gate::NoRedraw
    } else {
        Gate::NoSurface
    }
}

#[test]
fn suspension_drops_ordinary_keys_before_timing_but_keeps_interrupts() {
    let mut input = input::InputState::new(ned_display::KeyboardOpts::default());
    let mut stats = crate::stats::UiStats::default();
    let interrupt = ned_base::InterruptState::default();
    let (publisher, feed) = super::tests::input_feed();
    let keys = ned_display::parse_keys("<f7>").unwrap();
    publisher.interrupt_keys().store(Arc::new(
        ned_display::InterruptKeys::new(keys.keys().to_vec()).unwrap(),
    ));
    let mut key = |spec| {
        input
            .key(KeyInput::spec(spec).remove(0), &interrupt, keys.keys())
            .unwrap()
    };
    let now = Instant::now();
    assert!(!accept_input(&key("C-g"), true, &feed, &mut stats, now));
    assert!(!stats.awaits_key());
    assert!(accept_input(&key("<f7>"), true, &feed, &mut stats, now));
    assert!(stats.awaits_key());
}
