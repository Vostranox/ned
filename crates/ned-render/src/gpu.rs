// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! GPU devices and window surfaces. Prefer the GPU driving the display to avoid copying
//! each frame between adapters. macOS requires surface creation on the main thread.

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use ned_base::budget::{self, SpanId};
use ned_base::{ErrorKind, Kinded};
use ned_display::RenderBackend;
use ned_platform::gui::display::{self, AdapterId};
use ned_platform::gui::presentation::{self, Clock, Shown};
use ned_platform::gui::surface::{self, AlphaMode, PixelFormat, SurfaceCaps};

use crate::frame::Renderer;

#[derive(Debug, thiserror::Error)]
pub enum GpuError {
    #[error("no GPU adapter: {0}")]
    NoAdapter(String),
    #[error("cannot create the GPU device: {0}")]
    Device(String),
    #[error("cannot set up the window surface: {0}")]
    Surface(String),
    #[error("a GPU operation failed: {0}")]
    Operation(String),
}

impl Kinded for GpuError {
    fn kind(&self) -> ErrorKind {
        match self {
            GpuError::NoAdapter(_) => ErrorKind::Unsupported,
            GpuError::Device(_) | GpuError::Surface(_) | GpuError::Operation(_) => ErrorKind::Internal,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdapterSummary {
    pub name: String,
    pub backend: String,
    pub driver: String,
    pub software: bool,
}

impl fmt::Display for AdapterSummary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}, {}", self.name, self.backend)?;
        if !self.driver.is_empty() {
            write!(f, ", {}", self.driver)?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default)]
struct ErrorLog {
    first: Arc<Mutex<Option<String>>>,
    lost: Arc<AtomicBool>,
}

impl ErrorLog {
    /// Makes `device` log its errors and keep them here instead of panicking.
    fn install(&self, device: &wgpu::Device) {
        let lost = Arc::clone(&self.lost);
        device.set_device_lost_callback(move |_, _| lost.store(true, Ordering::Relaxed));
        let log = Arc::clone(&self.first);
        device.on_uncaptured_error(Arc::new(move |error: wgpu::Error| {
            tracing::error!(target: "ned_render", %error, "GPU error");
            log.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get_or_insert_with(|| error.to_string());
        }));
    }

    fn take(&self) -> Option<String> {
        self.first.lock().unwrap_or_else(PoisonError::into_inner).take()
    }
}

pub struct Gpu {
    instance: wgpu::Instance,
    adapter: wgpu::Adapter,
    pub(crate) device: wgpu::Device,
    pub(crate) queue: wgpu::Queue,
    summary: AdapterSummary,
    errors: ErrorLog,
    backend: RenderBackend,
    refused: Option<String>,
    id: AdapterId,
    listed: Option<Vec<AdapterId>>,
}

impl fmt::Debug for Gpu {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Gpu")
            .field("adapter", &self.summary)
            .field("backend", &self.backend)
            .field("refused", &self.refused)
            .finish_non_exhaustive()
    }
}

impl Gpu {
    /// Device creation blocks but needs no window. If the requested backend fails, try `auto`
    /// and keep the original error in [`Gpu::refused`].
    pub fn init(backend: RenderBackend) -> Result<Gpu, GpuError> {
        Self::init_on(backend, &display::display_adapters())
    }

    pub fn init_for(backend: RenderBackend, display: AdapterId) -> Result<Gpu, GpuError> {
        Self::init_on(backend, &[display])
    }

    /// Also true if the instance listed no matching adapter, since recreating the device can't help.
    pub fn drives(&self, display: AdapterId) -> bool {
        runs_on(self.id, self.listed.as_deref(), display)
    }

    fn init_on(backend: RenderBackend, displays: &[AdapterId]) -> Result<Gpu, GpuError> {
        let request = |backend| {
            Self::request(
                wgpu::Instance::new(instance_descriptor(backend)),
                false,
                None,
                displays,
            )
        };
        let auto = || match native_first() {
            Some(native) => prefer_hardware(
                request(native),
                |gpu| gpu.summary.software,
                |native_gave| {
                    let backend = native.name();
                    match native_gave {
                        Err(err) => {
                            tracing::info!(target: "ned_render", backend, %err, "no device on the native backend")
                        }
                        Ok(gpu) => tracing::info!(target: "ned_render", backend, adapter = %gpu.summary.name,
                            "a software adapter on the native backend; asking the primary backends"),
                    }
                    request(RenderBackend::Auto)
                },
            ),
            None => request(RenderBackend::Auto),
        };
        let made = if backend == RenderBackend::Auto {
            auto()
        } else {
            request(backend)
        };
        let (mut gpu, refused) = match made {
            Err(err) if backend != RenderBackend::Auto => {
                tracing::warn!(target: "ned_render", backend = backend.name(), %err, "falling back to auto");
                (auto()?, Some(err.to_string()))
            }
            made => (made?, None),
        };
        gpu.backend = backend;
        gpu.refused = refused;
        Ok(gpu)
    }

