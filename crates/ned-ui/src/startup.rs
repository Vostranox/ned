// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Start the GPU and font workers alongside the core. The first frame waits for startup,
//! fonts and backend until the deadline, then uses whatever snapshot is available.
//! Exiting during GPU initialization can deadlock in the Vulkan loader's destructor.

use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use ned_base::{Role, spawn_named};
use ned_display::{CorePhase, RenderBackend, Rgba};
use ned_platform::fonts::{self, FontError, FontSource};
use ned_platform::gui::display::AdapterId;
use ned_platform::gui::window::WindowOpts;
use ned_render::{FaceRequest, FontConfig, Gpu, GpuError, RasterJob, Rasterizer};
use winit::event_loop::{EventLoopClosed, EventLoopProxy};

use crate::app::UiEvent;
use crate::fonts::{self as live, FontRequest};

pub const FIRST_FRAME_DEADLINE: Duration = Duration::from_millis(400);

pub const GPU_INIT_WAIT: Duration = Duration::from_secs(3);

/// Window creation needs these settings before `init.lua` runs.
#[derive(Clone, Debug, PartialEq)]
pub struct EarlyConfig {
    pub window: WindowOpts,
    pub font: FontConfig,
    /// The theme's default background, cleared to while no frame is drawn.
    pub background: Rgba,
    pub first_frame_deadline: Duration,
    /// The scale factor the ASCII glyphs are pre-rasterized for.
    pub scale_hint: f32,
    pub backend: RenderBackend,
}

