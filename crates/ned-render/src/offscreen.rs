// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Render frames to RGBA pixels. Use `Rgba8Unorm` to blend in sRGB space like the preferred
//! `Bgra8Unorm` window surface.

use std::fmt;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use ned_base::{ErrorKind, Kinded};
use ned_display::{FrameSnap, StyleTable};

use crate::font::FontBook;
use crate::frame::Renderer;
use crate::glyph::RasterDone;
use crate::gpu::{Gpu, GpuError, TargetFormat};
use crate::png::{Image, PngError};
use crate::stats::FrameStats;

#[derive(Debug, thiserror::Error)]
pub enum RenderError {
    #[error(transparent)]
    Gpu(#[from] GpuError),
    #[error("the frame has no pixels")]
    Empty,
    #[error("a frame of {} × {} pixels is larger than the GPU can render", .0.0, .0.1)]
    TooLarge((u32, u32)),
    #[error("cannot read the frame back: {0}")]
    Readback(String),
    #[error(transparent)]
    Image(#[from] PngError),
}

impl Kinded for RenderError {
    fn kind(&self) -> ErrorKind {
        match self {
            RenderError::Gpu(err) => err.kind(),
            RenderError::Empty => ErrorKind::InvalidArgument,
            RenderError::TooLarge(_) => ErrorKind::TooLarge,
            RenderError::Readback(_) => ErrorKind::Internal,
            RenderError::Image(err) => err.kind(),
        }
    }
}

struct Target {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    readback: wgpu::Buffer,
    size: (u32, u32),
    /// Bytes per row in the readback buffer, padded to wgpu's 256-byte copy alignment.
    padded_row: u32,
    opacity: f32,
}

impl Target {
    fn new(gpu: &Gpu, size: (u32, u32)) -> Target {
        let texture = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("ned.offscreen"),
            size: wgpu::Extent3d {
                width: size.0,
                height: size.1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: TargetFormat::OFFSCREEN.0,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let padded_row = padded_row(size.0);
        let readback = gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("ned.readback"),
            size: u64::from(padded_row) * u64::from(size.1),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        Target {
            texture,
            view,
            readback,
            size,
            padded_row,
            opacity: 1.0,
        }
    }

    /// Check before allocation so invalid dimensions don't become device errors.
    fn fits(gpu: &Gpu, size: (u32, u32)) -> bool {
        let max = gpu.max_side();
        size.0 <= max
            && size.1 <= max
            && u64::from(padded_row(size.0)) * u64::from(size.1) <= gpu.device.limits().max_buffer_size
    }

    fn submit(&self, gpu: &Gpu, renderer: &mut Renderer, read_back: bool) {
        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("ned.offscreen"),
            });
        renderer.encode(&mut encoder, &self.view, self.opacity);
        if read_back {
            self.copy_to_buffer(&mut encoder);
        }
        renderer.submit(gpu, encoder);
    }

    fn copy_to_buffer(&self, encoder: &mut wgpu::CommandEncoder) {
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &self.texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &self.readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(self.padded_row),
                    rows_per_image: Some(self.size.1),
                },
            },
            wgpu::Extent3d {
                width: self.size.0,
                height: self.size.1,
                depth_or_array_layers: 1,
            },
        );
    }

    fn read_back(&self, gpu: &Gpu) -> Result<Image, RenderError> {
        let slice = self.readback.slice(..);
        let (mapped_tx, mapped) = mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |result| {
            let _ = mapped_tx.send(result);
        });
        gpu.device
            .poll(wgpu::PollType::wait_indefinitely())
            .map_err(|e| RenderError::Readback(e.to_string()))?;
        // The blocking poll runs the callback, so the result should already be queued.
        mapped
            .try_recv()
            .map_err(|_| RenderError::Readback("the buffer was not mapped".into()))?
            .map_err(|e| RenderError::Readback(e.to_string()))?;
        let row_bytes = self.size.0 as usize * 4;
        let mut pixels = Vec::with_capacity(row_bytes * self.size.1 as usize);
        {
            let data = slice
                .get_mapped_range()
                .map_err(|e| RenderError::Readback(e.to_string()))?;
            for row in data.chunks_exact(self.padded_row as usize) {
                pixels.extend_from_slice(&row[..row_bytes]);
            }
        }
        self.readback.unmap();
        Image::from_rgba(self.size.0, self.size.1, pixels).map_err(RenderError::Image)
    }
}