    /// Prefer software rendering for PNG goldens, falling back to the default adapter.
    pub fn offscreen() -> Result<Gpu, GpuError> {
        // Share the instance to avoid probing every Vulkan driver twice.
        let instance = wgpu::Instance::new(instance_descriptor(RenderBackend::Auto));
        Self::request(instance.clone(), true, None, &[])
            .or_else(|_| Self::request(instance, false, None, &[]))
    }

    fn surface_replacement(
        &self,
        supported: bool,
        request: impl FnOnce(wgpu::Instance) -> Result<Gpu, GpuError>,
    ) -> Result<Option<Gpu>, GpuError> {
        if supported {
            return Ok(None);
        }
        tracing::warn!(target: "ned_render", adapter = %self.summary.name, "adapter cannot present; choosing another");
        let mut other = request(self.instance.clone())?;
        // An adapter change shouldn't erase the original backend failure.
        other.backend = self.backend;
        other.refused.clone_from(&self.refused);
        Ok(Some(other))
    }

    pub fn adapter(&self) -> &AdapterSummary {
        &self.summary
    }

    /// The requested backend, even after fallback to `auto`.
    pub fn backend(&self) -> RenderBackend {
        self.backend
    }

    pub fn refused(&self) -> Option<&str> {
        self.refused.as_deref()
    }

    /// Takes the first uncaught error. The corresponding GPU work may have been skipped.
    pub fn take_error(&self) -> Option<GpuError> {
        self.errors.take().map(GpuError::Operation)
    }

    /// Unlike an uncaptured error, device loss is permanent.
    pub fn lost(&self) -> bool {
        self.errors.lost.load(Ordering::Relaxed)
    }

    pub fn dual_source_blending(&self) -> bool {
        self.device
            .features()
            .contains(wgpu::Features::DUAL_SOURCE_BLENDING)
    }

    pub(crate) fn max_side(&self) -> u32 {
        self.device.limits().max_texture_dimension_2d
    }

    fn fit_size(&self, size: (u32, u32)) -> (u32, u32) {
        let max = self.max_side();
        (size.0.max(1).min(max), size.1.max(1).min(max))
    }

    fn request(
        instance: wgpu::Instance,
        software: bool,
        surface: Option<&wgpu::Surface<'_>>,
        displays: &[AdapterId],
    ) -> Result<Gpu, GpuError> {
        let (shown, listed) = if software || displays.is_empty() {
            (None, None)
        } else {
            let adapters: Vec<wgpu::Adapter> =
                pollster::block_on(instance.enumerate_adapters(wgpu::Backends::all()))
                    .into_iter()
                    .filter(|a| a.get_info().device_type != wgpu::DeviceType::Cpu)
                    .filter(|a| surface.is_none_or(|s| a.is_surface_supported(s)))
                    .collect();
            let ids: Vec<(AdapterId, bool)> = adapters
                .iter()
                .map(|a| {
                    let info = a.get_info();
                    (
                        adapter_id(&info),
                        info.device_type == wgpu::DeviceType::IntegratedGpu,
                    )
                })
                .collect();
            let shown = display::pick(&ids, displays).map(|i| adapters[i].clone());
            (shown, Some(ids.into_iter().map(|(id, _)| id).collect()))
        };
        let adapter = match shown {
            Some(adapter) => adapter,
            None => pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                // Keep a discrete GPU asleep unless it drives the display.
                power_preference: wgpu::PowerPreference::LowPower,
                force_fallback_adapter: software,
                compatible_surface: surface,
                apply_limit_buckets: false,
            }))
            .map_err(|e| GpuError::NoAdapter(e.to_string()))?,
        };
        // Timestamp queries cost nothing when unused. LCD text needs dual-source blending.
        let features =
            adapter.features() & (wgpu::Features::TIMESTAMP_QUERY | wgpu::Features::DUAL_SOURCE_BLENDING);
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("ned"),
            required_features: features,
            required_limits: wgpu::Limits::default().using_resolution(adapter.limits()),
            experimental_features: wgpu::ExperimentalFeatures::disabled(),
            memory_hints: wgpu::MemoryHints::MemoryUsage,
            trace: wgpu::Trace::Off,
        }))
        .map_err(|e| GpuError::Device(e.to_string()))?;
        let errors = ErrorLog::default();
        errors.install(&device);
        let info = adapter.get_info();
        let summary = AdapterSummary {
            name: info.name.clone(),
            backend: format!("{:?}", info.backend),
            driver: [info.driver.as_str(), info.driver_info.as_str()]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(", "),
            software: info.device_type == wgpu::DeviceType::Cpu,
        };
        let id = adapter_id(&info);
        // The driver watch drops a cached Vulkan driver if this reports the wrong GPU.
        let drives = (!displays.is_empty()).then(|| displays.contains(&id));
        tracing::info!(target: "ned_render", adapter = %summary.name, backend = %summary.backend, driver = %summary.driver, drives, "gpu ready");
        Ok(Gpu {
            instance,
            adapter,
            device,
            queue,
            summary,
            errors,
            backend: RenderBackend::Auto,
            refused: None,
            id,
            listed,
        })
    }
}