impl Default for EarlyConfig {
    fn default() -> Self {
        Self {
            window: WindowOpts::default(),
            font: FontConfig::default(),
            background: Rgba::rgb(0x18, 0x18, 0x18),
            first_frame_deadline: FIRST_FRAME_DEADLINE,
            scale_hint: 1.0,
            backend: RenderBackend::Auto,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum FontSourceChoice {
    #[default]
    System,
    /// Only what a fontconfig file lists: the pinned test fonts (`tests/fonts/fonts.conf`).
    Config(PathBuf),
}

impl FontSourceChoice {
    pub(crate) fn open(&self) -> Result<Box<dyn FontSource>, FontError> {
        match self {
            FontSourceChoice::System => fonts::system_source(),
            FontSourceChoice::Config(path) => fonts::config_source(path),
        }
    }
}

type GpuResult = Box<Result<Gpu, GpuError>>;

/// The channel closes when the worker exits.
type GpuInit = (JoinHandle<()>, Receiver<()>);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GpuStart {
    Now,
    AtFirstIdle,
}

#[derive(Debug)]
enum GpuWorker {
    /// Not started, or to start again: its last device failed while no window needed one.
    Waiting,
    Started(GpuInit),
    /// The UI took the result. A backend or display change can start the worker again.
    Answered,
    Done,
}

#[derive(Debug)]
pub(crate) struct Workers {
    fonts: Sender<FontRequest>,
    glyphs: Sender<GlyphWork>,
    gpu: GpuWorker,
    proxy: EventLoopProxy<UiEvent>,
    late: Sender<GpuResult>,
    late_gpu: Receiver<GpuResult>,
}

impl Workers {
    pub(crate) fn image_waker(&self) -> Arc<dyn Fn(ned_display::ImageId) + Send + Sync> {
        let proxy = self.proxy.clone();
        Arc::new(move |id| {
            let _ = proxy.send_event(UiEvent::ImageReady(id));
        })
    }

    pub fn start(
        proxy: &EventLoopProxy<UiEvent>,
        source: &FontSourceChoice,
        gpu: GpuStart,
    ) -> io::Result<Workers> {
        let (late, late_gpu) = crossbeam_channel::bounded(1);
        let (glyphs_tx, glyphs_rx) = crossbeam_channel::unbounded();
        let (fonts_tx, fonts_rx) = crossbeam_channel::unbounded();
        let mut workers = Workers {
            fonts: fonts_tx,
            glyphs: glyphs_tx,
            gpu: GpuWorker::Waiting,
            proxy: proxy.clone(),
            late,
            late_gpu,
        };
        if gpu == GpuStart::Now {
            workers.start_gpu(RenderBackend::Auto, None)?;
        }
        let (source, font_proxy) = (source.clone(), proxy.clone());
        spawn_named("ned-font-init".to_owned(), Role::Init, move || {
            live::serve(
                || source.open(),
                &fonts_rx,
                |answer| font_proxy.send_event(UiEvent::Fonts(Box::new(answer))).is_ok(),
            );
        })?;
        let glyph_proxy = proxy.clone();
        spawn_named("ned-glyph".to_owned(), Role::Glyph, move || {
            serve_glyphs(&glyphs_rx, &glyph_proxy);
        })?;
        Ok(workers)
    }

    /// Without a display, prefer the primary display's adapter where known.
    pub fn start_gpu(&mut self, backend: RenderBackend, display: Option<AdapterId>) -> io::Result<()> {
        if !matches!(self.gpu, GpuWorker::Waiting | GpuWorker::Answered) {
            return Ok(());
        }
        let (proxy, late) = (self.proxy.clone(), self.late.clone());
        let (ended_tx, ended) = crossbeam_channel::bounded::<()>(0);
        let thread = spawn_named("ned-gpu-init".to_owned(), Role::Init, move || {
            let _ended = ended_tx;
            let gpu = Box::new(match display {
                Some(display) => Gpu::init_for(backend, display),
                None => Gpu::init(backend),
            });
            // If the loop closed, leave the device for the UI thread to drop after joining.
            if let Err(EventLoopClosed(UiEvent::GpuReady(gpu))) = proxy.send_event(UiEvent::GpuReady(gpu)) {
                let _ = late.send(gpu);
            }
        })?;
        self.gpu = GpuWorker::Started((thread, ended));
        Ok(())
    }

    pub fn gpu_waiting(&self) -> bool {
        matches!(self.gpu, GpuWorker::Waiting)
    }

    pub fn gpu_making(&self) -> bool {
        matches!(self.gpu, GpuWorker::Started(_))
    }

    pub fn gpu_answered(&mut self) {
        self.join_gpu_init();
        self.gpu = GpuWorker::Answered;
    }

    /// Retry a failed windowless startup when the next window opens.
    pub fn gpu_failed(&mut self) {
        self.join_gpu_init();
        self.gpu = GpuWorker::Waiting;
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "the UI's last act, bounded: the process must not exit inside the Vulkan loader"
    )]
    pub fn join_gpu_init(&mut self) {
        let GpuWorker::Started((thread, ended)) = std::mem::replace(&mut self.gpu, GpuWorker::Done) else {
            return;
        };
        match ended.recv_timeout(GPU_INIT_WAIT) {
            Err(RecvTimeoutError::Timeout) => {
                tracing::warn!(target: "ned_ui", wait = ?GPU_INIT_WAIT, "ned-gpu-init has not ended; leaving it behind");
                return;
            }
            Ok(()) | Err(RecvTimeoutError::Disconnected) => {
                let _ = thread.join();
            }
        }
        while let Ok(late) = self.late_gpu.try_recv() {
            drop(late);
        }
    }

    pub fn load_fonts(&self, request: FontRequest) {
        // The worker can exit early if the event loop stops accepting replies.
        let _ = self.fonts.send(request);
    }

    pub fn load_faces(&self, faces: Vec<FaceRequest>) {
        if !faces.is_empty() {
            // The worker lives as long as this sender; a send fails only during shutdown.
            let _ = self.glyphs.send(GlyphWork::Faces(faces));
        }
    }

    /// Rasterizing colour emoji on the UI thread would delay frames.
    pub fn rasterize(&self, jobs: Vec<RasterJob>) {
        if !jobs.is_empty() {
            let _ = self.glyphs.send(GlyphWork::Rasters(jobs));
        }
    }
}

impl Drop for Workers {
    fn drop(&mut self) {
        self.join_gpu_init();
    }
}

#[derive(Debug)]
pub(crate) enum GlyphWork {
    Faces(Vec<FaceRequest>),
    Rasters(Vec<RasterJob>),
}

/// Use swash for the pinned test fonts on every platform.
#[expect(
    clippy::disallowed_methods,
    reason = "runs on ned-glyph, which waits for requests; never on the UI thread"
)]
fn serve_glyphs(requests: &Receiver<GlyphWork>, proxy: &EventLoopProxy<UiEvent>) {
    let mut native = Rasterizer::new(true, false);
    let mut portable = None;
    for work in requests.iter() {
        let answer = match work {
            GlyphWork::Faces(faces) => {
                UiEvent::FacesLoaded(faces.into_iter().map(FaceRequest::load).collect())
            }
            GlyphWork::Rasters(jobs) => UiEvent::RastersDone(
                jobs.into_iter()
                    .map(|job| {
                        if job.portable() {
                            job.rasterize(portable.get_or_insert_with(|| Rasterizer::new(true, true)))
                        } else {
                            job.rasterize(&mut native)
                        }
                    })
                    .collect(),
            ),
        };
        if proxy.send_event(answer).is_err() {
            return;
        }
    }
}

