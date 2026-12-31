// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Glyphs stay at fixed texels until their whole page is evicted. Protect pages read by slots
//! and the row under construction, then invalidate cached entries for any evicted pages.

use etagere::{BucketedAtlasAllocator, size2};

use crate::gpu::Gpu;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Plane {
    /// Grayscale coverage, tinted when drawn.
    Mask,
    /// Four channels: LCD subpixel coverage, tinted when drawn, and premultiplied colour glyphs (emoji).
    Rgba,
}

pub(crate) const MAX_PAGES: usize = 6;

/// Mask pages use the low byte. RGBA pages share the high byte with [`PageMask::WAITING`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct PageMask(pub u16);

impl PageMask {
    pub const NONE: PageMask = PageMask(0);
    /// A row waits for a glyph from `ned-glyph`.
    pub const WAITING: PageMask = PageMask(1 << 15);

    pub fn of(plane: Plane, index: u8) -> PageMask {
        let base = match plane {
            Plane::Mask => 0,
            Plane::Rgba => 8,
        };
        PageMask(1 << (base + u16::from(index)))
    }

    #[must_use]
    pub fn with(self, other: PageMask) -> PageMask {
        PageMask(self.0 | other.0)
    }

    pub fn meets(self, other: PageMask) -> bool {
        self.0 & other.0 != 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AtlasRegion {
    pub page: u8,
    /// The texels: x, y, width, height.
    pub uv: [u16; 4],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AtlasFull;

struct Page {
    alloc: BucketedAtlasAllocator,
    last_used: u64,
}

#[derive(Clone, Copy, Debug)]
enum Tier {
    Row,
    Frame,
    Old,
}

struct PageSet {
    plane: Plane,
    format: wgpu::TextureFormat,
    side: u32,
    max_pages: usize,
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    pages: Vec<Page>,
    bytes_per_texel: u32,
    evicted: PageMask,
}

impl PageSet {
    fn new(device: &wgpu::Device, plane: Plane, side: u32, max_pages: usize) -> PageSet {
        let format = match plane {
            Plane::Mask => wgpu::TextureFormat::R8Unorm,
            Plane::Rgba => wgpu::TextureFormat::Rgba8Unorm,
        };
        let (texture, view) = array_texture(device, plane, format, side, 1);
        PageSet {
            plane,
            format,
            side,
            max_pages: max_pages.clamp(1, MAX_PAGES),
            texture,
            view,
            pages: vec![Page::new(side)],
            bytes_per_texel: format.block_copy_size(None).unwrap_or(4),
            evicted: PageMask::NONE,
        }
    }

    fn bytes(&self) -> u64 {
        let pages = u64::try_from(self.pages.len()).unwrap_or(u64::MAX);
        u64::from(self.side).pow(2) * u64::from(self.bytes_per_texel) * pages
    }

    fn fits(&self, (w, h): (u32, u32)) -> bool {
        // Leave a one-pixel gap between glyphs, as required by padded().
        w < self.side && h < self.side
    }

    /// At the page limit, filling gaps on old pages can spread a single row across every page,
    /// leaving none eligible for eviction. Reuse a whole old page instead.
    fn allocate(
        &mut self,
        gpu: &Gpu,
        (w, h): (u32, u32),
        frame: u64,
        in_use: PageMask,
    ) -> Result<(u8, u32, u32), AtlasFull> {
        if !self.fits((w, h)) {
            return Err(AtlasFull);
        }
        let size = padded(w, h).ok_or(AtlasFull)?;
        let plane = self.plane;
        let reads = |index: usize| in_use.meets(PageMask::of(plane, page_index(index)));
        let below_limit = self.pages.len() < self.max_pages;
        for tier in [Tier::Row, Tier::Frame, Tier::Old] {
            for (index, page) in self.pages.iter_mut().enumerate() {
                let eligible = match tier {
                    Tier::Row => reads(index),
                    Tier::Frame => !reads(index) && page.last_used == frame,
                    Tier::Old => below_limit && page.last_used < frame && !reads(index),
                };
                if !eligible {
                    continue;
                }
                if let Some(at) = page.alloc.allocate(size) {
                    let (x, y) = corner(at.rectangle.min).ok_or(AtlasFull)?;
                    return Ok((page_index(index), x, y));
                }
            }
        }
        if below_limit {
            self.grow(gpu);
            let index = self.pages.len() - 1;
            let at = self.pages[index].alloc.allocate(size).ok_or(AtlasFull)?;
            let (x, y) = corner(at.rectangle.min).ok_or(AtlasFull)?;
            return Ok((page_index(index), x, y));
        }
        let victim = self
            .pages
            .iter()
            .enumerate()
            .filter(|(index, page)| page.last_used < frame && !reads(*index))
            .min_by_key(|(_, page)| page.last_used)
            .map(|(index, _)| index)
            .ok_or(AtlasFull)?;
        let page = &mut self.pages[victim];
        page.alloc.clear();
        // Emptied whether or not the bitmap then fits: what the page held is gone either way.
        self.evicted = self.evicted.with(PageMask::of(plane, page_index(victim)));
        let at = page.alloc.allocate(size).ok_or(AtlasFull)?;
        let (x, y) = corner(at.rectangle.min).ok_or(AtlasFull)?;
        Ok((page_index(victim), x, y))
    }

    /// Submit the copy after queued uploads to the old texture so the new layers include them.
    fn grow(&mut self, gpu: &Gpu) {
        let layers = u32::try_from(self.pages.len()).unwrap_or(u32::MAX);
        let (texture, view) = array_texture(&gpu.device, self.plane, self.format, self.side, layers + 1);
        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("ned.atlas.grow"),
            });
        encoder.copy_texture_to_texture(
            self.texture.as_image_copy(),
            texture.as_image_copy(),
            wgpu::Extent3d {
                width: self.side,
                height: self.side,
                depth_or_array_layers: layers,
            },
        );
        gpu.queue.submit([encoder.finish()]);
        self.texture = texture;
        self.view = view;
        self.pages.push(Page::new(self.side));
    }

    fn upload(&self, queue: &wgpu::Queue, page: u8, (x, y): (u32, u32), (w, h): (u32, u32), data: &[u8]) {
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &self.texture,
                mip_level: 0,
                origin: wgpu::Origin3d {
                    x,
                    y,
                    z: u32::from(page),
                },
                aspect: wgpu::TextureAspect::All,
            },
            data,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(w * self.bytes_per_texel),
                rows_per_image: Some(h),
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
    }