fn runs_on(id: AdapterId, listed: Option<&[AdapterId]>, display: AdapterId) -> bool {
    id == display || listed.is_some_and(|ids| !ids.contains(&display))
}

fn adapter_id(info: &wgpu::AdapterInfo) -> AdapterId {
    AdapterId {
        vendor: info.vendor,
        device: info.device,
    }
}

/// wgpu lists Vulkan before DX12. Request DX12 separately so Windows gets a DirectComposition
/// swapchain that supports translucency.
fn native_first() -> Option<RenderBackend> {
    match ned_platform::gpu::BACKENDS {
        [native, _, ..] => RenderBackend::from_name(native),
        _ => None,
    }
}

/// DX12 can offer only WARP. Keep it as fallback while looking for hardware on other backends.
fn prefer_hardware<G, E>(
    native: Result<G, E>,
    software: impl Fn(&G) -> bool,
    primary: impl FnOnce(&Result<G, E>) -> Result<G, E>,
) -> Result<G, E> {
    if native.as_ref().is_ok_and(|gpu| !software(gpu)) {
        return native;
    }
    match (primary(&native), native) {
        (Ok(other), Ok(soft)) => Ok(if software(&other) { soft } else { other }),
        (Err(_), Ok(soft)) => Ok(soft),
        (other, Err(_)) => other,
    }
}

/// Exclude GL to avoid EGL startup costs.
fn backends(backend: RenderBackend) -> wgpu::Backends {
    match backend {
        RenderBackend::Auto => wgpu::Backends::PRIMARY,
        RenderBackend::Vulkan => wgpu::Backends::VULKAN,
        RenderBackend::Dx12 => wgpu::Backends::DX12,
        RenderBackend::Metal => wgpu::Backends::METAL,
    }
}

/// Keep driver validation opt-in even for debug builds. It slows startup and can crash the
/// Vulkan loader during concurrent device creation. wgpu still validates API calls.
/// FXC ships with Windows. The HWND swapchain supports RenderDoc but only opaque alpha.
fn instance_descriptor(backend: RenderBackend) -> wgpu::InstanceDescriptor {
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    descriptor.backends = backends(backend);
    descriptor.flags = wgpu::InstanceFlags::VALIDATION_INDIRECT_CALL.with_env();
    let dx12 = &mut descriptor.backend_options.dx12;
    // FXC avoids searching PATH for a DXC library.
    dx12.shader_compiler = wgpu::Dx12Compiler::Fxc;
    dx12.presentation_system = wgpu::Dx12SwapchainKind::DxgiFromVisual.with_env();
    descriptor
}

/// Prefer unorm without sRGB conversion so blending happens in sRGB space.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TargetFormat(pub(crate) wgpu::TextureFormat);

impl TargetFormat {
    /// The format of offscreen targets, which PNG readback expects.
    pub const OFFSCREEN: TargetFormat = TargetFormat(wgpu::TextureFormat::Rgba8Unorm);

    /// Assume BGRA when building pipelines before the first window. Rebuild if its format differs.
    pub const SURFACE: TargetFormat = TargetFormat(wgpu::TextureFormat::Bgra8Unorm);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Presented {
    Shown,
    /// No image was available (a timeout, an occluded window); try again later.
    Skipped,
    /// The surface was out of date and has been configured again; draw again.
    Reconfigured,
    /// The platform lost the surface: [`WindowTarget::recreate`] makes a new one.
    Lost,
}

pub struct WindowTarget {
    surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    clear_opacity: f32,
    pacing: Pacing,
    clock: Option<Clock>,
    presents: u64,
    tearing: bool,
}

impl fmt::Debug for WindowTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WindowTarget")
            .field("format", &self.config.format)
            .field("size", &(self.config.width, self.config.height))
            .field("alpha", &self.config.alpha_mode)
            .finish_non_exhaustive()
    }
}

impl WindowTarget {
    /// May replace `gpu` if the current adapter cannot present to this window.
    pub fn new<W>(gpu: &mut Gpu, window: W, size: (u32, u32), opacity: f32) -> Result<WindowTarget, GpuError>
    where
        W: wgpu::DisplayAndWindowHandle + 'static,
    {
        let (target, replacement) = Self::for_renderer(gpu, window, size, opacity)?;
        if let Some(device) = replacement {
            *gpu = device;
        }
        Ok(target)
    }

