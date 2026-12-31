// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The winit loop draws on demand. Closing the last window can leave a server running
//! with its device, renderer and font book ready for the next window.
//! The UI calls `pre_present_notify` before every present so Wayland frame callbacks pace the draws.

mod draw;
mod events;
mod feed;
mod handle;

use std::cell::OnceCell;
use std::collections::HashMap;
use std::fmt;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use ned_base::thread::enter_role;
use ned_base::{ErrorKind, FrameId, InterruptState, Kinded, Role};
use ned_display::{
    BufferIndex, CorePhase, DisplayEvent, FrameSnap, ImageId, InputSender, KeyboardOpts, MetricsTable,
    RenderBackend, RouteEpoch, Snapshot, Subscriber, TextRendering, UiMsg,
};
use ned_platform::fonts::FontError;
use ned_platform::gui::display::AdapterId;
use ned_platform::gui::lifecycle::{self, LifecycleEvent, QuitSource};
use ned_platform::gui::menu::{self, MenuAction, MenuSpec};
use ned_render::{FontBook, Gpu, GpuError, Presented, Renderer, TargetFormat, TermCopies};
use winit::application::ApplicationHandler;
use winit::error::EventLoopError;
use winit::event::{MouseButton, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopBuilder};
use winit::window::WindowId;

use self::feed::SnapshotFeed;
use self::handle::CoreEnd;
pub(crate) use self::handle::UiEvent;
pub use self::handle::UiHandle;
#[cfg(feature = "test-hooks")]
pub use self::handle::{QuickReport, WindowReport};
use crate::bypass::Bypass;
use crate::clipboard::ClipService;
use crate::fonts::{FontAnswer, FontChange, FontRequest, FontWait, PendingFonts};
use crate::input::InputState;
use crate::rescue::Rescue;
use crate::stall::DrawWatch;
use crate::startup::{EarlyConfig, FontSourceChoice, GpuStart, Startup, Workers};
use crate::stats::UiStats;
use crate::terminals::{TermScheduler, TermWakes};
use crate::window::{Frames, Windows};

