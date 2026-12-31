// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Shape one grapheme cluster at a time. Cache design units so all sizes share the result.
//! This allows emoji ligatures within a cluster while keeping adjacent grid cells independent.
//! Bound each face's cache because terminal output can contain arbitrary combining sequences.

use std::sync::Arc;

use harfrust::font::{Blob, Font};
use harfrust::{Buffer, ShapeOptions, ShaperFont};
use rustc_hash::FxHashMap;
use smallvec::SmallVec;

use super::book::{CLUSTER_CACHE, Face, FaceId, FontBook};

/// One glyph of a shaped cluster, in design units from the cluster's origin on the baseline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ShapedGlyph {
    pub glyph: u16,
    pub x: i32,
    /// Above the baseline.
    pub y: i32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Shaped {
    /// The glyphs, in visual order; glyphs the face lacks are left out.
    pub glyphs: SmallVec<[ShapedGlyph; 4]>,
    pub advance: i32,
    /// Multiply design units by `px / upem` to get pixels.
    pub upem: u16,
}

#[derive(Default)]
pub(crate) struct Shaper {
    /// `None` for a face harfrust cannot read.
    fonts: FxHashMap<FaceId, Option<Font>>,
    buffer: Option<Buffer>,
    shaped: FxHashMap<FaceId, FxHashMap<Box<str>, Shaped>>,
}

impl Shaper {
    pub fn shape(&mut self, book: &FontBook, face: FaceId, cluster: &str) -> Option<&Shaped> {
        let known = self
            .shaped
            .get(&face)
            .is_some_and(|clusters| clusters.contains_key(cluster));
        if !known {
            let shaped = self.run(book.face(face), face, cluster)?;
            let clusters = self.shaped.entry(face).or_default();
            if clusters.len() >= CLUSTER_CACHE {
                clusters.clear();
            }
            clusters.insert(cluster.into(), shaped);
        }
        self.shaped.get(&face)?.get(cluster)
    }

    fn run(&mut self, face: &Face, id: FaceId, cluster: &str) -> Option<Shaped> {
        let font = self.fonts.entry(id).or_insert_with(|| font_of(face)).as_ref()?;
        let shaper = ShaperFont::new(font);
        let mut buffer = self.buffer.take().unwrap_or_default();
        buffer.clear();
        buffer.push_str(cluster);
        buffer.guess_segment_properties();
        let shaped = match harfrust::shape(&shaper, &mut buffer, ShapeOptions::new()) {
            Ok(()) => Some(collect(&buffer, font.units_per_em())),
            Err(err) => {
                tracing::debug!(target: "ned_render", %err, cluster, "cluster not shaped");
                None
            }
        };
        self.buffer = Some(buffer);
        shaped
    }
}

/// Named instance numbers start at 1 in the font book and 0 in harfrust.
fn font_of(face: &Face) -> Option<Font> {
    let data: Arc<dyn AsRef<[u8]> + Send + Sync> = Arc::new(face.data().clone());
    let font = Font::new(Blob::from(data), face.index)?;
    match usize::from(face.source.instance).checked_sub(1) {
        Some(instance) => Some(font.instance_builder().named_instance(instance).build()),
        None => Some(font),
    }
}

fn collect(buffer: &Buffer, upem: u16) -> Shaped {
    let mut pen = 0;
    let mut glyphs = SmallVec::new();
    for (info, position) in buffer.glyph_infos().iter().zip(buffer.glyph_positions()) {
        if let Ok(glyph @ 1..) = u16::try_from(info.glyph_id) {
            glyphs.push(ShapedGlyph {
                glyph,
                x: pen + position.x_offset,
                y: position.y_offset,
            });
        }
        pen += position.x_advance;
    }
    Shaped {
        glyphs,
        advance: pen,
        upem,
    }
}