    /// If a replacement device is returned, rebuild all surfaces on it before drawing.
    pub fn for_renderer<W>(
        gpu: &Gpu,
        window: W,
        size: (u32, u32),
        opacity: f32,
    ) -> Result<(WindowTarget, Option<Gpu>), GpuError>
    where
        W: wgpu::DisplayAndWindowHandle + 'static,
    {
        let shown_by = display::window_adapter(&window);
        let frame_callbacks = paced_by_frame_callbacks(&window);
        let surface = gpu
            .instance
            .create_surface(window)
            .map_err(|e| GpuError::Surface(e.to_string()))?;
        let replacement =
            gpu.surface_replacement(gpu.adapter.is_surface_supported(&surface), |instance| {
                Gpu::request(
                    instance,
                    false,
                    Some(&surface),
                    &shown_by.map_or_else(display::display_adapters, |id| vec![id]),
                )
            })?;
        let gpu = replacement.as_ref().unwrap_or(gpu);
        let caps = surface.get_capabilities(&gpu.adapter);
        let pacing = Pacing::of(gpu, frame_callbacks);
        let setup = surface_setup(&caps, gpu.fit_size(size), opacity, pacing)?;
        pacing.configure(&surface, gpu, &setup.config);
        Ok((
            WindowTarget {
                surface,
                config: setup.config,
                clear_opacity: setup.clear_opacity,
                pacing,
                clock: None,
                presents: 0,
                tearing: false,
            },
            replacement,
        ))
    }

    pub fn supported_by(&self, gpu: &Gpu) -> bool {
        gpu.adapter.is_surface_supported(&self.surface)
    }

    /// DX12 `ResizeBuffers` preserves the alpha mode, so replace its swapchain. On macOS reuse
    /// the surface or the old `CAMetalLayer` stays visible behind the translucent one.
    /// On error the window has no surface.
    pub fn set_opacity<W>(self, gpu: &Gpu, window: W, opacity: f32) -> Result<WindowTarget, GpuError>
    where
        W: wgpu::DisplayAndWindowHandle + 'static,
    {
        let WindowTarget {
            surface,
            config,
            pacing,
            presents,
            clock,
            ..
        } = self;
        let surface = if gpu.adapter.get_info().backend == wgpu::Backend::Dx12 {
            drop(surface);
            gpu.instance
                .create_surface(window)
                .map_err(|e| GpuError::Surface(e.to_string()))?
        } else {
            surface
        };
        let caps = surface.get_capabilities(&gpu.adapter);
        let setup = opacity_setup(&config, &caps, opacity, pacing)?;
        pacing.configure(&surface, gpu, &setup.config);
        Ok(WindowTarget {
            surface,
            config: setup.config,
            clear_opacity: setup.clear_opacity,
            pacing,
            clock: if pacing == Pacing::Metal { clock } else { None },
            presents,
            tearing: false,
        })
    }

    /// Drop the old swapchain first. Metal must reuse the layer as in [`Self::set_opacity`].
    /// Keep the configuration required by the pipelines. On error the window has no surface.
    pub fn recreate<W>(self, gpu: &Gpu, window: W) -> Result<WindowTarget, GpuError>
    where
        W: wgpu::DisplayAndWindowHandle + 'static,
    {
        if gpu.adapter.get_info().backend == wgpu::Backend::Metal {
            self.pacing.configure(&self.surface, gpu, &self.config);
            return Ok(self);
        }
        let WindowTarget {
            surface,
            config,
            clear_opacity,
            pacing,
            presents,
            tearing,
            ..
        } = self;
        drop(surface);
        let surface = gpu
            .instance
            .create_surface(window)
            .map_err(|e| GpuError::Surface(e.to_string()))?;
        let caps = surface.get_capabilities(&gpu.adapter);
        if !caps.formats.contains(&config.format)
            || !caps.alpha_modes.contains(&config.alpha_mode)
            || !caps.present_modes.contains(&config.present_mode)
        {
            return Err(GpuError::Surface(format!(
                "the new surface does not offer {:?} with {:?} alpha, presented {:?}",
                config.format, config.alpha_mode, config.present_mode
            )));
        }
        pacing.configure(&surface, gpu, &config);
        Ok(WindowTarget {
            surface,
            config,
            clear_opacity,
            pacing,
            clock: None,
            presents,
            tearing,
        })
    }

    pub fn format(&self) -> TargetFormat {
        TargetFormat(self.config.format)
    }

    /// The configured size in physical pixels.
    pub fn size(&self) -> (u32, u32) {
        (self.config.width, self.config.height)
    }

    /// Changes only the clear alpha when a configured translucent swapchain can keep its alpha mode.
    pub fn update_translucent_opacity(&mut self, opacity: f32) -> bool {
        if self.opaque() || opacity >= 1.0 {
            return false;
        }
        self.clear_opacity = opacity;
        true
    }

    pub fn opaque(&self) -> bool {
        cleared_opaque(self.clear_opacity)
    }

    /// Metal schedules the drawable immediately even with display sync. Acquisition blocks
    /// when both drawables are in use.
    pub fn presents_at_once(&self) -> bool {
        self.pacing == Pacing::Metal
            || matches!(
                self.config.present_mode,
                wgpu::PresentMode::Mailbox | wgpu::PresentMode::Immediate
            )
    }

    /// Wayland frame callbacks pace even Mailbox and Immediate. On DXGI the caller must pace
    /// background frames in these modes.
    pub fn waits_for_display(&self) -> bool {
        self.pacing == Pacing::FrameCallbacks || self.config.present_mode == wgpu::PresentMode::Fifo
    }

