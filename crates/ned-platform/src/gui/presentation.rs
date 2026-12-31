// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Time frames at the display. DXGI reports only the latest frame, so poll while
//! frames are pending. Wayland feedback is tied to the next surface commit.

use std::time::{Duration, Instant};

use raw_window_handle::{HasDisplayHandle, HasWindowHandle};

#[cfg(windows)]
pub type Hal = wgpu_hal::api::Dx12;
#[cfg(target_os = "macos")]
pub type Hal = wgpu_hal::api::Metal;
/// The no-op API never matches a window surface.
#[cfg(not(any(windows, target_os = "macos")))]
pub type Hal = wgpu_hal::api::Noop;

pub type HalSurface = <Hal as wgpu_hal::Api>::Surface;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shown {
    pub frame: u64,
    /// `None` for discarded frames and frames whose presentation time was lost.
    pub at: Option<Instant>,
    pub refresh: Option<Duration>,
    /// Direct scanout without a compositor copy (`ZERO_COPY` on Wayland).
    pub direct: Option<bool>,
}

#[cfg(any(windows, target_os = "macos"))]
const GIVE_UP: Duration = Duration::from_secs(2);

pub struct Clock {
    kind: Kind,
}

enum Kind {
    #[cfg(target_os = "macos")]
    Metal(super::macos::presentation::Stats),
    #[cfg(target_os = "linux")]
    Wayland(Box<wayland::Feedback>),
    #[cfg(windows)]
    Dxgi(super::windows::presentation::Stats),
    #[cfg_attr(
        windows,
        expect(dead_code, reason = "every Windows window reports through DXGI")
    )]
    None,
}

impl Kind {
    #[cfg(target_os = "macos")]
    fn of(_: &(impl HasDisplayHandle + HasWindowHandle), surface: Option<&HalSurface>) -> Kind {
        surface
            .and_then(super::macos::presentation::Stats::of)
            .map_or(Kind::None, Kind::Metal)
    }

    #[cfg(target_os = "linux")]
    fn of(window: &(impl HasDisplayHandle + HasWindowHandle), _: Option<&HalSurface>) -> Kind {
        wayland::Feedback::of(window).map_or(Kind::None, |f| Kind::Wayland(Box::new(f)))
    }

    #[cfg(windows)]
    fn of(_: &(impl HasDisplayHandle + HasWindowHandle), _: Option<&HalSurface>) -> Kind {
        Kind::Dxgi(super::windows::presentation::Stats::default())
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    fn of(_: &(impl HasDisplayHandle + HasWindowHandle), _: Option<&HalSurface>) -> Kind {
        Kind::None
    }
}

impl std::fmt::Debug for Clock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kind = match &self.kind {
            #[cfg(target_os = "macos")]
            Kind::Metal(_) => "metal",
            #[cfg(target_os = "linux")]
            Kind::Wayland(_) => "wayland",
            #[cfg(windows)]
            Kind::Dxgi(_) => "dxgi",
            Kind::None => "none",
        };
        f.debug_struct("Clock").field("kind", &kind).finish()
    }
}

impl Clock {
    pub fn of(window: &(impl HasDisplayHandle + HasWindowHandle), surface: Option<&HalSurface>) -> Clock {
        Clock {
            kind: Kind::of(window, surface),
        }
    }

    pub fn available(&self) -> bool {
        !matches!(self.kind, Kind::None)
    }

    /// Call immediately before present so Wayland feedback tracks the right commit.
    pub fn presenting(&mut self, frame: u64) {
        #[cfg(target_os = "macos")]
        if let Kind::Metal(stats) = &mut self.kind {
            stats.presenting(frame);
        }
        #[cfg(target_os = "linux")]
        if let Kind::Wayland(feedback) = &mut self.kind {
            feedback.ask(frame);
        }
        let _ = frame;
    }

    /// Call just after present so DXGI's last present count still identifies this frame.
    pub fn presented(&mut self, frame: u64, surface: Option<&HalSurface>) {
        #[cfg(windows)]
        if let Kind::Dxgi(stats) = &mut self.kind {
            stats.presented(frame, surface);
        }
        let _ = (frame, surface);
    }

