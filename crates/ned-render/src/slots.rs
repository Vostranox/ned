// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Per-row slots in the instance buffer.
//! Draw each layer's background arena before its glyph arena so overhanging glyphs survive.
//! The GPU draws through the last part, so holes and unused tails must contain zero-sized quads.
//! Batch whole arenas because one draw call can cost as much CPU time as preparing six rows.
//! When a pending glyph arrives, invalidate every slot marked `PageMask::WAITING`.

use std::ops::Range;

use crate::atlas::PageMask;
use crate::quad::Quad;

/// Slot shapes size the arenas. Each part is sized from the row's actual quad count.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct SlotShape {
    pub bg: u32,
    pub fg: u32,
    pub layer: u16,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Part {
    /// Its first instance, from the arena's start.
    at: u32,
    room: u32,
    /// A new part counts its entire room as used so the first write clears any previous contents.
    used: u32,
}

#[derive(Debug, Default)]
struct Arena {
    start: u32,
    room: u32,
    parts: Regions,
}

impl Arena {
    fn drawn(&self) -> Range<u32> {
        self.start..self.start + self.parts.end
    }

    /// Allow a row's worth of holes (256 quads) on top of the proportional limit.
    /// Holes still cost vertex work even when their quads have zero size.
    fn wasteful(&self) -> bool {
        self.parts.end - self.parts.live > self.parts.live / 4 + 256
    }
}

#[derive(Clone, Debug)]
struct Slot {
    shape: SlotShape,
    layer: usize,
    bg: Part,
    fg: Part,
    sig: Option<u64>,
    pages: PageMask,
}

impl Slot {
    fn new(shape: SlotShape, layer: usize) -> Slot {
        Slot {
            shape,
            layer,
            bg: Part::default(),
            fg: Part::default(),
            sig: None,
            pages: PageMask::NONE,
        }
    }
}

#[derive(Debug)]
struct Layer {
    number: u16,
    slots: Range<usize>,
    bg: Arena,
    fg: Arena,
}

#[derive(Debug, Default)]
struct Regions {
    /// Free ranges below `end`, sorted, never touching each other or `end`.
    free: Vec<Range<u32>>,
    end: u32,
    live: u32,
}

/// Room the buffer may waste on holes between arenas before every layer is laid out anew.
const PACK_SLACK: u32 = 4096;

impl Regions {
    fn alloc(&mut self, len: u32, limit: u32) -> Option<u32> {
        if len == 0 {
            return Some(0);
        }
        let start = match self
            .free
            .iter()
            .position(|r| r.end.min(limit).saturating_sub(r.start) >= len)
        {
            Some(index) => {
                let range = &mut self.free[index];
                let start = range.start;
                range.start += len;
                if range.start == range.end {
                    self.free.remove(index);
                }
                start
            }
            None => {
                let end = self.end.checked_add(len).filter(|end| *end <= limit)?;
                std::mem::replace(&mut self.end, end)
            }
        };
        self.live += len;
        Some(start)
    }

    fn release(&mut self, start: u32, len: u32) {
        if len == 0 {
            return;
        }
        self.live -= len;
        let at = self.free.partition_point(|r| r.start < start);
        self.free.insert(at, start..start + len);
        if at + 1 < self.free.len() && self.free[at].end == self.free[at + 1].start {
            self.free[at].end = self.free.remove(at + 1).end;
        }
        let at = if at > 0 && self.free[at - 1].end == self.free[at].start {
            self.free[at - 1].end = self.free.remove(at).end;
            at - 1
        } else {
            at
        };
        if self.free[at].end == self.end {
            self.end = self.free.remove(at).start;
        }
    }

    fn fragmented(&self) -> bool {
        self.end > 2 * self.live + PACK_SLACK
    }
}

/// `src`, `dst` and `len` count quads in the staging and instance buffers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Copy {
    src: u32,
    dst: u32,
    len: u32,
}

pub(crate) struct SlotTable {
    instances: wgpu::Buffer,
    capacity: u32,
    slots: Vec<Slot>,
    layers: Vec<Layer>,
    space: Regions,
    /// A layer was laid out anew while rows were being written: rows written before must be rebuilt.
    replanned: bool,
    staging: Vec<Quad>,
    copies: Vec<Copy>,
    belt: wgpu::util::StagingBelt,
    /// Copies recorded and not submitted yet; frames prepared without being drawn keep adding to it.
    uploads: Option<wgpu::CommandEncoder>,
    /// How many slots read each atlas page, by page bit.
    readers: [u32; 16],
    displayed: PageMask,
    own_floats: Vec<u16>,
}