    /// Whether `render.tearing` requests mid-refresh presentation, even if the surface lacks Immediate.
    pub fn tearing(&self) -> bool {
        self.tearing
    }

    pub fn set_tearing(&mut self, gpu: &Gpu, on: bool) {
        self.tearing = on;
        let caps = self.surface.get_capabilities(&gpu.adapter);
        let (mode, latency) = present_mode(&caps, self.pacing, on, 1);
        if (mode, latency)
            != (
                self.config.present_mode,
                self.config.desired_maximum_frame_latency,
            )
        {
            tracing::debug!(target: "ned_render", ?mode, offered = ?caps.present_modes, "present mode");
            (
                self.config.present_mode,
                self.config.desired_maximum_frame_latency,
            ) = (mode, latency);
            self.pacing.configure(&self.surface, gpu, &self.config);
        }
    }

    pub fn resize(&mut self, gpu: &Gpu, size: (u32, u32)) {
        (self.config.width, self.config.height) = gpu.fit_size(size);
        self.pacing.configure(&self.surface, gpu, &self.config);
    }

    /// Call winit's `pre_present_notify` after submission and before presenting so Wayland can
    /// throttle frames through compositor callbacks.
    pub fn present(&mut self, gpu: &Gpu, renderer: &mut Renderer, pre_present: impl FnOnce()) -> Presented {
        let acquired = {
            let _span = budget::span(SpanId::UiAcquire);
            self.surface.get_current_texture()
        };
        let (frame, suboptimal) = match acquired {
            wgpu::CurrentSurfaceTexture::Success(frame) => (frame, false),
            wgpu::CurrentSurfaceTexture::Suboptimal(frame) => (frame, true),
            // A validation error here (logged by the device) means the surface lost its configuration.
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Validation => {
                self.pacing.configure(&self.surface, gpu, &self.config);
                return Presented::Reconfigured;
            }
            wgpu::CurrentSurfaceTexture::Lost => return Presented::Lost,
            wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => {
                return Presented::Skipped;
            }
        };
        {
            let _span = budget::span(SpanId::UiSubmit);
            let view = frame.texture.create_view(&wgpu::TextureViewDescriptor::default());
            let mut encoder = gpu
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("ned.frame"),
                });
            renderer.encode(&mut encoder, &view, self.clear_opacity);
            renderer.submit(gpu, encoder);
        }
        self.presents += 1;
        {
            let _span = budget::span(SpanId::UiPresent);
            pre_present();
            if let Some(clock) = &mut self.clock {
                clock.presenting(self.presents);
            }
            gpu.queue.present(frame);
        }
        if let Some(clock) = &mut self.clock {
            clock.presented(self.presents, hal_surface(&self.surface).as_deref());
        }
        // A suboptimal image is still presentable. Reconfigure only after showing it.
        if suboptimal {
            self.pacing.configure(&self.surface, gpu, &self.config);
        }
        Presented::Shown
    }

    /// Request presentation timing again after replacing the surface.
    pub fn time_presents(
        &mut self,
        window: &(impl wgpu::rwh::HasDisplayHandle + wgpu::rwh::HasWindowHandle),
    ) {
        let clock = Clock::of(window, hal_surface(&self.surface).as_deref());
        self.clock = clock.available().then_some(clock);
    }

    pub fn timed(&self) -> bool {
        self.clock.is_some()
    }

    pub fn native_surface(&self) -> Option<impl std::ops::Deref<Target = presentation::HalSurface> + '_> {
        // SAFETY: callers borrow the surface and retain only OS-owned references to its swapchain.
        #[allow(unsafe_code, reason = "read-only access to wgpu's native surface")]
        unsafe {
            self.surface.as_hal::<presentation::Hal>()
        }
    }

    /// The first presented frame is numbered 1.
    pub fn presents(&self) -> u64 {
        self.presents
    }

    /// Reports since the last call, oldest first. Requires [`Self::time_presents`].
    pub fn presentations(&mut self) -> Vec<Shown> {
        let Some(clock) = &mut self.clock else {
            return Vec::new();
        };
        clock.take(hal_surface(&self.surface).as_deref())
    }

    pub fn polls_presentations(&self) -> bool {
        self.clock.as_ref().is_some_and(Clock::polls)
    }
}

#[allow(unsafe_code, reason = "wgpu's native surface access")]
fn hal_surface<'a>(
    surface: &'a wgpu::Surface<'_>,
) -> Option<impl std::ops::Deref<Target = presentation::HalSurface> + 'a> {
    // SAFETY: callers leave the native surface owned by wgpu. The guard is dropped before the
    // next configure, acquisition or present.
    unsafe { surface.as_hal::<presentation::Hal>() }
}

#[derive(Debug)]
struct SurfaceSetup {
    config: wgpu::SurfaceConfiguration,
    /// A translucent clear on an opaque surface would darken the background.
    clear_opacity: f32,
}