    fn touch(&mut self, pages: PageMask, frame: u64) {
        let plane = self.plane;
        for (index, page) in self.pages.iter_mut().enumerate() {
            if pages.meets(PageMask::of(plane, page_index(index))) {
                page.last_used = frame;
            }
        }
    }

    fn reset(&mut self) {
        for page in &mut self.pages {
            page.alloc.clear();
        }
        self.evicted = PageMask::NONE;
    }
}

impl Page {
    fn new(side: u32) -> Page {
        let side = i32::try_from(side).unwrap_or(i32::MAX);
        Page {
            alloc: BucketedAtlasAllocator::new(size2(side, side)),
            last_used: 0,
        }
    }
}

pub(crate) struct Atlas {
    mask: PageSet,
    rgba: PageSet,
    /// Bumped by every reset: texels handed out before are invalid.
    generation: u64,
    frame: u64,
    /// Bumped whenever a plane gets a new texture, which the bind group must name.
    views: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AtlasSides {
    pub mask: u32,
    pub rgba: u32,
    pub mask_pages: usize,
    pub rgba_pages: usize,
}

impl AtlasSides {
    /// Both formats use 4 MiB per page, for a total budget of 36 MiB.
    pub const DEFAULT: AtlasSides = AtlasSides {
        mask: 2048,
        rgba: 1024,
        mask_pages: 3,
        rgba_pages: 6,
    };
}

// Worker replies can outlive an entire renderer, including its atlas.
fn next_generation() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

impl Atlas {
    pub fn new(device: &wgpu::Device, sides: AtlasSides) -> Atlas {
        Atlas {
            mask: PageSet::new(device, Plane::Mask, sides.mask, sides.mask_pages),
            rgba: PageSet::new(device, Plane::Rgba, sides.rgba, sides.rgba_pages),
            generation: next_generation(),
            frame: 0,
            views: 0,
        }
    }

