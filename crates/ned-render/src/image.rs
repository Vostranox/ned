// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Draw images after each layer's slots so floats cover images in lower layers.
//! The image bank supplies premultiplied RGBA8 to prevent transparent pixels bleeding
//! colour during filtering.

use std::sync::{Arc, mpsc};

use ned_display::image::{Pixels, bank};
use ned_display::{ImageFit, ImageId, RectPx};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::gpu::{Gpu, TargetFormat};
use crate::pipelines::ImagePipeline;
use crate::place::ImageDraw;

/// The texture cache's budget in bytes. The current frame's textures may exceed it.
pub(crate) const TEXTURE_BUDGET: u64 = 64 * 1024 * 1024;

/// Allow the first upload to exceed the budget so large images can't starve.
pub(crate) const UPLOAD_BUDGET: u64 = 16 * 1024 * 1024;

/// Limit the number of large pixel buffers held by simultaneous texture uploads.
const MAX_WORKERS: usize = 4;

pub(crate) const WORKER_BYTES: u64 = 4 * 1024 * 1024;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub(crate) struct ImageInstance {
    /// Left, top, right, bottom in target pixels.
    pub dst: [f32; 4],
    pub uv: [f32; 4],
}

#[derive(Debug)]
struct Texture {
    size: (u32, u32),
    bind_group: wgpu::BindGroup,
}

#[derive(Debug)]
struct Lru<T> {
    entries: FxHashMap<ImageId, Resident<T>>,
    bytes: u64,
}

#[derive(Debug)]
struct Resident<T> {
    value: T,
    bytes: u64,
    used: u64,
}

impl<T> Default for Lru<T> {
    fn default() -> Self {
        Lru {
            entries: FxHashMap::default(),
            bytes: 0,
        }
    }
}

impl<T> Lru<T> {
    fn contains(&self, id: ImageId) -> bool {
        self.entries.contains_key(&id)
    }

    fn get(&self, id: ImageId) -> Option<&T> {
        self.entries.get(&id).map(|r| &r.value)
    }

    fn touch(&mut self, id: ImageId, frame: u64) -> Option<&T> {
        self.entries.get_mut(&id).map(|r| {
            r.used = frame;
            &r.value
        })
    }

    fn insert(&mut self, id: ImageId, value: T, bytes: u64, frame: u64) {
        self.bytes += bytes;
        if let Some(old) = self.entries.insert(
            id,
            Resident {
                value,
                bytes,
                used: frame,
            },
        ) {
            self.bytes = self.bytes.saturating_sub(old.bytes);
        }
    }