fn cleared_opaque(clear_opacity: f32) -> bool {
    clear_opacity >= 1.0
}

/// Three images let acquisition proceed with one on screen and one queued.
const MAILBOX_FRAME_LATENCY: u32 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pacing {
    FrameCallbacks,
    /// DXGI Mailbox uses sync interval zero without tearing. Only the newest frame needs to wait
    /// for the next refresh.
    Dxgi,
    Metal,
    Fifo,
}

impl Pacing {
    fn configure(self, surface: &wgpu::Surface<'_>, gpu: &Gpu, config: &wgpu::SurfaceConfiguration) {
        surface.configure(&gpu.device, config);
        if self == Pacing::Metal
            && let Some(hal) = hal_surface(surface)
        {
            presentation::configured(
                &hal,
                config.present_mode == wgpu::PresentMode::Fifo,
                config.desired_maximum_frame_latency,
            );
        }
    }

    fn of(gpu: &Gpu, frame_callbacks: bool) -> Pacing {
        if frame_callbacks {
            Pacing::FrameCallbacks
        } else {
            match gpu.adapter.get_info().backend {
                wgpu::Backend::Dx12 => Pacing::Dxgi,
                wgpu::Backend::Metal => Pacing::Metal,
                _ => Pacing::Fifo,
            }
        }
    }
}

fn paced_by_frame_callbacks(window: &impl wgpu::rwh::HasDisplayHandle) -> bool {
    window
        .display_handle()
        .is_ok_and(|display| matches!(display.as_raw(), wgpu::rwh::RawDisplayHandle::Wayland(_)))
}

fn surface_setup(
    caps: &wgpu::SurfaceCapabilities,
    size: (u32, u32),
    opacity: f32,
    pacing: Pacing,
) -> Result<SurfaceSetup, GpuError> {
    let platform_caps = SurfaceCaps {
        formats: caps.formats.iter().map(|f| pixel_format(*f)).collect(),
        alpha_modes: caps.alpha_modes.iter().map(|m| alpha_mode(*m)).collect(),
    };
    let first = caps
        .formats
        .first()
        .copied()
        .ok_or_else(|| GpuError::Surface("the surface offers no format".into()))?;
    let plan = surface::surface_plan(&platform_caps, opacity);
    let (format, alpha_mode) = match plan {
        Some(plan) => (
            caps.formats.get(plan.format).copied().unwrap_or(first),
            wgpu_alpha(plan.alpha),
        ),
        None => {
            tracing::warn!(target: "ned_render", ?first, "no 8-bit unorm surface format; colours may be off");
            (
                first,
                caps.alpha_modes
                    .first()
                    .copied()
                    .unwrap_or(wgpu::CompositeAlphaMode::Auto),
            )
        }
    };
    let translucent = plan.is_some_and(|p| p.translucent);
    tracing::debug!(
        target: "ned_render",
        ?format, ?alpha_mode, offered = ?caps.alpha_modes, translucent, opacity,
        "surface configuration"
    );
    let (present_mode, desired_maximum_frame_latency) =
        present_mode(caps, pacing, false, plan.map_or(1, |p| p.max_frame_latency));
    Ok(SurfaceSetup {
        config: wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            color_space: wgpu::SurfaceColorSpace::Auto,
            width: size.0.max(1),
            height: size.1.max(1),
            present_mode,
            desired_maximum_frame_latency,
            alpha_mode,
            view_formats: Vec::new(),
        },
        clear_opacity: if translucent { opacity } else { 1.0 },
    })
}

fn present_mode(
    caps: &wgpu::SurfaceCapabilities,
    pacing: Pacing,
    tearing: bool,
    fifo_latency: u32,
) -> (wgpu::PresentMode, u32) {
    let offers = |mode| caps.present_modes.contains(&mode);
    if tearing && offers(wgpu::PresentMode::Immediate) {
        return (wgpu::PresentMode::Immediate, 1);
    }
    match pacing {
        Pacing::FrameCallbacks if offers(wgpu::PresentMode::Mailbox) => {
            (wgpu::PresentMode::Mailbox, MAILBOX_FRAME_LATENCY)
        }
        Pacing::Dxgi if offers(wgpu::PresentMode::Mailbox) => (wgpu::PresentMode::Mailbox, 1),
        Pacing::Metal => (wgpu::PresentMode::Fifo, 1),
        _ => (wgpu::PresentMode::Fifo, fifo_latency),
    }
}

/// Keep the format the renderer's pipelines were built for.
fn opacity_setup(
    config: &wgpu::SurfaceConfiguration,
    caps: &wgpu::SurfaceCapabilities,
    opacity: f32,
    pacing: Pacing,
) -> Result<SurfaceSetup, GpuError> {
    let mut setup = surface_setup(caps, (config.width, config.height), opacity, pacing)?;
    if !caps.formats.contains(&config.format) {
        return Err(GpuError::Surface(format!(
            "the surface no longer offers {:?}",
            config.format
        )));
    }
    setup.config.format = config.format;
    Ok(setup)
}