    pub fn mask_view(&self) -> &wgpu::TextureView {
        &self.mask.view
    }

    pub fn rgba_view(&self) -> &wgpu::TextureView {
        &self.rgba.view
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn views(&self) -> u64 {
        self.views
    }

    pub fn begin_frame(&mut self) {
        self.frame += 1;
    }

    /// Marks `pages` as read by the frame being prepared, so they are not evicted during it.
    pub fn touch(&mut self, pages: PageMask) {
        self.mask.touch(pages, self.frame);
        self.rgba.touch(pages, self.frame);
    }

    pub fn fits(&self, plane: Plane, size: (u32, u32)) -> bool {
        self.set(plane).fits(size)
    }

    /// Check [`Atlas::fits`] first. Oversized bitmaps also return [`AtlasFull`] but a reset can't help.
    pub fn insert(
        &mut self,
        gpu: &Gpu,
        plane: Plane,
        size: (u32, u32),
        data: &[u8],
        in_use: PageMask,
    ) -> Result<AtlasRegion, AtlasFull> {
        let set = match plane {
            Plane::Mask => &mut self.mask,
            Plane::Rgba => &mut self.rgba,
        };
        let layers = set.pages.len();
        let placed = set.allocate(gpu, size, self.frame, in_use);
        if set.pages.len() != layers {
            self.views += 1;
        }
        let (page, x, y) = placed?;
        set.upload(&gpu.queue, page, (x, y), size, data);
        set.pages[usize::from(page)].last_used = self.frame;
        let texel = |v: u32| u16::try_from(v).map_err(|_| AtlasFull);
        Ok(AtlasRegion {
            page,
            uv: [texel(x)?, texel(y)?, texel(size.0)?, texel(size.1)?],
        })
    }

    /// The pages emptied for new glyphs since the last call: whatever was drawn from them is gone.
    pub fn take_evicted(&mut self) -> PageMask {
        std::mem::take(&mut self.mask.evicted).with(std::mem::take(&mut self.rgba.evicted))
    }

    fn set(&self, plane: Plane) -> &PageSet {
        match plane {
            Plane::Mask => &self.mask,
            Plane::Rgba => &self.rgba,
        }
    }

    /// Forgets every glyph (the textures keep their memory and their pages) and bumps the generation.
    pub fn reset(&mut self) {
        self.mask.reset();
        self.rgba.reset();
        self.generation = next_generation();
    }

    /// Unlike a reset, drops extra pages and replaces the texture views.
    pub fn renew(&mut self, device: &wgpu::Device) {
        self.mask = PageSet::new(device, Plane::Mask, self.mask.side, self.mask.max_pages);
        self.rgba = PageSet::new(device, Plane::Rgba, self.rgba.side, self.rgba.max_pages);
        self.generation = next_generation();
        self.views += 1;
    }

    pub fn bytes(&self) -> u64 {
        self.mask.bytes() + self.rgba.bytes()
    }

    #[cfg(test)]
    pub fn pages(&self) -> (usize, usize) {
        (self.mask.pages.len(), self.rgba.pages.len())
    }
}

fn array_texture(
    device: &wgpu::Device,
    plane: Plane,
    format: wgpu::TextureFormat,
    side: u32,
    layers: u32,
) -> (wgpu::Texture, wgpu::TextureView) {
    let label = match plane {
        Plane::Mask => "ned.atlas.mask",
        Plane::Rgba => "ned.atlas.rgba",
    };
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width: side,
            height: side,
            depth_or_array_layers: layers,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::COPY_DST
            | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor {
        dimension: Some(wgpu::TextureViewDimension::D2Array),
        ..Default::default()
    });
    (texture, view)
}

fn padded(w: u32, h: u32) -> Option<etagere::Size> {
    let w = i32::try_from(w).ok()?.checked_add(1)?;
    let h = i32::try_from(h).ok()?.checked_add(1)?;
    Some(size2(w, h))
}

fn corner(min: etagere::Point) -> Option<(u32, u32)> {
    Some((u32::try_from(min.x).ok()?, u32::try_from(min.y).ok()?))
}

fn page_index(index: usize) -> u8 {
    u8::try_from(index).unwrap_or(u8::MAX)
}