#[derive(Debug, thiserror::Error)]
pub enum UiError {
    #[error("event loop failed: {0}")]
    EventLoop(String),
    /// A server can continue without a UI when no display answers.
    #[error("no display: {0}")]
    NoDisplay(String),
    #[error("cannot start a UI worker: {0}")]
    Thread(#[source] io::Error),
    #[error(transparent)]
    Gpu(#[from] GpuError),
    #[error(transparent)]
    Fonts(#[from] FontError),
    #[error("cannot create the window: {0}")]
    Window(String),
}

impl Kinded for UiError {
    fn kind(&self) -> ErrorKind {
        match self {
            UiError::EventLoop(_) | UiError::Window(_) => ErrorKind::Internal,
            UiError::NoDisplay(_) => ErrorKind::Unsupported,
            UiError::Thread(err) => ErrorKind::of_io(err),
            UiError::Gpu(err) => err.kind(),
            UiError::Fonts(err) => err.kind(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct UiOptions {
    /// When the process started. The first-frame deadline and [`UiStats::first_frame`] count from it.
    pub process_start: Instant,
    pub fonts: FontSourceChoice,
    /// Request display timestamps for key-to-screen latency.
    pub present_timing: bool,
}

impl Default for UiOptions {
    fn default() -> Self {
        Self {
            process_start: Instant::now(),
            fonts: FontSourceChoice::System,
            present_timing: false,
        }
    }
}

pub struct UiInit {
    pub input: InputSender,
    pub snapshots: Subscriber,
    pub interrupt: Arc<InterruptState>,
    pub keyboard: KeyboardOpts,
    pub early: Option<EarlyConfig>,
    /// With `-Q`, even a core failure must leave no persistent recovery state.
    pub bare: bool,
}

/// Without these links every key goes through the core and rescue uses the last UI snapshot.
#[derive(Clone)]
pub struct CoreLinks {
    pub route: RouteEpoch,
    /// The per-batch buffer index.
    pub rescue: Arc<ArcSwap<BufferIndex>>,
}

impl fmt::Debug for CoreLinks {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CoreLinks")
            .field("route", &self.route.load())
            .finish_non_exhaustive()
    }
}

pub struct Ui {
    event_loop: EventLoop<UiEvent>,
    workers: Workers,
    options: UiOptions,
    links: Option<CoreLinks>,
    term_wakes: Arc<TermWakes>,
    windowless: bool,
    /// After display loss the event loop is gone, so the UI waits on this channel.
    ended: (Sender<CoreEnd>, Receiver<CoreEnd>),
}

impl fmt::Debug for Ui {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Ui")
            .field("options", &self.options)
            .finish_non_exhaustive()
    }
}

impl Ui {
    /// Call on the main thread before starting the core so device and font loading overlap startup.
    pub fn new(options: UiOptions) -> Result<Ui, UiError> {
        Ui::build(options, |_| {}, GpuStart::Now, false)
    }

    /// Start the GPU at first idle after core startup or sooner if a window opens.
    pub fn windowless(options: UiOptions) -> Result<Ui, UiError> {
        Ui::build(options, |_| {}, GpuStart::AtFirstIdle, true)
    }

    #[cfg(feature = "test-hooks")]
    pub fn new_on_any_thread(options: UiOptions) -> Result<Ui, UiError> {
        Ui::build(
            options,
            ned_platform::gui::window::on_any_thread,
            GpuStart::Now,
            false,
        )
    }

    fn build(
        options: UiOptions,
        configure: impl FnOnce(&mut EventLoopBuilder<UiEvent>),
        gpu: GpuStart,
        windowless: bool,
    ) -> Result<Ui, UiError> {
        enter_role(Role::Ui);
        let mut builder = EventLoop::<UiEvent>::with_user_event();
        lifecycle::configure(&mut builder, windowless);
        configure(&mut builder);
        let event_loop = builder.build().map_err(build_error)?;
        let workers =
            Workers::start(&event_loop.create_proxy(), &options.fonts, gpu).map_err(UiError::Thread)?;
        Ok(Ui {
            event_loop,
            workers,
            options,
            links: None,
            term_wakes: Arc::default(),
            windowless,
            ended: crossbeam_channel::bounded(1),
        })
    }

    pub fn handle(&self) -> UiHandle {
        UiHandle::new(
            self.event_loop.create_proxy(),
            Arc::clone(&self.term_wakes),
            self.ended.0.clone(),
        )
    }

    pub fn link_core(&mut self, links: CoreLinks) {
        self.links = Some(links);
    }

    /// After display loss the core can keep serving clients. Wait for it to end before returning.
    pub fn run(self, init: UiInit) -> Result<UiStats, UiError> {
        self.event_loop.set_control_flow(ControlFlow::Wait);
        let handle = self.handle();
        let Ui {
            event_loop,
            workers,
            options,
            links,
            term_wakes,
            windowless,
            ended,
        } = self;
        let mut app = App::new(options, workers, init, links, handle, term_wakes);
        if windowless {
            app.first_window = FirstWindow::Skipped;
        }
        produce_platform_events(&app.bypass.callback_sender(&app.sender), &ended.1);
        let ran = event_loop.run_app(&mut app);
        app.workers.join_gpu_init();
        if let Some(reason) = lost_display(&ran) {
            tracing::error!(target: "ned_ui", %reason, "the display went away; the core goes on without its UI");
            app.send(UiMsg::Display(DisplayEvent::Lost {
                reason: Arc::from(reason),
            }));
            drop(ended.0);
            if wait_for_core(&ended.1, &app.sender) == Some(CoreEnd::Failed) {
                app.rescue_without_display();
            }
            return Ok(app.stats);
        }
        ran.map_err(|e| UiError::EventLoop(e.to_string()))?;
        match app.error.take() {
            Some(err) => Err(err),
            None => Ok(app.stats),
        }
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "the session's end blocks the UI thread on purpose: AppKit ends the process when \
              `applicationShouldTerminate:` returns, so it waits (10 s at most) for the core's copies"
)]
fn produce_platform_events(sender: &crate::bypass::CallbackSender, ended: &Receiver<CoreEnd>) {
    let (to_core, ended) = (sender.clone(), ended.clone());
    let logout = sender.clone();
    lifecycle::produce(lifecycle::Producer {
        sink: Box::new(move |event| to_core.send(UiMsg::Lifecycle(event))),
        logout: Box::new(move |limit| {
            // No buffered reply can arrive after AppKit has cancelled a timed-out logout.
            let (ready, wait) = std::sync::mpsc::sync_channel(0);
            logout.send(UiMsg::Logout(ready));
            wait.recv_timeout(limit).is_ok()
        }),
        wait_for_core: Box::new(move |limit| ended.recv_timeout(limit).is_ok()),
    });
    let to_core = sender.clone();
    menu::install(
        &MenuSpec::application(),
        Box::new(move |action| {
            let event = match action {
                MenuAction::Quit => LifecycleEvent::QuitRequested {
                    source: QuitSource::Menu,
                },
                MenuAction::Command(name) => LifecycleEvent::Command(name),
                MenuAction::Standard(_) => return,
            };
            to_core.send(UiMsg::Lifecycle(event));
        }),
    );
    crate::tray::install(sender);
}

fn build_error(err: EventLoopError) -> UiError {
    match err {
        EventLoopError::Os(_) | EventLoopError::NotSupported(_) => UiError::NoDisplay(err.to_string()),
        other => UiError::EventLoop(other.to_string()),
    }
}

/// winit reports a broken display connection as a loop error. UI-initiated exits succeed.
fn lost_display(ran: &Result<(), EventLoopError>) -> Option<String> {
    match ran {
        Err(EventLoopError::ExitFailure(code)) => {
            Some(format!("the display connection failed (exit code {code})"))
        }
        _ => None,
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "the event loop is gone: the UI thread only waits for the core's end, as a server without a display does"
)]
fn wait_for_core(ended: &Receiver<CoreEnd>, input: &InputSender) -> Option<CoreEnd> {
    loop {
        match ended.recv_timeout(CORE_POLL) {
            Ok(end) => return Some(end),
            Err(RecvTimeoutError::Disconnected) => return None,
            Err(RecvTimeoutError::Timeout) if input.is_closed() => return ended.try_recv().ok(),
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

/// Poll the input lane in case the caller never reports how the core ended.
const CORE_POLL: Duration = Duration::from_secs(30);

/// Bound background snapshot builds while hidden windows receive no frame callbacks.
const FOLLOW_AFTER: Duration = Duration::from_millis(100);

/// DXGI reports only the latest frame, so poll within a refresh.
const PRESENTATION_POLL: Duration = Duration::from_millis(2);

/// A windowless server would keep premature defaults for its whole lifetime.
fn defaults_at_deadline(first_window: FirstWindow, configured: bool) -> bool {
    !configured && first_window != FirstWindow::Skipped
}

/// A change in take count ends the wait even if a newer snapshot replaced the original.
fn untaken_after(
    untaken: Option<(Instant, u64)>,
    takes: u64,
    now: Instant,
) -> (Option<(Instant, u64)>, bool) {
    match untaken {
        Some((_, then)) if then != takes => (None, false),
        Some((at, _)) if now >= at + FOLLOW_AFTER => (None, true),
        waiting => (waiting, false),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CoreGone {
    End,
    Offer,
    /// No window can offer rescue and the failed core cannot open one.
    WriteAndEnd,
}

impl CoreGone {
    /// `windows` says of each window whether it can show the overlay: a hidden quick terminal cannot.
    fn of(modified: usize, windows: impl IntoIterator<Item = bool>) -> CoreGone {
        match (modified, windows.into_iter().any(|shows| shows)) {
            (0, _) => CoreGone::End,
            (_, true) => CoreGone::Offer,
            (_, false) => CoreGone::WriteAndEnd,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FirstWindow {
    Pending,
    Created,
    Skipped,
}

struct App {
    sender: InputSender,
    interrupt: Arc<InterruptState>,
    handle: UiHandle,
    feed: SnapshotFeed,
    startup: Startup,
    workers: Workers,
    input: InputState,
    windows: Windows,
    tray: crate::tray::Tray,
    text: Option<TextRendering>,
    backend: RenderBackend,
    gpu: Option<Gpu>,
    /// During a driver update there may be no adapter for several seconds.
    gpu_retry_at: Option<Instant>,
    /// The shared renderer still needs a target, even if its first window closes.
    renderer_failed: bool,
    /// GPU driving the last window to change monitors.
    display: Option<AdapterId>,
    /// Remember failed display requests to avoid retrying on every frame.
    display_asked: Option<AdapterId>,
    #[cfg(feature = "test-hooks")]
    devices: u32,
    /// The font book until the renderer takes it.
    fonts: Option<FontBook>,
    pending_fonts: PendingFonts,
    font_wait: FontWait,
    #[cfg(feature = "test-hooks")]
    first_frame_epoch: Option<u64>,
    #[cfg(feature = "test-hooks")]
    first_frame_backend: Option<RenderBackend>,
    renderer: Option<Renderer>,
    format: Option<TargetFormat>,
    /// True until a surface confirms the format predicted at startup.
    format_expected: bool,
    smooth_scroll: Duration,
    present_timing: bool,
    tearing: bool,
    metrics: Option<Arc<MetricsTable>>,
    resumed: bool,
    metrics_epoch: u64,
    clipboard: Option<ClipService>,
    bypass: Bypass,
    terms: TermScheduler,
    /// All windows share one extraction per terminal per refresh.
    term_copies: TermCopies,
    term_wakes: Arc<TermWakes>,
    woken_terms: Vec<usize>,
    due_terms: Vec<usize>,
    /// Failed or destroyed windows, until the core drops those attachments.
    orphans: Vec<(FrameId, u64)>,
    /// winit delivers one event per file in a drop.
    dropped_files: HashMap<(FrameId, u64), Vec<PathBuf>>,
    first_window: FirstWindow,
    pointer_in: Option<winit::window::WindowId>,
    /// A published snapshot no draw has taken: when it came, and the feed's takes then.
    untaken: Option<(Instant, u64)>,
    up_at_idle: bool,
    rescue: Rescue,
    rescue_then_end: bool,
    rescue_index: Option<Arc<ArcSwap<BufferIndex>>>,
    bare: bool,
    stats: UiStats,
    draw_watch: OnceCell<Option<DrawWatch>>,
    error: Option<UiError>,
}

/// Further failures slow retries to once a second.
const RETRIES: u32 = 10;

/// A skipped frame may mean the window is occluded. Retrying immediately would spin.
fn retry_delay(presented: Presented) -> Option<Duration> {
    match presented {
        Presented::Shown => None,
        Presented::Reconfigured | Presented::Lost => Some(Duration::ZERO),
        Presented::Skipped => Some(Duration::from_millis(100)),
    }
}

/// A skipped frame can recover on the next present. After surface loss, keep editing
/// suspended until a frame reaches the window.
fn suspend_input(was_suspended: bool, outcome: Presented, failures: u32) -> bool {
    outcome != Presented::Shown && (was_suspended || outcome == Presented::Lost || failures > RETRIES)
}

impl App {
    fn new(
        options: UiOptions,
        workers: Workers,
        init: UiInit,
        links: Option<CoreLinks>,
        handle: UiHandle,
        term_wakes: Arc<TermWakes>,
    ) -> App {
        let UiInit {
            input,
            snapshots,
            interrupt,
            keyboard,
            early,
            bare,
        } = init;
        let (bypass, rescue_index) = match links {
            Some(links) => (Bypass::new(links.route), Some(links.rescue)),
            None => (Bypass::off(), None),
        };
        let mut app = App {
            sender: input,
            interrupt,
            handle,
            feed: SnapshotFeed::new(snapshots),
            startup: Startup::new(options.process_start, None),
            present_timing: options.present_timing,
            tearing: false,
            workers,
            input: InputState::new(keyboard),
            windows: Windows::default(),
            text: None,
            backend: RenderBackend::Auto,
            display: None,
            display_asked: None,
            gpu: None,
            gpu_retry_at: None,
            renderer_failed: false,
            #[cfg(feature = "test-hooks")]
            devices: 0,
            fonts: None,
            pending_fonts: PendingFonts::default(),
            font_wait: FontWait::default(),
            #[cfg(feature = "test-hooks")]
            first_frame_epoch: None,
            #[cfg(feature = "test-hooks")]
            first_frame_backend: None,
            renderer: None,
            format: None,
            format_expected: false,
            smooth_scroll: Duration::ZERO,
            metrics: None,
            resumed: false,
            metrics_epoch: 0,
            clipboard: None,
            bypass,
            terms: TermScheduler::new(),
            term_copies: TermCopies::new(),
            term_wakes,
            woken_terms: Vec::new(),
            due_terms: Vec::new(),
            orphans: Vec::new(),
            dropped_files: HashMap::new(),
            first_window: FirstWindow::Pending,
            tray: crate::tray::Tray::default(),
            pointer_in: None,
            untaken: None,
            up_at_idle: false,
            rescue: Rescue::new(),
            rescue_then_end: false,
            rescue_index,
            bare,
            stats: UiStats::default(),
            draw_watch: OnceCell::new(),
            error: None,
        };
        if let Some(config) = early {
            app.configure(config);
        }
        app
    }

    fn send(&self, msg: UiMsg) {
        self.sender.send(msg);
    }

    /// If the deadline forced default window settings, a late configuration can still change fonts.
    fn configure(&mut self, config: EarlyConfig) {
        self.backend = config.backend;
        let font = config.font.clone();
        let (scale, opaque) = (config.scale_hint, config.window.opacity >= 1.0);
        let background = config.background;
        if self.startup.configure(config) {
            self.workers.load_fonts(FontRequest {
                config: font,
                scale,
                opaque,
                background,
                serial: self.font_wait.ask(),
            });
        } else {
            self.font_changed(FontChange::of(&font));
        }
    }

    fn fail(&mut self, event_loop: &ActiveEventLoop, error: UiError) {
        tracing::error!(target: "ned_ui", %error, "the UI stops");
        self.error.get_or_insert(error);
        event_loop.exit();
    }

    fn bound(&self) -> bool {
        self.windows.iter().any(|w| w.frame.is_some())
    }

    fn frames_of(&self, snapshot: &Snapshot) -> Frames {
        if snapshot.windowless {
            Frames::Windowless
        } else if self.first_window == FirstWindow::Pending {
            Frames::StartupPending
        } else {
            Frames::Shown
        }
    }

    /// Try once at idle. After failure, wait for a window before trying again.
    fn bring_up(&mut self, event_loop: &ActiveEventLoop, now: bool) {
        if !self.resumed {
            return;
        }
        if !now {
            let idle = self
                .feed
                .shown()
                .is_some_and(|s| s.status.phase == CorePhase::Running);
            if self.up_at_idle || !idle {
                return;
            }
            self.up_at_idle = true;
        }
        if self.workers.gpu_waiting()
            && let Err(err) = self.workers.start_gpu(self.backend, self.display)
        {
            return self.fail(event_loop, UiError::Thread(err));
        }
        self.start_clipboard(event_loop);
    }
}

fn shown_frame(snapshot: Option<&Snapshot>, frame: Option<FrameId>) -> Option<&FrameSnap> {
    let frames = &snapshot?.frames;
    match frame {
        Some(id) => frames.iter().find(|f| f.id == id),
        None => frames.first(),
    }
}

/// A free worker can start a queued picture even if the completed one belongs to another frame.
fn image_wakes_frame(frame: &FrameSnap, id: ImageId, queued: bool) -> bool {
    let ready = |image: &ned_display::Image| image.id == id;
    queued
        || frame.views.iter().chain(&frame.echo.prompt).any(|view| {
            matches!(&view.content, ned_display::ViewContent::Text(text) if text.images.iter().any(ready))
        })
        || frame.floats.iter().any(|float| float.images.iter().any(ready))
}

impl ApplicationHandler<UiEvent> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        self.resumed = true;
        self.create_first_window(event_loop);
        self.follow_frames(event_loop);
        if !self.windows.is_empty() {
            self.send_unnumbered(UiMsg::Lifecycle(ned_display::LifecycleEvent::Resumed));
        }
    }

    fn suspended(&mut self, _event_loop: &ActiveEventLoop) {
        self.send_unnumbered(UiMsg::Lifecycle(ned_display::LifecycleEvent::Suspended));
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UiEvent) {
        match event {
            UiEvent::ImageReady(id) => {
                for window in self.windows.iter_mut() {
                    let frame = shown_frame(self.feed.shown(), window.frame);
                    if frame.is_some_and(|f| image_wakes_frame(f, id, window.images_queued)) {
                        window.stale = true;
                        window.window.request_redraw();
                    }
                }
            }
            UiEvent::Snapshot => self.snapshot_published(event_loop),
            UiEvent::EarlyConfig(config) => {
                self.configure(*config);
                self.remake_gpu(event_loop);
                self.create_first_window(event_loop);
                self.follow_frames(event_loop);
            }
            UiEvent::GpuReady(gpu) => {
                self.workers.gpu_answered();
                match *gpu {
                    Ok(gpu) => self.gpu_made(event_loop, gpu),
                    Err(err) if self.gpu.is_some() => self.gpu_kept(&err),
                    // A windowless server can still serve clients and terminals without a device.
                    Err(err) if self.windows.is_empty() && self.first_window == FirstWindow::Skipped => {
                        tracing::warn!(target: "ned_ui", %err, "no GPU device yet; the next window tries again");
                        self.workers.gpu_failed();
                    }
                    Err(err) => self.fail(event_loop, UiError::Gpu(err)),
                }
            }
            UiEvent::Fonts(answer) => match *answer {
                FontAnswer::First(fonts) => {
                    self.fonts = Some(fonts);
                    if let Some(epoch) = self.send_metrics() {
                        self.font_wait.measured(epoch);
                    }
                    self.finish_setup(event_loop);
                    if self.first_window == FirstWindow::Skipped {
                        self.follow_frames(event_loop);
                    }
                }
                FontAnswer::Unavailable(err, request) if self.first_window == FirstWindow::Skipped => {
                    if self.font_wait.failed(request) {
                        tracing::warn!(target: "ned_ui", %err, "no usable fonts yet; the next window tries again");
                        self.send(UiMsg::FontsUnavailable);
                        self.refuse_waiting_windows(&err.to_string());
                    }
                }
                FontAnswer::Unavailable(err, _) => self.fail(event_loop, UiError::Fonts(err)),
                FontAnswer::Reloaded(fonts) => self.fonts_reloaded(fonts),
                FontAnswer::Kept { err, family } => self.font_kept(&err, &family),
                FontAnswer::Served(serial) => {
                    self.font_wait.served(serial);
                    // Even an unchanged font can release the first frame waiting for this reply.
                    if self.startup.first_frame().is_none() {
                        self.redraw_all();
                    }
                }
            },
            UiEvent::FacesLoaded(faces) => {
                if let Some(renderer) = &mut self.renderer {
                    // New faces bump the font generation, so a redraw request is enough.
                    renderer.fonts_mut().add_faces(faces);
                    self.redraw_all();
                }
            }
            UiEvent::RastersDone(done) => {
                if let (Some(renderer), Some(gpu)) = (&mut self.renderer, &self.gpu) {
                    renderer.add_rasters(gpu, done);
                    // Rasterized glyphs leave the font generation unchanged. Force a redraw.
                    self.invalidate_all();
                }
            }
            UiEvent::Text(text) => self.text_changed(text),
            UiEvent::Font(change) => self.font_changed(change),
            UiEvent::FirstFrameDeadline(wait) => self.startup.set_deadline(wait),
            UiEvent::SmoothScroll(glide) => self.smooth_scroll = glide,
            UiEvent::Tearing(on) => {
                self.tearing = on;
                self.invalidate_all();
            }
            UiEvent::Backend(backend) => {
                self.backend = backend;
                self.remake_gpu(event_loop);
            }
            UiEvent::QuickTerminalKey(key) => self.set_quick_terminal_key(key),
            UiEvent::TermDirty => self.term_dirty(),
            UiEvent::RescueWritten(outcome) => {
                // An earlier write that ends late leaves the process to the latest one.
                if self.rescue.written(outcome) && self.rescue_then_end {
                    event_loop.exit();
                }
                self.redraw_all();
            }
            UiEvent::CoreFailed => self.core_failed(event_loop),
            UiEvent::Exit => event_loop.exit(),
            #[cfg(feature = "test-hooks")]
            UiEvent::Report(reply) => {
                let _ = reply.send(self.window_report());
            }
            #[cfg(feature = "test-hooks")]
            UiEvent::TestKey(key) => {
                if let Some(id) = self.windows.first().map(|window| window.id()) {
                    self.key_input(event_loop, id, *key);
                }
            }
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::RedrawRequested => self.redraw(event_loop, id),
            WindowEvent::KeyboardInput {
                event, is_synthetic, ..
            } => {
                // winit synthesizes presses on focus gain for keys held in another window.
                if !is_synthetic {
                    self.key(event_loop, id, &event);
                }
            }
            WindowEvent::Ime(ime) => self.ime(id, ime),
            WindowEvent::DroppedFile(path) => {
                if let Some(window) = self.windows.get(id)
                    && let Some(frame) = window.frame
                {
                    self.dropped_files
                        .entry((frame, window.spec.attachment))
                        .or_default()
                        .push(path);
                }
            }
            WindowEvent::ModifiersChanged(modifiers) => self.input.set_modifiers(modifiers),
            WindowEvent::MouseInput {
                state,
                button: MouseButton::Left,
                ..
            } => {
                if let Some(window) = self.windows.get_mut(id) {
                    window.left_button(state.is_pressed());
                }
                self.pointer(id, event);
            }
            WindowEvent::CursorMoved { .. }
            | WindowEvent::CursorLeft { .. }
            | WindowEvent::MouseInput { .. }
            | WindowEvent::MouseWheel { .. } => self.pointer(id, event),
            WindowEvent::Resized(size) => self.resized(id, (size.width, size.height)),
            WindowEvent::Moved(_) => self.follow_display(event_loop, id),
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => self.scale_changed(id, scale_factor),
            WindowEvent::Focused(focused) => {
                if let Some(window) = self.windows.get_mut(id) {
                    window.focus_changed(focused);
                }
                self.focused(id, focused);
            }
            WindowEvent::Occluded(occluded) => self.occluded(id, occluded),
            WindowEvent::CloseRequested => self.close_requested(event_loop, id),
            WindowEvent::Destroyed => self.destroyed(event_loop, id),
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let now = Instant::now();
        if self.startup.deadline_reached(now) {
            if defaults_at_deadline(self.first_window, self.startup.config().is_some()) {
                tracing::warn!(target: "ned_ui", "no early configuration by the first-frame deadline; using defaults");
                self.configure(EarlyConfig::default());
                self.create_first_window(event_loop);
            }
            self.redraw_all();
        }
        if self.windows.is_empty() && self.first_window == FirstWindow::Skipped {
            self.bring_up(event_loop, false);
        }
        self.flush_ime();
        if !self.dropped_files.is_empty() {
            for ((frame, attachment), paths) in std::mem::take(&mut self.dropped_files) {
                self.send_unnumbered(UiMsg::Lifecycle(LifecycleEvent::DroppedFiles {
                    frame,
                    attachment,
                    paths,
                }));
            }
        }
        self.follow_untaken(event_loop, now);
        self.retry_due(now);
        if self.device_failed() {
            self.remake_gpu(event_loop);
        } else {
            self.gpu_retry_at = None;
        }
        self.raises_due(now);
        for window in self.windows.iter_mut() {
            if let Some(resize) = window.pending_resize.take() {
                self.sender.send(resize);
            }
            let ready = window.backdrop_ready(&self.sender, now);
            if ready {
                window.reveal_due(now);
            }
            // A pending first commit delays showing the panel. Hiding can always proceed.
            if let Some(spec) = window.spec.quick
                && (!spec.shown || (ready && window.target.is_some()))
                && !window.quick.follow(&window.window, Some(spec), now)
            {
                window.quick.step(&window.window, now);
            }
        }
        self.show_terminals();
        self.terminals_due(now);
        self.check_rescue(now);
        let polls = self.follow_presentations();
        let wake = [
            self.startup.wake_at(now),
            self.gpu_retry_at,
            polls.then(|| now + PRESENTATION_POLL),
            self.windows.iter().filter_map(|w| w.recovery.retry_at).min(),
            self.windows.iter().filter_map(|w| w.pace_at).min(),
            self.windows.iter().filter_map(|w| w.raise_wait).min(),
            self.windows
                .iter()
                .filter_map(|w| w.veil)
                .filter(|at| *at > now)
                .min(),
            self.windows.iter().filter_map(|w| w.backdrop_deadline).min(),
            self.windows.iter().filter_map(|w| w.quick.wake_at(now)).min(),
            self.terms_wake(now),
            self.rescue.wake_at(),
            self.untaken.map(|(at, _)| at + FOLLOW_AFTER),
        ]
        .into_iter()
        .flatten()
        .min();
        event_loop.set_control_flow(match wake {
            Some(at) => ControlFlow::WaitUntil(at),
            None => ControlFlow::Wait,
        });
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        // Drop the clipboard and surfaces before the windows. The Wayland connection must
        // outlive all its proxies.
        if let Some(clipboard) = self.clipboard.take() {
            clipboard.stop();
        }
        for window in self.windows.iter_mut() {
            drop(window.take_target());
        }
        self.renderer = None;
        self.gpu = None;
        for window in self.windows.drain() {
            drop(window);
        }
        #[cfg(debug_assertions)]
        tracing::debug!(
            target: "ned_ui",
            inline_drops = feed::inline_drops(),
            "snapshots whose last reference the UI thread held when it let go"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{frame, frame_id};

    pub(super) fn input_feed() -> (ned_display::Publisher, SnapshotFeed) {
        let (publisher, subscriber) =
            ned_display::publish_channel(Default::default(), Arc::new(|| {}), Arc::new(|| {}));
        (publisher, SnapshotFeed::new(subscriber))
    }

    #[test]
    fn a_frame_waiting_for_a_free_worker_wakes_for_another_frames_picture() {
        let mut view = crate::test_support::view(1);
        let ned_display::ViewContent::Text(text) = &mut view.content else {
            panic!("a text view");
        };
        text.images.push(ned_display::Image {
            id: ImageId(5),
            rect: view.geom.rect,
            fit: Default::default(),
        });
        let waiting = frame(frame_id(2), vec![Arc::new(view)]);
        assert!(image_wakes_frame(&waiting, ImageId(1), true));
        assert!(!image_wakes_frame(&waiting, ImageId(1), false));
        assert!(image_wakes_frame(&waiting, ImageId(5), false));
    }

    #[test]
    fn a_failed_loop_is_a_lost_display_and_the_ui_s_own_exit_is_not() {
        assert_eq!(
            lost_display(&Ok(())),
            None,
            "UiHandle::exit, the rescue overlay's quit"
        );
        assert!(
            lost_display(&Err(EventLoopError::ExitFailure(32)))
                .is_some_and(|why| why.contains("display connection failed")),
            "a broken Wayland connection"
        );
        assert_eq!(lost_display(&Err(EventLoopError::RecreationAttempt)), None);
    }

    #[test]
    fn a_core_that_fails_without_a_window_has_its_work_written_at_once() {
        assert_eq!(CoreGone::of(0, [true]), CoreGone::End);
        assert_eq!(CoreGone::of(0, []), CoreGone::End);
        assert_eq!(
            CoreGone::of(2, [false, true]),
            CoreGone::Offer,
            "the overlay asks"
        );
        assert_eq!(
            CoreGone::of(2, []),
            CoreGone::WriteAndEnd,
            "a server with every frame parked, or a daemon: no window would ever show the overlay"
        );
        assert_eq!(
            CoreGone::of(2, [false]),
            CoreGone::WriteAndEnd,
            "only a hidden quick terminal, whose key goes to the dead core"
        );
    }
}
