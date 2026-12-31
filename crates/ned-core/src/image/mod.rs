// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Images decoded off the core and shown over a view's text area.
//! Keep frame IDs stable while cached because the renderer uses them as texture keys.

pub mod decode;
pub mod inline;

mod cache;
mod show;

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use image::RgbaImage;
use ned_display::ImageId;
pub use ned_display::image::Pixels;

use crate::registry::{RegisterError, Registrar};

pub use self::decode::{DecodeError, Format, Info, Mark, Sizing};
pub use self::inline::{clear_inline, place_inline, remove_inline};
pub use self::show::{
    Display, Resolver, Wheeler, Zoom, add_resolver, add_wheeler, display, fitted_scale, hide, info, provide,
    provide_marked, scrolled_offset, show, text_areas, wheel, withdraw,
};
pub(crate) use self::show::{PictureLine, animation_visibility, file_moved, picture_line};

crate::declare_options! {
    /// The memory the decoded pictures may take together, in megabytes: the least recently shown go
    /// first once they take more (the pictures windows show stay). The GPU's textures have a budget of
    /// their own, a fixed 64 MB, which this option does not change.
    pub CACHE_MB: i64 = "image.cache_mb", default 64,
        scopes GLOBAL, flags SAFE | PERSIST,
        type crate::option::OptType::Int { min: 1, max: 4096 };
}

/// The caller must premultiply RGB by alpha before handing pixels to the renderer.
pub(crate) fn pixels(image: RgbaImage) -> Pixels {
    let (width, height) = image.dimensions();
    Pixels {
        width,
        height,
        rgba: Arc::from(image.into_raw()),
    }
}

/// A new image id, unique in the process (the UI's texture cache is shared by every editor in it).
pub(crate) fn next_id() -> ImageId {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    ImageId(NEXT.fetch_add(1, Ordering::Relaxed))
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    reg.background("image", show::sync);
    Ok(())
}