    /// The frames the platform has reported on since the last call, oldest first.
    pub fn take(&mut self, surface: Option<&HalSurface>) -> Vec<Shown> {
        let _ = surface;
        match &mut self.kind {
            #[cfg(target_os = "macos")]
            Kind::Metal(stats) => stats.take(),
            #[cfg(target_os = "linux")]
            Kind::Wayland(feedback) => feedback.take(),
            #[cfg(windows)]
            Kind::Dxgi(stats) => stats.take(surface),
            Kind::None => Vec::new(),
        }
    }

    /// Whether the UI must poll again for pending DXGI statistics or Metal callbacks. Wayland
    /// feedback wakes the event loop itself.
    pub fn polls(&self) -> bool {
        match &self.kind {
            #[cfg(target_os = "macos")]
            Kind::Metal(stats) => stats.waiting(),
            #[cfg(windows)]
            Kind::Dxgi(stats) => stats.waiting(),
            _ => false,
        }
    }
}

/// Completes the native layer configuration after wgpu applied the present mode and frame latency.
pub fn configured(surface: &HalSurface, display_sync: bool, latency: u32) {
    #[cfg(target_os = "macos")]
    {
        let layer = surface.render_layer().lock();
        if layer.presentsWithTransaction() {
            layer.setPresentsWithTransaction(false);
        }
        let sync = layer.displaySyncEnabled();
        let drawables = layer.maximumDrawableCount();
        let transaction = layer.presentsWithTransaction();
        if sync != display_sync || drawables != latency as usize + 1 || transaction {
            tracing::warn!(
                sync,
                drawables,
                transaction,
                "Metal layer did not apply the requested pacing"
            );
        } else {
            tracing::debug!(sync, drawables, transaction, "Metal surface pacing");
        }
    }
    let _ = (surface, display_sync, latency);
}