#[derive(Debug)]
pub(crate) struct Startup {
    started: Instant,
    config: Option<EarlyConfig>,
    /// The first-frame deadline `init.lua` set, over the configuration's.
    wait: Option<Duration>,
    first_frame: Option<Duration>,
    deadline_passed: bool,
}

impl Startup {
    pub fn new(started: Instant, config: Option<EarlyConfig>) -> Startup {
        Startup {
            started,
            config,
            wait: None,
            first_frame: None,
            deadline_passed: false,
        }
    }

    pub fn config(&self) -> Option<&EarlyConfig> {
        self.config.as_ref()
    }

    /// Takes `config` unless one arrived already: the window exists with the first one.
    pub fn configure(&mut self, config: EarlyConfig) -> bool {
        if self.config.is_some() {
            return false;
        }
        self.config = Some(config);
        true
    }

    pub fn deadline(&self) -> Instant {
        let wait = self.wait.unwrap_or_else(|| {
            self.config
                .as_ref()
                .map_or(FIRST_FRAME_DEADLINE, |c| c.first_frame_deadline)
        });
        self.started + wait
    }

    pub fn set_deadline(&mut self, wait: Duration) {
        if self.first_frame.is_none() && !self.deadline_passed {
            self.wait = Some(wait);
        }
    }

    pub fn may_show(&self, phase: CorePhase, ready: bool, now: Instant) -> bool {
        self.first_frame.is_some() || (phase != CorePhase::Starting && ready) || now >= self.deadline()
    }

    pub fn shown(&mut self, now: Instant) {
        if self.first_frame.is_none() {
            self.first_frame = Some(now.saturating_duration_since(self.started));
        }
    }

    pub fn first_frame(&self) -> Option<Duration> {
        self.first_frame
    }

    /// On the first timeout, a pending window without configuration uses defaults.
    pub fn deadline_reached(&mut self, now: Instant) -> bool {
        if self.deadline_passed || self.first_frame.is_some() || now < self.deadline() {
            return false;
        }
        self.deadline_passed = true;
        true
    }

    pub fn wake_at(&self, now: Instant) -> Option<Instant> {
        let deadline = self.deadline();
        (self.first_frame.is_none() && !self.deadline_passed && deadline > now).then_some(deadline)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_deadline_init_lua_sets_counts_while_the_first_frame_waits() {
        let t0 = Instant::now();
        let mut startup = Startup::new(t0, Some(EarlyConfig::default()));
        startup.set_deadline(Duration::from_millis(1000));
        assert_eq!(startup.deadline(), t0 + Duration::from_millis(1000));
        let past_settings = t0 + Duration::from_millis(500);
        assert!(
            !startup.may_show(CorePhase::Starting, true, past_settings),
            "the longer deadline still waits"
        );
        assert!(!startup.deadline_reached(past_settings));
        assert_eq!(
            startup.wake_at(past_settings),
            Some(t0 + Duration::from_millis(1000))
        );
        startup.set_deadline(Duration::from_millis(100));
        assert!(
            startup.deadline_reached(past_settings),
            "a shorter one is reached at once"
        );
        startup.shown(past_settings);
        startup.set_deadline(Duration::from_millis(5000));
        assert_eq!(
            startup.deadline(),
            t0 + Duration::from_millis(100),
            "a value set after the first frame changes nothing"
        );
    }

    #[test]
    fn the_first_frame_waits_for_the_font_init_lua_chose_until_the_deadline() {
        let t0 = Instant::now();
        let mut startup = Startup::new(t0, Some(EarlyConfig::default()));
        let early = t0 + Duration::from_millis(100);
        assert!(
            !startup.may_show(CorePhase::Running, false, early),
            "the font init.lua chose still loads"
        );
        assert!(startup.may_show(CorePhase::Running, false, t0 + Duration::from_millis(400)));
        startup.shown(early);
        assert!(
            startup.may_show(CorePhase::Running, false, early),
            "later frames draw with the old font until the new one is laid out"
        );
    }
}