/// The device's texture limit bounds `width` so the padded byte count fits in `u32`.
fn padded_row(width: u32) -> u32 {
    (width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
}

struct GpuTimer {
    queries: wgpu::QuerySet,
    resolve: wgpu::Buffer,
    read: wgpu::Buffer,
}

const TIMESTAMP_BYTES: u64 = 2 * size_of::<u64>() as u64;

pub const IMAGE_WAIT: Duration = Duration::from_secs(10);

impl GpuTimer {
    fn new(gpu: &Gpu) -> GpuTimer {
        let buffer = |label, usage| {
            gpu.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size: TIMESTAMP_BYTES,
                usage,
                mapped_at_creation: false,
            })
        };
        GpuTimer {
            queries: gpu.device.create_query_set(&wgpu::QuerySetDescriptor {
                label: Some("ned.gpu-pass"),
                ty: wgpu::QueryType::Timestamp,
                count: 2,
            }),
            resolve: buffer(
                "ned.gpu-pass.resolve",
                wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
            ),
            read: buffer(
                "ned.gpu-pass.read",
                wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            ),
        }
    }

    fn read(&self, gpu: &Gpu) -> Result<(u64, u64), RenderError> {
        let slice = self.read.slice(..);
        let (mapped_tx, mapped) = mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |result| {
            let _ = mapped_tx.send(result);
        });
        gpu.device
            .poll(wgpu::PollType::wait_indefinitely())
            .map_err(|e| RenderError::Readback(e.to_string()))?;
        mapped
            .try_recv()
            .map_err(|_| RenderError::Readback("the timestamps were not mapped".into()))?
            .map_err(|e| RenderError::Readback(e.to_string()))?;
        let stamps = {
            let data = slice
                .get_mapped_range()
                .map_err(|e| RenderError::Readback(e.to_string()))?;
            let word = |i: usize| {
                let mut bytes = [0; 8];
                bytes.copy_from_slice(&data[i * 8..i * 8 + 8]);
                u64::from_le_bytes(bytes)
            };
            (word(0), word(1))
        };
        self.read.unmap();
        Ok(stamps)
    }
}

pub struct OffscreenRenderer {
    gpu: Gpu,
    renderer: Renderer,
    target: Option<Target>,
    timer: Option<GpuTimer>,
}

impl fmt::Debug for OffscreenRenderer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OffscreenRenderer")
            .field("gpu", &self.gpu)
            .finish_non_exhaustive()
    }
}

impl OffscreenRenderer {
    pub fn new(fonts: FontBook, scale: f32) -> Result<OffscreenRenderer, RenderError> {
        Ok(Self::with_gpu(Gpu::offscreen()?, fonts, scale))
    }

    pub fn with_gpu(gpu: Gpu, fonts: FontBook, scale: f32) -> OffscreenRenderer {
        let renderer = Renderer::new(&gpu, TargetFormat::OFFSCREEN, fonts, scale);
        OffscreenRenderer {
            gpu,
            renderer,
            target: None,
            timer: None,
        }
    }

    pub fn replace_fonts(&mut self, fonts: FontBook, scale: f32) {
        self.target = None;
        self.renderer = Renderer::new(&self.gpu, TargetFormat::OFFSCREEN, fonts, scale);
    }

    pub fn gpu(&self) -> &Gpu {
        &self.gpu
    }

    pub fn renderer(&self) -> &Renderer {
        &self.renderer
    }

    pub fn renderer_mut(&mut self) -> &mut Renderer {
        &mut self.renderer
    }

    pub fn add_rasters(&mut self, done: Vec<RasterDone>) {
        self.renderer.add_rasters(&self.gpu, done);
    }

    /// Includes window padding. Use [`Self::draw`] to submit without preparing the frame again.
    pub fn prepare(&mut self, frame: &FrameSnap, styles: &StyleTable) -> Result<FrameStats, RenderError> {
        if frame.size_px.0 == 0 || frame.size_px.1 == 0 {
            return Err(RenderError::Empty);
        }
        let (x, y) = frame.window.padding_px(f64::from(self.renderer.scale()));
        let padded = |n: u32, pad: u32| {
            pad.checked_mul(2)
                .and_then(|p| n.checked_add(p))
                .unwrap_or(u32::MAX)
        };
        let size = (padded(frame.size_px.0, x), padded(frame.size_px.1, y));
        if !Target::fits(&self.gpu, size) {
            return Err(RenderError::TooLarge(size));
        }
        if self.target.as_ref().is_none_or(|t| t.size != size) {
            self.target = Some(Target::new(&self.gpu, size));
        }
        if let Some(target) = &mut self.target {
            target.opacity = f32::from(frame.window.opacity.min(100)) / 100.0;
            // Translucent captures need grayscale text and the window's alpha on backgrounds.
            self.renderer.set_opaque(target.opacity >= 1.0);
        }
        Ok(self.renderer.prepare(&self.gpu, size, Some(frame), styles))
    }