/// 64 KiB fits several dirty rows and keeps mapping costs low. The belt grows for full redraws.
const CHUNK_BYTES: u64 = 64 << 10;

const QUAD_BYTES: u64 = size_of::<Quad>() as u64;

impl SlotTable {
    pub fn new(device: &wgpu::Device) -> SlotTable {
        SlotTable {
            instances: instance_buffer(device, 1),
            capacity: 1,
            slots: Vec::new(),
            layers: Vec::new(),
            space: Regions::default(),
            replanned: false,
            staging: Vec::new(),
            copies: Vec::new(),
            belt: wgpu::util::StagingBelt::new(device.clone(), CHUNK_BYTES),
            uploads: None,
            readers: [0; 16],
            displayed: PageMask::NONE,
            own_floats: Vec::new(),
        }
    }

    /// Shapes must be in layer order. A slot keeps its contents at the same index within its
    /// layer if its shape is unchanged and the layer keeps its layout.
    pub fn layout(&mut self, shapes: &[SlotShape]) -> bool {
        let unchanged = shapes.len() == self.slots.len()
            && shapes
                .iter()
                .zip(&self.slots)
                .all(|(shape, slot)| *shape == slot.shape);
        if unchanged {
            return self.tidy();
        }
        let mut old_slots: Vec<Option<Slot>> =
            std::mem::take(&mut self.slots).into_iter().map(Some).collect();
        let mut old_layers: Vec<Option<Layer>> =
            std::mem::take(&mut self.layers).into_iter().map(Some).collect();
        for group in shapes.chunk_by(|a, b| a.layer == b.layer) {
            let index = self.layers.len();
            let first = self.slots.len();
            let number = group[0].layer;
            let found = old_layers
                .iter_mut()
                .find(|layer| layer.as_ref().is_some_and(|l| l.number == number))
                .and_then(Option::take);
            let Some(mut layer) = found else {
                self.slots
                    .extend(group.iter().map(|shape| Slot::new(*shape, index)));
                let empty = Layer {
                    number,
                    slots: first..self.slots.len(),
                    bg: Arena::default(),
                    fg: Arena::default(),
                };
                self.layers.push(empty);
                self.replan(index, (0, 0));
                continue;
            };
            let before = layer.slots.clone();
            for (j, shape) in group.iter().enumerate() {
                let old = before.clone().nth(j).and_then(|old| old_slots[old].take());
                match old {
                    Some(slot) if slot.shape == *shape => self.slots.push(Slot { layer: index, ..slot }),
                    other => {
                        if let Some(slot) = other {
                            self.give_back(&mut layer, &slot);
                        }
                        self.slots.push(Slot::new(*shape, index));
                    }
                }
            }
            for old in before.skip(group.len()) {
                if let Some(slot) = old_slots[old].take() {
                    self.give_back(&mut layer, &slot);
                }
            }
            layer.slots = first..self.slots.len();
            let (bg, fg) = sum_shapes(group);
            let crowded = layer.bg.room < bg || layer.fg.room < fg;
            let replan = crowded || layer.bg.wasteful() || layer.fg.wasteful();
            self.layers.push(layer);
            if replan {
                self.replan(index, (0, 0));
            }
        }
        for layer in old_layers.into_iter().flatten() {
            self.space.release(layer.bg.start, layer.bg.room);
            self.space.release(layer.fg.start, layer.fg.room);
        }
        if self.space.fragmented() {
            self.pack();
        }
        self.recount();
        true
    }

    fn tidy(&mut self) -> bool {
        let mut tidied = false;
        for index in 0..self.layers.len() {
            let layer = &self.layers[index];
            if layer.bg.wasteful() || layer.fg.wasteful() {
                self.replan(index, (0, 0));
                tidied = true;
            }
        }
        tidied
    }

    pub fn is_current(&self, slot: usize, sig: u64) -> bool {
        self.slots.get(slot).is_some_and(|s| s.sig == Some(sig))
    }

