// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Decoding runs off the core. Draw nothing until the texture is ready.

use std::fmt;
use std::sync::{Arc, OnceLock};

use parking_lot::RwLock;
use rustc_hash::FxHashMap;

use crate::view::RectPx;

/// Frame ids are process-wide texture cache keys, stable while cached at a given size.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ImageId(pub u64);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ImageFit {
    /// Scaled to fit inside the rectangle with its aspect ratio kept, centred.
    #[default]
    Contain,
    /// Scaled to cover the whole rectangle with its aspect ratio kept, centred and clipped.
    Cover,
    Stretch,
    /// Clip at decoded size from the top left.
    Actual,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Image {
    pub id: ImageId,
    /// Physical pixels relative to the first text row before `top_px`, or to the float's
    /// content box inside its border and padding. Clip to that container.
    pub rect: RectPx,
    pub fit: ImageFit,
}

/// Decoded pixels: premultiplied RGBA8 in sRGB, row after row.
#[derive(Clone, PartialEq, Eq)]
pub struct Pixels {
    pub width: u32,
    pub height: u32,
    pub rgba: Arc<[u8]>,
}

impl Pixels {
    pub fn bytes(&self) -> u64 {
        self.rgba.len() as u64
    }
}

impl fmt::Debug for Pixels {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pixels")
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Default)]
pub struct ImageBank(RwLock<FxHashMap<ImageId, Arc<Pixels>>>);

impl ImageBank {
    pub fn put(&self, id: ImageId, pixels: Arc<Pixels>) {
        self.0.write().insert(id, pixels);
    }

    /// The core may evict the pixels while a snapshot still refers to this id.
    pub fn get(&self, id: ImageId) -> Option<Arc<Pixels>> {
        self.0.read().get(&id).cloned()
    }

    /// The renderer keeps existing textures until its own LRU evicts them.
    pub fn remove(&self, id: ImageId) {
        self.0.write().remove(&id);
    }
}

pub fn bank() -> &'static ImageBank {
    static BANK: OnceLock<ImageBank> = OnceLock::new();
    BANK.get_or_init(ImageBank::default)
}