    pub fn draw(&mut self) -> Result<(), RenderError> {
        let target = self.target.as_ref().ok_or(RenderError::Empty)?;
        target.submit(&self.gpu, &mut self.renderer, false);
        match self.gpu.take_error() {
            Some(error) => Err(RenderError::Gpu(error)),
            None => Ok(()),
        }
    }

    /// Redraws the prepared frame and blocks for GPU timestamps. `None` means queries are unsupported.
    pub fn time_gpu_pass(&mut self) -> Result<Option<Duration>, RenderError> {
        if !self
            .gpu
            .device
            .features()
            .contains(wgpu::Features::TIMESTAMP_QUERY)
        {
            return Ok(None);
        }
        let target = self.target.as_ref().ok_or(RenderError::Empty)?;
        let timer = self.timer.get_or_insert_with(|| GpuTimer::new(&self.gpu));
        let mut encoder = self
            .gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("ned.gpu-pass"),
            });
        self.renderer
            .encode_timed(&mut encoder, &target.view, target.opacity, Some(&timer.queries));
        encoder.resolve_query_set(&timer.queries, 0..2, &timer.resolve, 0);
        encoder.copy_buffer_to_buffer(&timer.resolve, 0, &timer.read, 0, TIMESTAMP_BYTES);
        self.renderer.submit(&self.gpu, encoder);
        let (start, end) = timer.read(&self.gpu)?;
        if let Some(error) = self.gpu.take_error() {
            return Err(RenderError::Gpu(error));
        }
        let ticks = end.saturating_sub(start) as f64;
        let nanos = ticks * f64::from(self.gpu.queue.get_timestamp_period());
        Ok(Some(Duration::from_secs_f64(nanos / 1e9)))
    }

    /// Blocks for readback. After [`IMAGE_WAIT`], draw with the textures ready so far.
    pub fn render(&mut self, frame: &FrameSnap, styles: &StyleTable) -> Result<Image, RenderError> {
        self.prepare(frame, styles)?;
        let started = Instant::now();
        // A one-shot capture has no later frame to pick up deferred uploads.
        while let Some(remaining) = IMAGE_WAIT.checked_sub(started.elapsed())
            && self.renderer.images.wait_for_upload(&self.gpu, remaining)
        {
            self.prepare(frame, styles)?;
        }
        let target = self.target.as_ref().ok_or(RenderError::Empty)?;
        target.submit(&self.gpu, &mut self.renderer, true);
        let image = target.read_back(&self.gpu);
        match self.gpu.take_error() {
            Some(error) => Err(RenderError::Gpu(error)),
            None => image,
        }
    }
}