    pub fn invalidate(&mut self) {
        for slot in &mut self.slots {
            slot.sig = None;
        }
    }

    pub fn invalidate_pages(&mut self, pages: PageMask) {
        if pages == PageMask::NONE {
            return;
        }
        for slot in &mut self.slots {
            if slot.pages.meets(pages) {
                slot.sig = None;
            }
        }
    }

    /// Release atlas pages only for rows that will be overwritten before the next draw.
    pub fn release(&mut self, slot: usize) {
        if let Some(entry) = self.slots.get_mut(slot) {
            let pages = std::mem::take(&mut entry.pages);
            self.count(pages, false);
        }
    }

    /// The atlas pages some slot reads: what is on screen, or about to be, and must not be evicted.
    pub fn displayed(&self) -> PageMask {
        self.displayed
    }

    pub fn take_replanned(&mut self) -> bool {
        std::mem::take(&mut self.replanned)
    }

    pub fn write(&mut self, slot: usize, sig: u64, (bg, fg): (&[Quad], &[Quad]), pages: PageMask) {
        let Some(entry) = self.slots.get(slot) else {
            return;
        };
        let needed = (len_of(bg), len_of(fg));
        let layer = entry.layer;
        if !self.fit(slot, needed) {
            // Reserve this row's full requirement so the retry fits in the empty arenas.
            self.replan(layer, needed);
            self.replanned = true;
            self.fit(slot, needed);
        }
        let entry = &self.slots[slot];
        let arenas = &self.layers[layer];
        let (bg_at, fg_at) = (arenas.bg.start + entry.bg.at, arenas.fg.start + entry.fg.at);
        let used = (entry.bg.used, entry.fg.used);
        self.stage(bg_at, bg, used.0);
        self.stage(fg_at, fg, used.1);
        let entry = &mut self.slots[slot];
        (entry.bg.used, entry.fg.used) = needed;
        entry.sig = Some(sig);
        let before = std::mem::replace(&mut entry.pages, pages);
        if before != pages {
            self.count(before, false);
            self.count(pages, true);
        }
    }

    fn fit(&mut self, slot: usize, needed: (u32, u32)) -> bool {
        let entry = &self.slots[slot];
        let layer = entry.layer;
        let mut parts = [entry.bg, entry.fg];
        let mut fits = true;
        for (part, (kind, needed)) in parts.iter_mut().zip([(0, needed.0), (1, needed.1)]) {
            if needed <= part.room {
                continue;
            }
            let arenas = &mut self.layers[layer];
            let arena = if kind == 0 { &mut arenas.bg } else { &mut arenas.fg };
            let old = *part;
            arena.parts.release(old.at, old.room);
            let hole = old.room > 0 && old.at < arena.parts.end;
            let (start, limit) = (arena.start, arena.room);
            let room = fitted(needed);
            let at = arena.parts.alloc(room, limit);
            if hole {
                self.clear(start + old.at, old.used);
            }
            match at {
                Some(at) => *part = Part { at, room, used: room },
                None => {
                    *part = Part::default();
                    fits = false;
                }
            }
        }
        let entry = &mut self.slots[slot];
        [entry.bg, entry.fg] = parts;
        fits
    }

    fn give_back(&mut self, layer: &mut Layer, slot: &Slot) {
        for (arena, part) in [(&mut layer.bg, slot.bg), (&mut layer.fg, slot.fg)] {
            arena.parts.release(part.at, part.room);
            if part.room > 0 && part.at < arena.parts.end {
                let start = arena.start + part.at;
                self.clear(start, part.used);
            }
        }
    }

    fn replan(&mut self, layer: usize, extra: (u32, u32)) {
        let range = self.layers[layer].slots.clone();
        // A retry must also accommodate earlier rows whose parts outgrew
        // their estimates, otherwise a dense layer can repeat the same plan.
        let (mut bg, mut fg) = (0u32, 0u32);
        for index in range {
            let slot = &mut self.slots[index];
            bg = bg.saturating_add(slot.bg.room.max(slot.shape.bg));
            fg = fg.saturating_add(slot.fg.room.max(slot.shape.fg));
            (slot.bg, slot.fg, slot.sig) = (Part::default(), Part::default(), None);
            let pages = std::mem::take(&mut slot.pages);
            self.count(pages, false);
        }
        let old = &self.layers[layer];
        let old = [(old.bg.start, old.bg.room), (old.fg.start, old.fg.room)];
        for (start, room) in old {
            self.space.release(start, room);
        }
        let bg = self.arena(arena_room(bg.saturating_add(fitted(extra.0))));
        let fg = self.arena(arena_room(fg.saturating_add(fitted(extra.1))));
        let target = &mut self.layers[layer];
        (target.bg, target.fg) = (bg, fg);
    }