fn pixel_format(format: wgpu::TextureFormat) -> PixelFormat {
    match format {
        wgpu::TextureFormat::Bgra8Unorm => PixelFormat::Bgra8Unorm,
        wgpu::TextureFormat::Rgba8Unorm => PixelFormat::Rgba8Unorm,
        _ => PixelFormat::Other,
    }
}

fn alpha_mode(mode: wgpu::CompositeAlphaMode) -> AlphaMode {
    match mode {
        wgpu::CompositeAlphaMode::Auto => AlphaMode::Auto,
        wgpu::CompositeAlphaMode::Opaque => AlphaMode::Opaque,
        wgpu::CompositeAlphaMode::PreMultiplied => AlphaMode::PreMultiplied,
        wgpu::CompositeAlphaMode::PostMultiplied => AlphaMode::PostMultiplied,
        wgpu::CompositeAlphaMode::Inherit => AlphaMode::Inherit,
    }
}

fn wgpu_alpha(mode: AlphaMode) -> wgpu::CompositeAlphaMode {
    match mode {
        AlphaMode::Auto => wgpu::CompositeAlphaMode::Auto,
        AlphaMode::Opaque => wgpu::CompositeAlphaMode::Opaque,
        AlphaMode::PreMultiplied => wgpu::CompositeAlphaMode::PreMultiplied,
        AlphaMode::PostMultiplied => wgpu::CompositeAlphaMode::PostMultiplied,
        AlphaMode::Inherit => wgpu::CompositeAlphaMode::Inherit,
    }
}

#[cfg(test)]
mod tests {
    use ned_display::{Antialiasing, TextRendering};

    use super::*;

    #[cfg(feature = "offscreen")]
    #[test]
    fn a_surface_requests_a_separate_device_without_losing_the_backend_diagnostic() {
        let shared = crate::offscreen::tests::renderer(128);
        let instance = shared.as_ref().unwrap().gpu().instance.clone();
        let request = |instance| Gpu::request(instance, false, None, &[]);
        let mut active = request(instance).unwrap();
        active.refused = Some("backend unavailable".into());
        let original = active.device.clone();
        assert!(
            active
                .surface_replacement(true, |_| unreachable!())
                .unwrap()
                .is_none()
        );
        let failed = active.surface_replacement(false, |_| Err(GpuError::NoAdapter("missing".into())));
        assert!(failed.is_err());
        assert_eq!(active.refused(), Some("backend unavailable"));
        let replacement = active.surface_replacement(false, request).unwrap().unwrap();
        assert_eq!(active.device, original);
        assert_ne!(replacement.device, original);
        assert_eq!(replacement.refused(), active.refused());
    }

    #[test]
    fn a_device_serves_a_display_no_other_adapter_could() {
        let igpu = AdapterId {
            vendor: 0x8086,
            device: 0x4680,
        };
        let dgpu = AdapterId {
            vendor: 0x10de,
            device: 0x2684,
        };
        assert!(runs_on(dgpu, Some(&[igpu, dgpu]), dgpu));
        assert!(
            !runs_on(igpu, Some(&[igpu, dgpu]), dgpu),
            "another device would cross no adapters"
        );
        // A cached Vulkan driver listed the iGPU alone: a second device would land on it again.
        assert!(runs_on(igpu, Some(&[igpu]), dgpu));
        assert!(
            !runs_on(igpu, None, dgpu),
            "adapters never listed: the display's GPU is asked for"
        );
    }

    fn caps(alpha_modes: Vec<wgpu::CompositeAlphaMode>) -> wgpu::SurfaceCapabilities {
        wgpu::SurfaceCapabilities {
            formats: vec![
                wgpu::TextureFormat::Bgra8UnormSrgb,
                wgpu::TextureFormat::Rgba16Float,
                wgpu::TextureFormat::Bgra8Unorm,
            ],
            format_capabilities: Vec::new(),
            present_modes: vec![wgpu::PresentMode::Mailbox, wgpu::PresentMode::Fifo],
            alpha_modes,
            usages: wgpu::TextureUsages::RENDER_ATTACHMENT,
        }
    }