/// Creates a device per call. Reuse an [`OffscreenRenderer`] for multiple frames.
pub fn render_offscreen(
    frame: &FrameSnap,
    styles: &StyleTable,
    fonts: FontBook,
    scale: f32,
) -> Result<Image, RenderError> {
    OffscreenRenderer::new(fonts, scale)?.render(frame, styles)
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::{Mutex, MutexGuard, PoisonError};

    use ned_display::{Antialiasing, MetricsTable, Rgba, SubpixelOrder, TextRendering};
    use serde_json::json;

    use super::*;
    use crate::atlas::AtlasSides;
    use crate::font::{FaceLoading, FontConfig};
    use crate::glyph::SwashRasterizer;
    use crate::scene::Scene;
    use crate::testing;

    /// A mask page this small holds about a hundred glyphs at 14 px.
    const SMALL_ATLAS: u32 = 128;

    const BG: [u8; 4] = [0x18, 0x18, 0x18, 0xff];

    const SUBPIXEL: TextRendering = TextRendering {
        antialiasing: Antialiasing::Subpixel,
        ..TextRendering::DEFAULT
    };

    /// Concurrent Vulkan instance creation can crash the loader.
    static SHARED: Mutex<Option<OffscreenRenderer>> = Mutex::new(None);

    pub(crate) fn renderer(side: u32) -> MutexGuard<'static, Option<OffscreenRenderer>> {
        renderer_with(side, 1)
    }

    fn renderer_with(side: u32, pages: usize) -> MutexGuard<'static, Option<OffscreenRenderer>> {
        let sides = AtlasSides {
            mask: side,
            rgba: side,
            mask_pages: pages,
            rgba_pages: pages,
        };
        renderer_of(testing::fonts(), sides)
    }

    fn renderer_of(fonts: FontBook, sides: AtlasSides) -> MutexGuard<'static, Option<OffscreenRenderer>> {
        let mut shared = SHARED.lock().unwrap_or_else(PoisonError::into_inner);
        let gpu = match shared.take() {
            Some(previous) => previous.gpu,
            None => Gpu::offscreen().expect("an offscreen GPU adapter"),
        };
        let renderer = Renderer::with_atlas(&gpu, TargetFormat::OFFSCREEN, fonts, 1.0, sides);
        *shared = Some(OffscreenRenderer {
            gpu,
            renderer,
            target: None,
            timer: None,
        });
        shared
    }

    fn frame(metrics: &MetricsTable, rows: [&[(&str, u32)]; 5]) -> (FrameSnap, StyleTable) {
        let rows: Vec<_> = rows
            .iter()
            .map(|runs| {
                let runs: Vec<_> = runs
                    .iter()
                    .map(|(text, style)| json!({ "text": text, "style": style }))
                    .collect();
                json!({ "runs": runs })
            })
            .collect();
        let scene = json!({
            "cols": 100, "rows": 5, "clear": "#181818",
            "styles": [{ "fg": "#c8c8d5" }, { "fg": "#c8c8d5", "weight": 700 },
                       { "fg": "#c8c8d5", "italic": true }, { "fg": "#c8c8d5", "weight": 700, "italic": true },
                       { "fg": "#c8c8d5", "size": 120 }],
            "views": [{ "rect": [0, 0, 100, 5], "fringes": false, "rows": rows }],
        });
        let scene = Scene::parse(&scene.to_string()).expect("a valid scene");
        let styles = scene.styles();
        (scene.frame(metrics, &styles), styles)
    }

    /// Round advances to whole cells for tests that count pixels.
    fn metrics(r: &OffscreenRenderer) -> MetricsTable {
        whole_cells(r.renderer().fonts().metrics_table(1.0, 0))
    }

    fn whole_cells(mut table: MetricsTable) -> MetricsTable {
        table.true_advance = 0.0;
        for class in &mut table.sizes {
            class.true_advance = None;
        }
        table
    }

    /// Printable ASCII: 94 glyphs per style, 376 in the four styles, more than a small page holds.
    fn ascii() -> String {
        (b'!'..=b'~').map(char::from).collect()
    }

    fn render(r: &mut OffscreenRenderer, (frame, styles): &(FrameSnap, StyleTable)) -> (Image, FrameStats) {
        let stats = r.prepare(frame, styles).expect("prepared");
        let target = r.target.as_ref().expect("prepared");
        target.submit(&r.gpu, &mut r.renderer, true);
        (target.read_back(&r.gpu).expect("read back"), stats)
    }

    /// Measure red and blue coverage relative to each channel's range from background to `#c8c8d5`.
    fn fringes(image: &Image) -> usize {
        let share = |v: u8, bg: u8, fg: u8| f32::from(v.saturating_sub(bg)) / f32::from(fg - bg);
        (0..20)
            .flat_map(|y| (0..200).map(move |x| (x, y)))
            .filter(|&(x, y)| {
                let [r, _, b, _] = image.pixel(x, y);
                (share(r, BG[0], 0xc8) - share(b, BG[2], 0xd5)).abs() > 0.1
            })
            .count()
    }

    #[test]
    fn subpixel_text_blends_each_channel_by_its_own_coverage() {
        let mut shared = renderer(1024);
        let r = shared.as_mut().expect("created");
        if !r.gpu.dual_source_blending() {
            eprintln!("subpixel text: the adapter has no dual-source blending; it draws grayscale");
            return;
        }
        let metrics = metrics(r);
        let text = frame(&metrics, [&[("lllll mmmmm wwwww", 0)], &[], &[], &[], &[]]);
        let (gray, _) = render(r, &text);
        assert_eq!(fringes(&gray), 0, "grayscale text covers every channel alike");
        assert!(
            !r.renderer.built_lcd_pipeline(),
            "frames without LCD glyphs never build the dual-source pipeline"
        );
        r.renderer.set_text(SUBPIXEL);
        let (lcd, _) = render(r, &text);
        assert!(fringes(&lcd) > 20, "subpixel text covers each channel on its own");
        assert!(r.renderer.built_lcd_pipeline());
        assert_eq!(
            r.renderer.atlas_pages(),
            (1, 1),
            "the LCD glyphs are on the RGBA page"
        );
        // The stems' left edges: red, the left subpixel, covers less of them than blue does.
        let left_edge = |image: &Image| {
            (0..200)
                .find(|&x| image.pixel(x, 10) != BG)
                .map(|x| image.pixel(x, 10))
                .expect("the first stem")
        };
        let [red, _, blue, _] = left_edge(&lcd);
        assert!(red < blue, "RGB: {:?}", left_edge(&lcd));
        r.renderer.set_text(TextRendering {
            subpixel_order: SubpixelOrder::Bgr,
            ..SUBPIXEL
        });
        let (bgr, stats) = render(r, &text);
        assert_eq!(stats.rasterized, 0, "the order is the shader's");
        let [red, _, blue, _] = left_edge(&bgr);
        assert!(red > blue, "BGR: {:?}", left_edge(&bgr));
        r.renderer.set_text(SUBPIXEL);
        let mut see_through = text.clone();
        see_through.0.window.opacity = 80;
        let (translucent, _) = render(r, &see_through);
        assert_eq!(fringes(&translucent), 0, "a translucent window draws grayscale");
        r.renderer.set_scale(2.0);
        let (hidpi, _) = render(r, &text);
        assert_eq!(fringes(&hidpi), 0, "so does a scale of 2");
    }

    #[test]
    fn an_atlas_reset_leaves_no_stale_quads_behind() {
        let mut shared = renderer(SMALL_ATLAS);
        let r = shared.as_mut().expect("created");
        let (metrics, ascii) = (metrics(r), ascii());
        let long = frame(&metrics, [&[("abcdefghij", 0)], &[], &[], &[], &[]]);
        render(r, &long);
        let regular = [(ascii.as_str(), 0)];
        let (bold, italic, both) = (
            [(ascii.as_str(), 1)],
            [(ascii.as_str(), 2)],
            [(ascii.as_str(), 3)],
        );
        let short = frame(&metrics, [&[("ab", 0)], &regular, &bold, &italic, &both]);
        let (image, stats) = render(r, &short);
        assert_eq!(stats.atlas_resets, 1, "the frame overflows the page");
        assert_eq!(stats.rebuilt, stats.rows, "the discarded attempt does not count");
        for y in 0..20 {
            for x in 16..80 {
                assert_eq!(image.pixel(x, y), BG, "nothing of cdefghij is left at ({x}, {y})");
            }
        }
        r.renderer = renderer_like(r, SMALL_ATLAS);
        let (fresh, _) = render(r, &short);
        assert!(image == fresh, "the frame equals a fresh renderer's");
    }

    #[test]
    fn a_new_font_book_draws_from_a_fresh_atlas() {
        let mut shared = renderer_with(SMALL_ATLAS, 3);
        let r = shared.as_mut().expect("created");
        let (metrics, ascii) = (metrics(r), ascii());
        let (regular, bold) = ([(ascii.as_str(), 0)], [(ascii.as_str(), 1)]);
        render(r, &frame(&metrics, [&regular, &bold, &[], &[], &[]]));
        let grown = r.renderer.atlas_pages();
        assert!(
            grown.0 > 1,
            "two styles of ASCII fill more than a page: {grown:?}"
        );
        let larger = FontConfig {
            size_pt: 13.5,
            ..testing::config()
        };
        let book = || testing::book("fonts.conf", &larger, FaceLoading::Inline);
        let old = r.renderer.set_fonts(&r.gpu, book());
        assert_eq!(
            old.config().size_pt,
            10.5,
            "the old book comes back to be dropped off the UI thread"
        );
        assert_eq!(r.renderer.atlas_pages(), (1, 1), "the grown pages are gone");
        let px = r.renderer.fonts().px_size(1.0);
        assert!((px - 18.0).abs() < 0.01, "13.5 pt at 96 dpi: {px}");
        let metrics = r.renderer.fonts().metrics_table(1.0, 0);
        assert!(metrics.cell_h > 20, "larger cells: {}", metrics.cell_h);
        let text = frame(&metrics, [&[("abc xyz", 0)], &[("bold", 1)], &[], &[], &[]]);
        let (image, _) = render(r, &text);
        let sides = AtlasSides {
            mask: SMALL_ATLAS,
            rgba: SMALL_ATLAS,
            mask_pages: 1,
            rgba_pages: 1,
        };
        r.renderer = Renderer::with_atlas(&r.gpu, TargetFormat::OFFSCREEN, book(), 1.0, sides);
        let (fresh, _) = render(r, &text);
        assert!(image == fresh, "the frame equals a fresh renderer's");
        let mut warm = book();
        warm.prewarm_ascii(1.0, true, Rgba::rgb(0x18, 0x18, 0x18));
        r.renderer = renderer_like(r, 1024);
        drop(r.renderer.set_fonts(&r.gpu, warm));
        let (_, stats) = render(r, &text);
        assert_eq!(
            stats.rasterized, 0,
            "nothing of ASCII is rasterized on the UI thread"
        );
    }

    #[test]
    fn each_surface_keeps_its_rows_while_another_draws() {
        let mut shared = renderer(1024);
        let r = shared.as_mut().expect("created");
        let metrics = metrics(r);
        type Runs = &'static [(&'static str, u32)];
        let head: Runs = &[("first window", 0)];
        let tail: [Runs; 3] = [&[("three", 1)], &[("four", 2)], &[("five", 3)]];
        let first = frame(&metrics, [head, &[("two", 0)], tail[0], tail[1], tail[2]]);
        let other = frame(
            &metrics,
            [&[("second window", 0)], &[("other", 1)], &[], &[], &[]],
        );
        // Draw twice per surface to separate initial slot layout from reuse.
        r.renderer.select_surface(&r.gpu, 1);
        render(r, &first);
        render(r, &first);
        r.renderer.select_surface(&r.gpu, 2);
        render(r, &other);
        render(r, &other);
        let edited = frame(&metrics, [head, &[("two!", 0)], tail[0], tail[1], tail[2]]);
        r.renderer.select_surface(&r.gpu, 1);
        let (image, stats) = render(r, &edited);
        assert_eq!(stats.rebuilt, 1, "only the row that changed: {stats:?}");
        r.renderer.select_surface(&r.gpu, 2);
        let (_, stats) = render(r, &other);
        assert_eq!(stats.rebuilt, 0, "the other window's rows were kept: {stats:?}");
        r.renderer.select_surface(&r.gpu, 1);
        r.renderer.drop_surface(1);
        r.renderer.select_surface(&r.gpu, 2);
        r.renderer.select_surface(&r.gpu, 1);
        let (again, stats) = render(r, &edited);
        assert_eq!(stats.rebuilt, stats.rows, "a dropped surface starts over");
        assert!(image == again, "and draws the same frame");
        r.renderer.select_surface(&r.gpu, 2);
        let (_, stats) = render(r, &other);
        assert_eq!(stats.rebuilt, 0, "still kept: {stats:?}");
    }

    fn renderer_like(r: &OffscreenRenderer, side: u32) -> Renderer {
        let sides = AtlasSides {
            mask: side,
            rgba: side,
            mask_pages: 1,
            rgba_pages: 1,
        };
        Renderer::with_atlas(&r.gpu, TargetFormat::OFFSCREEN, testing::fonts(), 1.0, sides)
    }

    #[test]
    fn glyphs_without_room_do_not_reset_the_atlas_again() {
        let mut shared = renderer(SMALL_ATLAS);
        let r = shared.as_mut().expect("created");
        let (metrics, ascii) = (metrics(r), ascii());
        let rows = |first: &str, last: &str| {
            let first = [(first, 0)];
            let (regular, bold, italic) = (
                [(ascii.as_str(), 0)],
                [(ascii.as_str(), 1)],
                [(ascii.as_str(), 2)],
            );
            let last = [(last, 3)];
            frame(&metrics, [&first, &regular, &bold, &italic, &last])
        };
        let full = rows("ab", &ascii);
        let (_, stats) = render(r, &full);
        assert_eq!(stats.atlas_resets, 1);
        assert!(stats.dropped > 0, "the page cannot hold every glyph");
        let (_, edited) = render(r, &rows("ba", &ascii));
        assert_eq!(
            (edited.atlas_resets, edited.rebuilt, edited.rasterized),
            (0, 1, 0),
            "an edit with glyphs that were tried resets nothing"
        );
        let reversed: String = ascii.chars().rev().collect();
        let (_, skipped) = render(r, &rows("ba", &reversed));
        assert_eq!(
            (skipped.atlas_resets, skipped.rebuilt, skipped.rasterized),
            (0, 1, 0)
        );
        assert!(skipped.dropped > 0, "glyphs without room are skipped and counted");
    }

    #[test]
    fn full_pages_grow_then_give_way_to_newer_glyphs() {
        let mut shared = renderer_with(SMALL_ATLAS, 2);
        let r = shared.as_mut().expect("created");
        let (metrics, ascii) = (metrics(r), ascii());
        let styles = |a: u32, b: u32| {
            let (first, second) = ([(ascii.as_str(), a)], [(ascii.as_str(), b)]);
            frame(&metrics, [&first, &second, &[], &[], &[]])
        };
        let one = |style: u32| {
            let only = [(ascii.as_str(), style)];
            frame(&metrics, [&only, &[], &[], &[], &[]])
        };
        let (_, upright) = render(r, &styles(0, 1));
        assert_eq!(
            r.renderer.atlas_pages(),
            (2, 1),
            "a second page holds what the first could not"
        );
        assert_eq!((upright.atlas_resets, upright.dropped), (0, 0));
        for style in [2, 3] {
            let (_, stats) = render(r, &one(style));
            assert_eq!(
                render(r, &one(style)).1.rebuilt,
                0,
                "new readers survive eviction"
            );
            assert_eq!(
                (stats.atlas_resets, stats.dropped),
                (0, 0),
                "style {style}: a page the frame does not read is evicted for it"
            );
        }
        assert_eq!(r.renderer.atlas_pages(), (2, 1));
        let (image, _) = render(r, &styles(3, 2));
        r.renderer = renderer_like(r, AtlasSides::DEFAULT.mask);
        let (fresh, _) = render(r, &styles(3, 2));
        assert!(image == fresh, "the frame equals a fresh renderer's");
    }

    #[test]
    fn a_deferred_colour_glyph_does_not_leave_the_direct_table_pending() {
        use crate::atlas::{Atlas, PageMask};
        use crate::font::book::Resolved;
        use crate::glyph::{Cached, GlyphCache, GlyphKey};
        let shared = renderer(AtlasSides::DEFAULT.mask);
        let gpu = &shared.as_ref().unwrap().gpu;
        let mut book = testing::book("render.conf", &testing::config(), FaceLoading::Inline);
        let Resolved::Glyph(face, glyph) = book.resolve('👍', crate::FontStyle::Regular) else {
            panic!("pinned colour glyph")
        };
        let mut atlas = Atlas::new(&gpu.device, AtlasSides::DEFAULT);
        let mut cache = GlyphCache::new(false, true);
        cache.sync(&atlas);
        cache.defer_color(true);
        let size = GlyphKey::size_of(14.);
        let key = GlyphKey::new(face, glyph, size);
        let table = cache.ascii_table(face, size, false, 0);
        assert_eq!(
            cache
                .ascii_fill((&mut atlas, gpu), &book, (table, b'a'), key, PageMask::NONE)
                .unwrap(),
            Cached::Pending
        );
        let done = cache
            .take_jobs()
            .pop()
            .unwrap()
            .rasterize(&mut SwashRasterizer::default());
        assert!(cache.arrived((&mut atlas, gpu), done, PageMask::NONE));
        assert_ne!(cache.ascii_cached(table, 0, b'a'), Some(Cached::Pending));
        assert!(matches!(
            cache.ascii_fill((&mut atlas, gpu), &book, (table, b'a'), key, PageMask::NONE),
            Ok(Cached::Placed(_))
        ));
    }

    #[test]
    fn frames_larger_than_the_device_allows_are_errors() {
        let mut shared = renderer(AtlasSides::DEFAULT.mask);
        let r = shared.as_mut().expect("created");
        let cols = r.gpu.max_side() / 8 + 1;
        let scene = json!({ "cols": cols, "rows": 1, "clear": "#181818", "styles": [{ "fg": "#c8c8d5" }] });
        let scene = Scene::parse(&scene.to_string()).expect("a valid scene");
        let styles = scene.styles();
        let wide = scene.frame(&metrics(r), &styles);
        let err = r.render(&wide, &styles).expect_err("too wide");
        assert!(
            matches!(err, RenderError::TooLarge((w, 20)) if w == cols * 8),
            "{err}"
        );
        assert_eq!(err.kind(), ErrorKind::TooLarge);
        let mut padded = wide;
        padded.size_px = (u32::MAX, 20);
        padded.window.padding = (1, 1);
        assert!(matches!(
            r.prepare(&padded, &styles),
            Err(RenderError::TooLarge(_))
        ));
        padded.size_px = (16, 20);
        r.prepare(&padded, &styles).unwrap();
        r.replace_fonts(testing::fonts(), 1.0);
        assert!(matches!(r.draw(), Err(RenderError::Empty)));
    }

    /// Colour pages this small hold one emoji each.
    const EMOJI_PAGE: u32 = 24;

    fn rasterize_jobs(r: &mut OffscreenRenderer) -> usize {
        let jobs = r.renderer.take_raster_jobs();
        let count = jobs.len();
        let mut worker = SwashRasterizer::default();
        let done = jobs.into_iter().map(|job| job.rasterize(&mut worker)).collect();
        r.add_rasters(done);
        count
    }

    fn top_row(image: &Image) -> Vec<[u8; 4]> {
        (0..20)
            .flat_map(|y| (0..image.width()).map(move |x| (x, y)))
            .map(|(x, y)| image.pixel(x, y))
            .collect()
    }

    #[test]
    fn colour_glyphs_from_a_worker_never_evict_a_page_on_screen() {
        let sides = AtlasSides {
            mask: AtlasSides::DEFAULT.mask,
            rgba: EMOJI_PAGE,
            mask_pages: 1,
            rgba_pages: 2,
        };
        let fonts = testing::book("render.conf", &testing::config(), FaceLoading::Inline);
        let mut shared = renderer_of(fonts, sides);
        let r = shared.as_mut().expect("created");
        r.renderer.defer_color_glyphs(true);
        let metrics = metrics(r);
        let rows = |second: &str| frame(&metrics, [&[("👍", 0)], &[(second, 0)], &[], &[], &[]]);
        let thumbs = rows("");
        render(r, &thumbs);
        assert_eq!(rasterize_jobs(r), 1, "👍 waited for the worker");
        let before = top_row(&render(r, &thumbs).0);
        assert!(before.iter().any(|p| p[0].abs_diff(p[2]) > 40), "👍 is drawn");
        let fire = rows("🔥");
        render(r, &fire);
        rasterize_jobs(r);
        render(r, &fire);
        assert_eq!(r.renderer.atlas_pages().1, 2, "one emoji per colour page");
        // The least recently used page still backs the first row. Only the page holding 🔥 can go.
        let check = rows("✅");
        render(r, &check);
        rasterize_jobs(r);
        let (after, _) = render(r, &check);
        assert!(top_row(&after) == before, "the first row still shows 👍");
    }

    #[test]
    fn colour_glyphs_asked_for_with_the_old_fonts_are_not_drawn_with_the_new_ones() {
        let fonts = || testing::book("render.conf", &testing::config(), FaceLoading::Inline);
        let mut shared = renderer_of(fonts(), AtlasSides::DEFAULT);
        let r = shared.as_mut().expect("created");
        r.renderer.defer_color_glyphs(true);
        let thumbs = frame(&metrics(r), [&[("👍", 0)], &[], &[], &[], &[]]);
        let drawn = |image: &Image| top_row(image).iter().any(|p| p[0].abs_diff(p[2]) > 40);
        render(r, &thumbs);
        let stale = r.renderer.take_raster_jobs();
        assert_eq!(stale.len(), 1, "👍 waits for the worker");
        drop(r.renderer.set_fonts(&r.gpu, fonts()));
        render(r, &thumbs);
        // The worker answers the old book's job only now: its face ids name the new book's faces.
        let mut worker = SwashRasterizer::default();
        r.add_rasters(stale.into_iter().map(|job| job.rasterize(&mut worker)).collect());
        assert!(
            !drawn(&render(r, &thumbs).0),
            "the old book's raster is not drawn"
        );
        assert_eq!(rasterize_jobs(r), 1, "the new book asked for 👍 itself");
        assert!(drawn(&render(r, &thumbs).0), "and draws its own");
    }

    #[test]
    fn bank_pictures_draw_into_a_windows_format() {
        use std::sync::Arc;

        use ned_display::ImageId;
        use ned_display::image::{Pixels, bank};

        let shared = renderer(1024);
        let gpu = &shared.as_ref().expect("the shared renderer").gpu;
        let format = wgpu::TextureFormat::Bgra8Unorm;
        let mut renderer = Renderer::new(gpu, TargetFormat(format), testing::fonts(), 1.0);
        let id = ImageId(0x0b46_0100);
        let rgba: Arc<[u8]> = Arc::from([0xe0, 0x20, 0x30, 0xff].as_slice());
        bank().put(
            id,
            Arc::new(Pixels {
                width: 1,
                height: 1,
                rgba,
            }),
        );
        let scene = Scene::parse(&format!(
            r##"{{ "cols": 8, "rows": 3, "clear": "#181818", "styles": [{{ "fg": "#c8c8d5" }}],
                  "views": [{{ "rect": [0, 0, 8, 3], "fringes": false, "mode_line": {{ "runs": [{{ "text": "ml" }}] }},
                              "images": [{{ "id": {}, "rect": [0, 0, 32, 32], "fit": "stretch" }}] }}] }}"##,
            id.0
        ))
        .unwrap();
        let styles = scene.styles();
        let frame = scene.frame(&renderer.fonts().metrics_table(1.0, 0), &styles);
        // 64 pixels a row are 256 bytes, wgpu's copy alignment.
        let (width, height) = (64, 64);
        renderer.prepare(gpu, (width, height), Some(&frame), &styles);
        assert!(!renderer.images_pending());
        let size = wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        };
        let texture = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("test.window"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let readback = gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("test.readback"),
            size: u64::from(width * 4 * height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        renderer.encode(&mut encoder, &view, 1.0);
        encoder.copy_texture_to_buffer(
            texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(width * 4),
                    rows_per_image: Some(height),
                },
            },
            size,
        );
        renderer.submit(gpu, encoder);
        readback
            .slice(..)
            .map_async(wgpu::MapMode::Read, |mapped| mapped.unwrap());
        gpu.device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
        let data = readback.slice(..).get_mapped_range().unwrap();
        let middle = (16 * width as usize + 16) * 4;
        assert_eq!(
            &data[middle..middle + 4],
            &[0x30, 0x20, 0xe0, 0xff],
            "blue, green, red, alpha"
        );
        drop(data);
        assert!(gpu.take_error().is_none());
        bank().remove(id);
    }
}