    fn arena(&mut self, room: u32) -> Arena {
        Arena {
            start: self.space.alloc(room, u32::MAX).unwrap_or(self.space.end),
            room,
            parts: Regions::default(),
        }
    }

    fn pack(&mut self) {
        self.space = Regions::default();
        for layer in &mut self.layers {
            layer.bg = Arena::default();
            layer.fg = Arena::default();
        }
        for index in 0..self.layers.len() {
            self.replan(index, (0, 0));
        }
    }

    fn recount(&mut self) {
        self.readers = [0; 16];
        self.displayed = PageMask::NONE;
        for index in 0..self.slots.len() {
            let pages = self.slots[index].pages;
            self.count(pages, true);
        }
    }

    fn count(&mut self, pages: PageMask, add: bool) {
        if pages == PageMask::NONE {
            return;
        }
        for (bit, readers) in self.readers.iter_mut().enumerate() {
            let page = PageMask(1 << bit);
            if !pages.meets(page) {
                continue;
            }
            *readers = if add {
                *readers + 1
            } else {
                readers.saturating_sub(1)
            };
            self.displayed = if *readers > 0 {
                self.displayed.with(page)
            } else {
                PageMask(self.displayed.0 & !page.0)
            };
        }
    }

    fn stage(&mut self, start: u32, quads: &[Quad], used: u32) {
        let count = len_of(quads);
        let len = count.max(used);
        if len == 0 {
            return;
        }
        let src = len_of(&self.staging);
        self.staging.extend_from_slice(quads);
        self.staging
            .resize(self.staging.len() + (len - count) as usize, Quad::default());
        self.copies.push(Copy { src, dst: start, len });
    }

    fn clear(&mut self, start: u32, len: u32) {
        self.stage(start, &[], len);
    }

    /// Discarding staged clears leaves stale quads in released parts. Rebuild every layer.
    pub fn discard_staged(&mut self) {
        self.staging.clear();
        self.copies.clear();
        self.pack();
        self.readers = [0; 16];
        self.displayed = PageMask::NONE;
        self.replanned = false;
    }

    /// The staging belt avoids a Vulkan buffer allocation per `queue.write_buffer` call.
    /// Returns bytes copied, including clears.
    pub fn upload(&mut self, device: &wgpu::Device) -> u64 {
        self.reserve(device);
        let Some(size) = wgpu::BufferSize::new(self.staging.len() as u64 * QUAD_BYTES) else {
            return 0;
        };
        let encoder = self.uploads.get_or_insert_with(|| upload_encoder(device));
        let slice = self.belt.allocate(size, copy_alignment());
        let (chunk, base) = (slice.buffer().clone(), slice.offset());
        match slice.get_mapped_range_mut() {
            Ok(mut view) => view.copy_from_slice(bytemuck::cast_slice(&self.staging)),
            Err(err) => {
                // The belt should hand out mapped chunks. Rebuild next frame to avoid drawing stale slots.
                tracing::error!(target: "ned_render", %err, "staging chunk not mapped");
                self.discard_staged();
                return 0;
            }
        }
        for copy in self.copies.drain(..) {
            encoder.copy_buffer_to_buffer(
                &chunk,
                base + u64::from(copy.src) * QUAD_BYTES,
                &self.instances,
                u64::from(copy.dst) * QUAD_BYTES,
                u64::from(copy.len) * QUAD_BYTES,
            );
        }
        self.staging.clear();
        size.get()
    }