    type Made = Result<(&'static str, bool), &'static str>;

    fn auto(native: Made, primary: Made) -> (Made, bool) {
        let mut asked = false;
        let made = prefer_hardware(
            native,
            |gpu| gpu.1,
            |_| {
                asked = true;
                primary
            },
        );
        (made, asked)
    }

    #[test]
    fn auto_prefers_a_hardware_adapter_to_the_native_backends_software_one() {
        assert_eq!(
            auto(Ok(("dx12 gpu", false)), Ok(("vulkan gpu", false))),
            (Ok(("dx12 gpu", false)), false)
        );
        assert_eq!(
            auto(Ok(("warp", true)), Ok(("vulkan gpu", false))),
            (Ok(("vulkan gpu", false)), true)
        );
        assert_eq!(
            auto(Ok(("warp", true)), Ok(("warp", true))),
            (Ok(("warp", true)), true)
        );
        assert_eq!(auto(Ok(("warp", true)), Err("none")), (Ok(("warp", true)), true));
        assert_eq!(
            auto(Err("no dx12"), Ok(("vulkan gpu", false))),
            (Ok(("vulkan gpu", false)), true)
        );
        assert_eq!(auto(Err("no dx12"), Err("none")), (Err("none"), true));
    }

    #[test]
    fn tearing_presents_immediately_only_where_offered() {
        use wgpu::PresentMode::{Fifo, Immediate, Mailbox};

        let all = wgpu::SurfaceCapabilities {
            present_modes: vec![Fifo, Mailbox, Immediate],
            ..caps(vec![wgpu::CompositeAlphaMode::Opaque])
        };
        for (pacing, tearing, latency, expected) in [
            (Pacing::Fifo, true, 1, (Immediate, 1)),
            (Pacing::FrameCallbacks, true, 1, (Immediate, 1)),
            (Pacing::Fifo, false, 1, (Fifo, 1)),
            (Pacing::FrameCallbacks, false, 1, (Mailbox, MAILBOX_FRAME_LATENCY)),
            (Pacing::Metal, false, 2, (Fifo, 1)),
            (Pacing::Metal, true, 2, (Immediate, 1)),
            (Pacing::Dxgi, false, 1, (Mailbox, 1)),
        ] {
            assert_eq!(
                present_mode(&all, pacing, tearing, latency),
                expected,
                "{pacing:?}"
            );
        }
        let no_tearing = wgpu::SurfaceCapabilities {
            present_modes: vec![Fifo, Mailbox],
            ..all
        };
        assert_eq!(present_mode(&no_tearing, Pacing::Fifo, true, 1), (Fifo, 1));
        let fifo_only = wgpu::SurfaceCapabilities {
            present_modes: vec![Fifo],
            ..no_tearing
        };
        assert_eq!(present_mode(&fifo_only, Pacing::Dxgi, false, 1), (Fifo, 1));
    }

    #[test]
    fn opacity_changes_apply_in_any_order() {
        let metal = wgpu::SurfaceCapabilities {
            formats: vec![
                wgpu::TextureFormat::Bgra8Unorm,
                wgpu::TextureFormat::Bgra8UnormSrgb,
            ],
            present_modes: vec![wgpu::PresentMode::Fifo],
            ..caps(vec![
                wgpu::CompositeAlphaMode::Opaque,
                wgpu::CompositeAlphaMode::PostMultiplied,
            ])
        };
        for caps in [
            metal,
            caps(vec![
                wgpu::CompositeAlphaMode::Opaque,
                wgpu::CompositeAlphaMode::PreMultiplied,
            ]),
        ] {
            let translucent = caps.alpha_modes[1];
            for (first, steps) in [(0.7, &[1.0, 0.7, 1.0, 0.7][..]), (1.0, &[0.7, 0.5, 1.0][..])] {
                let mut setup = surface_setup(&caps, (800, 600), first, Pacing::Fifo).unwrap();
                assert_eq!(subpixel(&setup), first >= 1.0, "text opened at {first}");
                for &opacity in steps {
                    setup = opacity_setup(&setup.config, &caps, opacity, Pacing::Fifo).unwrap();
                    let opaque = opacity >= 1.0;
                    let alpha = if opaque {
                        wgpu::CompositeAlphaMode::Opaque
                    } else {
                        translucent
                    };
                    assert_eq!(setup.config.alpha_mode, alpha, "at {opacity} after {first}");
                    assert_eq!(setup.clear_opacity, opacity, "cleared at {opacity}");
                    assert_eq!(subpixel(&setup), opaque, "text at {opacity} after {first}");
                    assert_eq!(setup.config.format, wgpu::TextureFormat::Bgra8Unorm);
                    assert_eq!((setup.config.width, setup.config.height), (800, 600));
                }
            }
        }
    }

    fn subpixel(setup: &SurfaceSetup) -> bool {
        let text = TextRendering {
            antialiasing: Antialiasing::Subpixel,
            ..TextRendering::DEFAULT
        };
        crate::glyph::subpixel_text(&text, 1.0, cleared_opaque(setup.clear_opacity), true)
    }

    #[test]
    fn the_platforms_backends_are_those_wgpu_is_built_with() {
        let built = wgpu::Instance::enabled_backend_features() & wgpu::Backends::PRIMARY;
        let platform = ned_platform::gpu::BACKENDS
            .iter()
            .filter_map(|name| RenderBackend::from_name(name))
            .fold(wgpu::Backends::empty(), |all, backend| all | backends(backend));
        assert_eq!(platform, built);
    }

    #[test]
    fn dx12_presents_through_directcomposition() {
        let descriptor = instance_descriptor(RenderBackend::Dx12);
        if std::env::var_os("WGPU_DX12_PRESENTATION_SYSTEM").is_none() {
            assert_eq!(
                descriptor.backend_options.dx12.presentation_system,
                wgpu::Dx12SwapchainKind::DxgiFromVisual
            );
        }
    }
}