    fn evict(&mut self, budget: u64, frame: u64) {
        while self.bytes > budget {
            let oldest = self
                .entries
                .iter()
                .filter(|(_, r)| r.used < frame)
                .min_by_key(|(_, r)| r.used)
                .map(|(id, _)| *id);
            let Some(gone) = oldest.and_then(|id| self.entries.remove(&id)) else {
                break;
            };
            self.bytes = self.bytes.saturating_sub(gone.bytes);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Drawn {
    layer: u16,
    id: ImageId,
    instance: u32,
}

#[derive(Debug)]
struct Pipeline {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
}

impl Pipeline {
    fn new(gpu: &Gpu, format: TargetFormat) -> Pipeline {
        let device = &gpu.device;
        let ImagePipeline { pipeline, layout } = ImagePipeline::new(device, format.0);
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("ned.image.sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        Pipeline {
            pipeline,
            layout,
            sampler,
        }
    }
}

pub(crate) struct ImageLayer {
    format: TargetFormat,
    /// Defer compilation so windows without images never pay for this pipeline.
    pipeline: Option<Pipeline>,
    textures: Lru<Texture>,
    oversized: FxHashSet<ImageId>,
    pending: bool,
    /// A visible picture needs the next free worker, whoever finishes first.
    pub(crate) queued: bool,
    /// Offscreen captures should wait only if a visible image needs a worker.
    waiting_for_worker: bool,
    over_budget: bool,
    pub(crate) wake: Option<Arc<dyn Fn(ImageId) + Send + Sync>>,
    making: FxHashMap<ImageId, Upload>,
    made: mpsc::Receiver<(ImageId, ImageTexture)>,
    making_tx: mpsc::Sender<(ImageId, ImageTexture)>,
    /// Adopting a worker's texture counts as use even offscreen.
    frame: u64,
    instances: Option<wgpu::Buffer>,
    staged: Vec<ImageInstance>,
    drawn: Vec<Drawn>,
}

impl ImageLayer {
    pub(crate) fn new(_gpu: &Gpu, format: TargetFormat) -> ImageLayer {
        let (making_tx, made) = mpsc::channel();
        ImageLayer {
            format,
            pipeline: None,
            textures: Lru::default(),
            oversized: FxHashSet::default(),
            pending: false,
            queued: false,
            waiting_for_worker: false,
            over_budget: false,
            wake: None,
            making: FxHashMap::default(),
            made,
            making_tx,
            frame: 0,
            instances: None,
            staged: Vec::new(),
            drawn: Vec::new(),
        }
    }

    pub(crate) fn prepare(&mut self, gpu: &Gpu, draws: &[ImageDraw]) {
        self.frame += 1;
        self.drawn.clear();
        let mut instances = std::mem::take(&mut self.staged);
        instances.clear();
        self.pending = false;
        self.queued = false;
        self.waiting_for_worker = false;
        self.over_budget = false;
        if !draws.is_empty() && self.pipeline.is_none() {
            self.pipeline = Some(Pipeline::new(gpu, self.format));
        }
        while let Ok((id, texture)) = self.made.try_recv() {
            self.making.remove(&id);
            self.adopt(gpu, id, texture);
        }
        let mut uploaded = 0;
        for draw in draws {
            if !self.textures.contains(draw.id) {
                let room = if uploaded == 0 {
                    u64::MAX
                } else {
                    UPLOAD_BUDGET.saturating_sub(uploaded)
                };
                match self.upload(gpu, draw.id, room) {
                    Upload::Done(bytes) => uploaded += bytes,
                    Upload::Deferred => {
                        self.pending = true;
                        self.over_budget = true;
                    }
                    wait @ (Upload::Waits | Upload::Worker) => {
                        self.waiting_for_worker = true;
                        self.pending |= wait == Upload::Waits;
                    }
                    Upload::Never => {}
                }
            }
            let Some(texture) = self.textures.touch(draw.id, self.frame) else {
                continue;
            };
            let Some(instance) = instance(draw, texture.size) else {
                continue;
            };
            self.drawn.push(Drawn {
                layer: draw.layer,
                id: draw.id,
                instance: u32::try_from(instances.len()).unwrap_or(u32::MAX),
            });
            instances.push(instance);
        }
        self.textures.evict(TEXTURE_BUDGET, self.frame);
        if !instances.is_empty() {
            self.write_instances(gpu, &instances);
        }
        self.staged = instances;
    }

    fn write_instances(&mut self, gpu: &Gpu, instances: &[ImageInstance]) {
        let bytes: &[u8] = bytemuck::cast_slice(instances);
        let fits = self
            .instances
            .as_ref()
            .is_some_and(|b| b.size() >= bytes.len() as u64);
        if !fits {
            self.instances = Some(gpu.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("ned.image.instances"),
                size: (bytes.len() as u64).next_power_of_two(),
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }));
        }
        if let Some(buffer) = &self.instances {
            gpu.queue.write_buffer(buffer, 0, bytes);
        }
    }

    pub(crate) fn pending(&self) -> bool {
        self.pending
    }

    /// A capture can spend another frame's budget immediately.
    #[cfg(feature = "offscreen")]
    pub(crate) fn wait_for_upload(&mut self, gpu: &Gpu, remaining: std::time::Duration) -> bool {
        if self.over_budget {
            return true;
        }
        if self.waiting_for_worker
            && let Ok((id, texture)) = self.made.recv_timeout(remaining)
        {
            self.making.remove(&id);
            self.adopt(gpu, id, texture);
            return true;
        }
        false
    }

    pub(crate) fn ready(&self) -> usize {
        self.textures.entries.len()
    }

    pub(crate) fn making(&self) -> usize {
        self.making.len()
    }

    /// If true, the caller must restore the quad pipeline and bindings.
    pub(crate) fn draw(&self, pass: &mut wgpu::RenderPass<'_>, layer: u16) -> bool {
        let (Some(buffer), Some(pipeline)) = (&self.instances, &self.pipeline) else {
            return false;
        };
        let mut bound = false;
        for drawn in self.drawn.iter().filter(|d| d.layer == layer) {
            let Some(texture) = self.textures.get(drawn.id) else {
                continue;
            };
            if !bound {
                pass.set_pipeline(&pipeline.pipeline);
                pass.set_vertex_buffer(0, buffer.slice(..));
                bound = true;
            }
            pass.set_bind_group(1, &texture.bind_group, &[]);
            pass.draw(0..4, drawn.instance..drawn.instance + 1);
        }
        bound
    }

    fn upload(&mut self, gpu: &Gpu, id: ImageId, room: u64) -> Upload {
        if self.oversized.contains(&id) {
            return Upload::Never;
        }
        if self.pipeline.is_none() {
            return Upload::Never;
        }
        let Some(pixels) = bank().get(id) else {
            return Upload::Never;
        };
        let bytes = pixels.bytes();
        let side = gpu.max_side();
        if pixels.width > side || pixels.height > side {
            tracing::warn!(target: "ned_render", "image {id:?} of {}x{} is larger than the adapter's textures ({side})", pixels.width, pixels.height);
            self.oversized.retain(|old| bank().get(*old).is_some());
            self.oversized.insert(id);
            return Upload::Never;
        }
        if let Some(&upload) = self.making.get(&id) {
            return upload;
        }
        if bytes >= WORKER_BYTES && self.making.len() >= MAX_WORKERS {
            self.queued = true;
            // Workers started before a waker was installed cannot signal a free slot.
            return if self.making.values().any(|&upload| upload == Upload::Worker) {
                Upload::Worker
            } else {
                Upload::Waits
            };
        }
        if bytes >= WORKER_BYTES
            && let Some(upload) = self.make_beside(gpu, id, pixels.clone())
        {
            return upload;
        }
        // If the worker couldn't start, charge the fallback upload to the render thread's budget.
        if bytes > room {
            return Upload::Deferred;
        }
        let texture = texture_of(&gpu.device, &gpu.queue, &pixels);
        self.adopt(gpu, id, texture);
        Upload::Done(bytes)
    }

    fn make_beside(&mut self, gpu: &Gpu, id: ImageId, pixels: Arc<Pixels>) -> Option<Upload> {
        let (device, queue, made) = (gpu.device.clone(), gpu.queue.clone(), self.making_tx.clone());
        let wake = self.wake.clone();
        let started = ned_base::thread::builder()
            .name("ned-image-texture".to_owned())
            .spawn(move || {
                // The layer may be gone by then, and the texture with it.
                if made.send((id, texture_of(&device, &queue, &pixels))).is_ok()
                    && let Some(wake) = wake
                {
                    wake(id);
                }
            });
        match started {
            Ok(_) => {
                let upload = if self.wake.is_some() {
                    Upload::Worker
                } else {
                    Upload::Waits
                };
                self.making.insert(id, upload);
                Some(upload)
            }
            Err(err) => {
                tracing::warn!(target: "ned_render", "no worker for image {id:?}'s texture: {err}");
                None
            }
        }
    }

    fn adopt(&mut self, gpu: &Gpu, id: ImageId, texture: ImageTexture) {
        if self.pipeline.is_none() {
            self.pipeline = Some(Pipeline::new(gpu, self.format));
        }
        let Some(pipeline) = &self.pipeline else {
            return;
        };
        let view = texture
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("ned.image.bind"),
            layout: &pipeline.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&pipeline.sampler),
                },
            ],
        });
        let bytes = u64::from(texture.size.0) * u64::from(texture.size.1) * 4;
        self.textures.insert(
            id,
            Texture {
                size: texture.size,
                bind_group,
            },
            bytes,
            self.frame,
        );
    }
}