    /// Copy retained slots before uploading this frame's changes.
    fn reserve(&mut self, device: &wgpu::Device) {
        let needed = self.space.end.max(1);
        if needed <= self.capacity {
            return;
        }
        let capacity = needed.saturating_add(needed / 2);
        let instances = instance_buffer(device, capacity);
        let encoder = self.uploads.get_or_insert_with(|| upload_encoder(device));
        encoder.copy_buffer_to_buffer(
            &self.instances,
            0,
            &instances,
            0,
            u64::from(self.capacity) * QUAD_BYTES,
        );
        self.instances = instances;
        self.capacity = capacity;
    }

    /// Submit these copies before drawing the slots.
    pub fn take_uploads(&mut self) -> Option<wgpu::CommandBuffer> {
        let encoder = self.uploads.take()?;
        self.belt.finish_and_recall_on_submit(&encoder);
        Some(encoder.finish())
    }

    /// These floats share the frame's background opacity.
    pub fn set_own_floats(&mut self, layers: &[u16]) {
        self.own_floats.clear();
        self.own_floats.extend_from_slice(layers);
    }

    pub fn is_own_float(&self, layer: u16) -> bool {
        self.own_floats.contains(&layer)
    }

    /// Callbacks must restore the pipeline and bind group. Each layer rebinds the instance buffer.
    pub fn draw(
        &self,
        pass: &mut wgpu::RenderPass<'_>,
        mut backgrounds: impl FnMut(&mut wgpu::RenderPass<'_>, u16, Range<u32>),
        mut glyphs: impl FnMut(&mut wgpu::RenderPass<'_>, Range<u32>),
        mut after: impl FnMut(&mut wgpu::RenderPass<'_>, u16),
    ) {
        // The base layer can consist solely of pictures. Float layers
        // always have a frame slot.
        if self.layers.first().is_none_or(|layer| layer.number != 0) {
            after(pass, 0);
        }
        for layer in &self.layers {
            pass.set_vertex_buffer(0, self.instances.slice(..));
            let (under, foreground) = (layer.bg.drawn(), layer.fg.drawn());
            if !under.is_empty() {
                backgrounds(pass, layer.number, under);
            }
            if !foreground.is_empty() {
                glyphs(pass, foreground);
            }
            after(pass, layer.number);
        }
    }
}

fn sum_shapes<'a>(shapes: impl IntoIterator<Item = &'a SlotShape>) -> (u32, u32) {
    shapes.into_iter().fold((0, 0), |(bg, fg), shape| {
        (bg.saturating_add(shape.bg), fg.saturating_add(shape.fg))
    })
}

/// Leave room for a few keystrokes without moving the part.
fn fitted(needed: u32) -> u32 {
    if needed == 0 {
        0
    } else {
        needed.saturating_add(needed / 8).saturating_add(4)
    }
}

/// Room beyond the last part costs memory but no GPU time.
fn arena_room(need: u32) -> u32 {
    need.saturating_add(need / 2).saturating_add(64)
}

fn len_of(quads: &[Quad]) -> u32 {
    u32::try_from(quads.len()).unwrap_or(u32::MAX)
}

fn copy_alignment() -> wgpu::BufferSize {
    const { wgpu::BufferSize::new(wgpu::COPY_BUFFER_ALIGNMENT).unwrap() }
}

fn upload_encoder(device: &wgpu::Device) -> wgpu::CommandEncoder {
    device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("ned.uploads"),
    })
}

fn instance_buffer(device: &wgpu::Device, quads: u32) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("ned.quads"),
        size: u64::from(quads) * QUAD_BYTES,
        usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::COPY_SRC,
        mapped_at_creation: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn free(regions: &Regions) -> Vec<(u32, u32)> {
        regions.free.iter().map(|r| (r.start, r.end)).collect()
    }

    #[test]
    fn released_regions_merge_with_their_neighbours_and_the_end() {
        let mut regions = Regions::default();
        let starts: Vec<u32> = (0..4)
            .map(|_| regions.alloc(10, u32::MAX).expect("room"))
            .collect();
        regions.release(starts[0], 10);
        regions.release(starts[2], 10);
        assert_eq!(free(&regions), [(0, 10), (20, 30)]);
        regions.release(starts[1], 10);
        assert_eq!(free(&regions), [(0, 30)], "three holes in a row are one");
        regions.release(starts[3], 10);
        assert_eq!(
            (regions.free.len(), regions.end, regions.live),
            (0, 0, 0),
            "a hole at the end is no hole"
        );
    }
}