pub fn desktop_refresh() -> Option<Duration> {
    #[cfg(windows)]
    {
        super::windows::presentation::refresh_period()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Last vblank and refresh period from one DWM timing sample.
pub fn desktop_vblank() -> Option<(Instant, Duration)> {
    #[cfg(windows)]
    {
        super::windows::presentation::vblank()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(crate) fn instant_ago(ago: Duration) -> Option<Instant> {
    Instant::now().checked_sub(ago)
}

#[cfg(any(target_os = "macos", windows))]
pub(crate) fn given_up(at: Instant, now: Instant) -> bool {
    now.saturating_duration_since(at) > GIVE_UP
}

#[cfg(target_os = "linux")]
mod wayland {
    use std::time::Duration;

    use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};
    use wayland_backend::client::{Backend, ObjectId};
    use wayland_client::globals::{GlobalListContents, registry_queue_init};
    use wayland_client::protocol::wl_registry::WlRegistry;
    use wayland_client::protocol::wl_surface::WlSurface;
    use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle};
    use wayland_protocols::wp::presentation_time::client::wp_presentation::{self, WpPresentation};
    use wayland_protocols::wp::presentation_time::client::wp_presentation_feedback::{
        self, Kind as Flags, WpPresentationFeedback,
    };

    use super::{Shown, instant_ago};

    struct Events {
        clock: libc::clockid_t,
        shown: Vec<Shown>,
    }

    pub(super) struct Feedback {
        queue: EventQueue<Events>,
        events: Events,
        presentation: WpPresentation,
        surface: WlSurface,
    }

    impl Feedback {
        #[allow(unsafe_code, reason = "the window's Wayland display and surface, from winit")]
        pub(super) fn of(window: &(impl HasDisplayHandle + HasWindowHandle)) -> Option<Feedback> {
            let display = window.display_handle().ok()?.as_raw();
            let handle = window.window_handle().ok()?.as_raw();
            let (RawDisplayHandle::Wayland(display), RawWindowHandle::Wayland(surface)) = (display, handle)
            else {
                return None;
            };
            // SAFETY: winit's display outlives the window, which outlives this feedback (the window's
            // surface drops it first), and the surface pointer is the window's own `wl_surface`.
            let (backend, id) = unsafe {
                let backend = Backend::from_foreign_display(display.display.as_ptr().cast());
                let id = ObjectId::from_ptr(WlSurface::interface(), surface.surface.as_ptr().cast());
                (backend, id)
            };
            let conn = Connection::from_backend(backend);
            let surface = WlSurface::from_id(&conn, id.ok()?).ok()?;
            let (globals, mut queue) = registry_queue_init::<Events>(&conn).ok()?;
            let presentation = globals
                .bind::<WpPresentation, _, _>(&queue.handle(), 1..=1, ())
                .ok()?;
            let mut events = Events {
                clock: libc::CLOCK_MONOTONIC,
                shown: Vec::new(),
            };
            // The clock id comes as the global is bound.
            queue.roundtrip(&mut events).ok()?;
            Some(Feedback {
                queue,
                events,
                presentation,
                surface,
            })
        }

        pub(super) fn ask(&mut self, frame: u64) {
            self.presentation
                .feedback(&self.surface, &self.queue.handle(), frame);
        }

        /// winit has already read these events from the socket.
        pub(super) fn take(&mut self) -> Vec<Shown> {
            if let Err(err) = self.queue.dispatch_pending(&mut self.events) {
                tracing::debug!(target: "ned_platform", %err, "presentation feedback");
            }
            std::mem::take(&mut self.events.shown)
        }
    }

    impl Drop for Feedback {
        fn drop(&mut self) {
            self.presentation.destroy();
        }
    }

    impl Dispatch<WlRegistry, GlobalListContents> for Events {
        fn event(
            _: &mut Self,
            _: &WlRegistry,
            _: <WlRegistry as Proxy>::Event,
            _: &GlobalListContents,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    impl Dispatch<WpPresentation, ()> for Events {
        fn event(
            events: &mut Self,
            _: &WpPresentation,
            event: wp_presentation::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let wp_presentation::Event::ClockId { clk_id } = event {
                events.clock = libc::clockid_t::try_from(clk_id).unwrap_or(libc::CLOCK_MONOTONIC);
            }
        }
    }

    impl Dispatch<WpPresentationFeedback, u64> for Events {
        fn event(
            events: &mut Self,
            _: &WpPresentationFeedback,
            event: wp_presentation_feedback::Event,
            frame: &u64,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match event {
                wp_presentation_feedback::Event::Presented {
                    tv_sec_hi,
                    tv_sec_lo,
                    tv_nsec,
                    refresh,
                    flags,
                    ..
                } => {
                    let secs = (u64::from(tv_sec_hi) << 32) | u64::from(tv_sec_lo);
                    let at = Duration::new(secs, tv_nsec);
                    let flags = flags.into_result().unwrap_or(Flags::empty());
                    events.shown.push(Shown {
                        frame: *frame,
                        at: now_on(events.clock)
                            .and_then(|now| now.checked_sub(at))
                            .and_then(instant_ago),
                        refresh: (refresh > 0).then(|| Duration::from_nanos(u64::from(refresh))),
                        direct: Some(flags.contains(Flags::ZeroCopy)),
                    });
                }
                wp_presentation_feedback::Event::Discarded => events.shown.push(Shown {
                    frame: *frame,
                    at: None,
                    refresh: None,
                    direct: None,
                }),
                _ => {}
            }
        }
    }

    #[allow(unsafe_code, reason = "clock_gettime into a local")]
    fn now_on(clock: libc::clockid_t) -> Option<Duration> {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `ts` is a valid timespec to write.
        if unsafe { libc::clock_gettime(clock, &raw mut ts) } != 0 {
            return None;
        }
        Some(Duration::new(
            u64::try_from(ts.tv_sec).ok()?,
            u32::try_from(ts.tv_nsec).ok()?,
        ))
    }
}
