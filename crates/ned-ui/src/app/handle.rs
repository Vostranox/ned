// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Only the test hook `window_report` waits for a reply from the UI thread.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use crossbeam_channel::Sender;
use ned_display::keys::Key;
use ned_display::{RenderBackend, TermHandle, TextRendering};
use ned_render::{Gpu, GpuError, LoadedFace, RasterDone};
use winit::event_loop::EventLoopProxy;

use crate::fonts::{FontAnswer, FontChange};
use crate::rescue::Outcome;
use crate::startup::EarlyConfig;
use crate::terminals::{TermWakes, term_key};

pub(crate) enum UiEvent {
    ImageReady(ned_display::ImageId),
    Snapshot,
    EarlyConfig(Box<EarlyConfig>),
    GpuReady(Box<Result<Gpu, GpuError>>),
    Fonts(Box<FontAnswer>),
    FacesLoaded(Vec<LoadedFace>),
    RastersDone(Vec<RasterDone>),
    Text(TextRendering),
    Font(FontChange),
    FirstFrameDeadline(Duration),
    SmoothScroll(Duration),
    Tearing(bool),
    Backend(RenderBackend),
    QuickTerminalKey(Option<Key>),
    /// Visible terminals have new output: their keys wait in the UI's `TermWakes`.
    TermDirty,
    RescueWritten(Outcome),
    CoreFailed,
    Exit,
    #[cfg(feature = "test-hooks")]
    Report(crossbeam_channel::Sender<Vec<WindowReport>>),
    #[cfg(feature = "test-hooks")]
    TestKey(Box<ned_display::KeyInput>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CoreEnd {
    Exited,
    Failed,
}

#[derive(Clone)]
pub struct UiHandle {
    proxy: EventLoopProxy<UiEvent>,
    term_wakes: Arc<TermWakes>,
    ended: Sender<CoreEnd>,
}

impl fmt::Debug for UiHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UiHandle").finish_non_exhaustive()
    }
}

impl UiHandle {
    pub(crate) fn new(
        proxy: EventLoopProxy<UiEvent>,
        term_wakes: Arc<TermWakes>,
        ended: Sender<CoreEnd>,
    ) -> UiHandle {
        UiHandle {
            proxy,
            term_wakes,
            ended,
        }
    }

    /// Tells a UI that lost its display how the core ended: its event loop no longer hears events.
    fn core_ended(&self, end: CoreEnd) {
        let _ = self.ended.try_send(end);
    }

    /// A closed proxy means the UI is exiting, so there is no need to retry.
    fn send(&self, event: UiEvent) {
        let _ = self.proxy.send_event(event);
    }

    /// The waker for `publish_channel`. Background publications coalesce until pickup, while each
    /// `publish_input` sends a proxy event.
    pub fn snapshot_waker(&self) -> Arc<dyn Fn() + Send + Sync> {
        let handle = self.clone();
        Arc::new(move || handle.send(UiEvent::Snapshot))
    }

    /// Hands the core's early configuration to the UI. The first configuration sets the window
    /// options. A later one can still change the font and backend.
    pub fn send_early_config(&self, config: EarlyConfig) {
        self.send(UiEvent::EarlyConfig(Box::new(config)));
    }

    pub fn set_text(&self, text: TextRendering) {
        self.send(UiEvent::Text(text));
    }

    pub fn set_font(&self, font: FontChange) {
        self.send(UiEvent::Font(font));
    }

    /// The deadline counts from process start, even when set later by `init.lua`.
    pub fn set_first_frame_deadline(&self, wait: Duration) {
        self.send(UiEvent::FirstFrameDeadline(wait));
    }

    pub fn set_smooth_scroll(&self, glide: Duration) {
        self.send(UiEvent::SmoothScroll(glide));
    }

    pub fn set_tearing(&self, on: bool) {
        self.send(UiEvent::Tearing(on));
    }

    pub fn set_backend(&self, backend: RenderBackend) {
        self.send(UiEvent::Backend(backend));
    }

    pub fn set_quick_terminal_key(&self, key: Option<Key>) {
        self.send(UiEvent::QuickTerminalKey(key));
    }

    /// One wake covers all terminals that report output before the UI collects it.
    pub fn term_waker(&self) -> Arc<dyn Fn(&TermHandle) + Send + Sync> {
        let handle = self.clone();
        Arc::new(move |term: &TermHandle| {
            if handle.term_wakes.note(term_key(term)) {
                handle.send(UiEvent::TermDirty);
            }
        })
    }

    /// Use this when the exit sequence did not run so the UI can rescue modified buffers.
    pub fn core_failed(&self) {
        self.send(UiEvent::CoreFailed);
        self.core_ended(CoreEnd::Failed);
    }

    pub fn exit(&self) {
        self.send(UiEvent::Exit);
        self.core_ended(CoreEnd::Exited);
    }

    pub(crate) fn rescue_written(&self, outcome: Outcome) {
        self.send(UiEvent::RescueWritten(outcome));
    }

    /// Call from a test thread. The UI has one second to reply.
    #[cfg(feature = "test-hooks")]
    #[expect(
        clippy::disallowed_methods,
        reason = "called by tests from their own thread, never the UI's"
    )]
    pub fn window_report(&self) -> Option<Vec<WindowReport>> {
        let (reply, answer) = crossbeam_channel::bounded(1);
        self.send(UiEvent::Report(reply));
        answer.recv_timeout(std::time::Duration::from_secs(1)).ok()
    }

    /// Inject a key into the first window where the compositor lacks a virtual keyboard.
    #[cfg(feature = "test-hooks")]
    pub fn test_key(&self, key: ned_display::KeyInput) {
        self.send(UiEvent::TestKey(Box::new(key)));
    }
}

#[cfg(feature = "test-hooks")]
pub type QuickReport = (
    ned_platform::gui::quick::PanelState,
    bool,
    Option<(ned_platform::gui::quick::Rect, ned_platform::gui::quick::Rect)>,
);

#[cfg(feature = "test-hooks")]
#[derive(Clone, Debug, PartialEq)]
pub struct WindowReport {
    pub frame: Option<ned_base::FrameId>,
    /// Its inner size in physical pixels.
    pub size: (u32, u32),
    pub maximized: bool,
    pub decorated: bool,
    pub opacity: f32,
    /// Panel state, whether it is sliding, and its last shown and hidden rectangles.
    pub quick: Option<QuickReport>,
    pub ime_allowed: bool,
    /// How often a change of its decorations maximized it again.
    pub remaximized: u32,
    /// Platform protocol handling the blur request.
    pub blur: Option<&'static str>,
    pub glass: Option<bool>,
    /// Whether content fits below the title bar on macOS.
    pub content_fits: Option<bool>,
    /// The metrics epoch the UI's first frame was laid out on, in whichever window.
    pub first_frame_epoch: Option<u64>,
    pub first_frame_backend: Option<RenderBackend>,
    /// Layout epoch and font size in points for this window's first present.
    pub first_drawn: Option<(u64, f32)>,
    /// First metrics epoch measured with the newest font book.
    pub font_epoch: u64,
    /// The `render.backend` the UI's device was made for, and the backend its adapter is on (`Vulkan`).
    pub device: Option<(RenderBackend, String)>,
    pub devices: u32,
    pub frames: u64,
    pub images: usize,
    /// How many pictures' textures the renderer's workers are making.
    pub making: usize,
}