#[derive(Debug)]
struct ImageTexture {
    texture: wgpu::Texture,
    size: (u32, u32),
}

/// The upload reaches the GPU with the queue's next submission.
fn texture_of(device: &wgpu::Device, queue: &wgpu::Queue, pixels: &Pixels) -> ImageTexture {
    let size = wgpu::Extent3d {
        width: pixels.width,
        height: pixels.height,
        depth_or_array_layers: 1,
    };
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("ned.image"),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture: &texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        &pixels.rgba,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(pixels.width * 4),
            rows_per_image: Some(pixels.height),
        },
        size,
    );
    ImageTexture {
        texture,
        size: (pixels.width, pixels.height),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Upload {
    /// A background worker will wake the UI when its texture is ready.
    Worker,
    Done(u64),
    Deferred,
    /// No worker will wake the UI for this upload. Poll on the next frame.
    Waits,
    /// Skip retries when the bank has no pixels or the image exceeds the device limit.
    Never,
}

/// Clip texture coordinates along with the rectangle so the shader needs no clip.
pub(crate) fn instance(draw: &ImageDraw, size: (u32, u32)) -> Option<ImageInstance> {
    let rect = edges(draw.rect);
    let (tw, th) = (f64::from(size.0.max(1)), f64::from(size.1.max(1)));
    let (rw, rh) = (rect[2] - rect[0], rect[3] - rect[1]);
    let placed = match draw.fit {
        ImageFit::Stretch => rect,
        ImageFit::Contain | ImageFit::Cover => {
            let scale = if draw.fit == ImageFit::Contain {
                (rw / tw).min(rh / th)
            } else {
                (rw / tw).max(rh / th)
            };
            let (w, h) = (tw * scale, th * scale);
            let (x, y) = (rect[0] + (rw - w) / 2.0, rect[1] + (rh - h) / 2.0);
            [x, y, x + w, y + h]
        }
        ImageFit::Actual => [rect[0], rect[1], rect[0] + tw, rect[1] + th],
    };
    let mut clip = edges(draw.clip);
    if matches!(draw.fit, ImageFit::Cover | ImageFit::Actual) {
        clip = [
            clip[0].max(rect[0]),
            clip[1].max(rect[1]),
            clip[2].min(rect[2]),
            clip[3].min(rect[3]),
        ];
    }
    let shown = [
        placed[0].max(clip[0]),
        placed[1].max(clip[1]),
        placed[2].min(clip[2]),
        placed[3].min(clip[3]),
    ];
    if shown[0] >= shown[2] || shown[1] >= shown[3] {
        return None;
    }
    let (pw, ph) = (placed[2] - placed[0], placed[3] - placed[1]);
    let u = |x: f64| ((x - placed[0]) / pw) as f32;
    let v = |y: f64| ((y - placed[1]) / ph) as f32;
    Some(ImageInstance {
        dst: shown.map(|e| e as f32),
        uv: [u(shown[0]), v(shown[1]), u(shown[2]), v(shown[3])],
    })
}

fn edges(rect: RectPx) -> [f64; 4] {
    let (x, y) = (f64::from(rect.x), f64::from(rect.y));
    [x, y, x + f64::from(rect.w), y + f64::from(rect.h)]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: i32, y: i32, w: u32, h: u32) -> RectPx {
        RectPx { x, y, w, h }
    }

    fn draw(fit: ImageFit, at: RectPx, clip: RectPx) -> ImageDraw {
        ImageDraw {
            id: ImageId(1),
            fit,
            rect: at,
            clip,
            layer: 0,
        }
    }

    #[cfg(feature = "offscreen")]
    #[test]
    fn a_capture_ignores_a_finished_upload_from_a_previous_view() {
        let shared = crate::offscreen::tests::renderer(128);
        let gpu = shared.as_ref().expect("shared renderer").gpu();
        let mut layer = ImageLayer::new(gpu, TargetFormat::OFFSCREEN);
        let id = ImageId(901);
        layer.making.insert(id, Upload::Waits);
        layer.prepare(gpu, &[]);
        let pixels = Pixels {
            width: 1,
            height: 1,
            rgba: Arc::from([255; 4]),
        };
        let texture = texture_of(&gpu.device, &gpu.queue, &pixels);
        layer.making_tx.send((id, texture)).expect("upload delivered");
        assert!(!layer.wait_for_upload(gpu, std::time::Duration::ZERO));
        assert!(layer.making.contains_key(&id));
    }

    #[cfg(feature = "offscreen")]
    #[test]
    fn a_new_view_can_wait_for_a_worker_busy_with_another_picture() {
        let shared = crate::offscreen::tests::renderer(128);
        let gpu = shared.as_ref().expect("shared renderer").gpu();
        let mut layer = ImageLayer::new(gpu, TargetFormat::OFFSCREEN);
        let id = ImageId(904);
        let area = rect(0, 0, 10, 10);
        let picture = ImageDraw {
            id,
            ..draw(ImageFit::Contain, area, area)
        };
        bank().put(
            id,
            Arc::new(Pixels {
                width: 1024,
                height: 1024,
                rgba: vec![0; WORKER_BYTES as usize].into(),
            }),
        );

        // Installing a waker here can't change how the old view's workers signal completion.
        layer.wake = Some(Arc::new(|_| {}));
        for (upload, poll) in [(Upload::Waits, true), (Upload::Worker, false)] {
            for n in 0..MAX_WORKERS {
                layer.making.insert(ImageId(n as u64), upload);
            }
            layer.prepare(gpu, &[picture]);
            assert!(layer.queued);
            assert_eq!(layer.pending(), poll);
            assert!(!layer.making.contains_key(&id));
        }
        layer.prepare(gpu, &[]);
        assert!(!layer.queued && !layer.pending());
        bank().remove(id);
    }

    #[test]
    fn textures_stay_within_their_budget_never_evicting_the_frames() {
        let mut lru: Lru<()> = Lru::default();
        let picture = 16 * 1024 * 1024;
        for frame in 1..=5 {
            lru.insert(ImageId(frame), (), picture, frame);
            lru.evict(TEXTURE_BUDGET, frame);
            assert!(
                lru.bytes <= TEXTURE_BUDGET,
                "{} bytes in frame {frame}",
                lru.bytes
            );
        }
        assert!(!lru.contains(ImageId(1)), "the least recently drawn went first");
        assert!(lru.touch(ImageId(2), 6).is_some());
        for id in [7, 8] {
            lru.insert(ImageId(id), (), picture, 6);
        }
        lru.evict(TEXTURE_BUDGET, 6);
        assert!(lru.contains(ImageId(2)) && lru.contains(ImageId(7)) && lru.contains(ImageId(8)));
        assert!(lru.bytes <= TEXTURE_BUDGET, "older ones went: {}", lru.bytes);
        lru.insert(ImageId(9), (), 5 * picture, 6);
        lru.evict(TEXTURE_BUDGET, 6);
        assert!(
            lru.contains(ImageId(9)),
            "a frame keeps what it draws, over the budget if it must"
        );
    }

    #[test]
    fn the_container_clips_the_picture_and_its_texture_coordinates() {
        use ImageFit::{Actual, Contain, Cover, Stretch};

        let area = rect(0, 0, 100, 50);
        let large = rect(0, 0, 400, 400);
        let clip = rect(0, 0, 100, 100);
        let contain = (draw(Contain, area, area), (20, 20));
        let cover = (draw(Cover, area, large), (20, 20));
        let actual = (draw(Actual, rect(10, 10, 5, 5), large), (10, 10));
        let stretch = (draw(Stretch, rect(-50, 0, 200, 100), clip), (200, 100));
        for ((image, size), dst, uv) in [
            (contain, [25.0, 0.0, 75.0, 50.0], [0.0, 0.0, 1.0, 1.0]),
            (cover, [0.0, 0.0, 100.0, 50.0], [0.0, 0.25, 1.0, 0.75]),
            (actual, [10.0, 10.0, 15.0, 15.0], [0.0, 0.0, 0.5, 0.5]),
            (stretch, [0.0, 0.0, 100.0, 100.0], [0.25, 0.0, 0.75, 1.0]),
        ] {
            let shown = instance(&image, size).map(|i| (i.dst, i.uv));
            assert_eq!(shown, Some((dst, uv)), "{:?}", image.fit);
        }
        let gone = draw(Stretch, rect(200, 0, 10, 10), clip);
        assert!(instance(&gone, (10, 10)).is_none());
    }
}
