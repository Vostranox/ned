// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Instanced quad rendering for windows and offscreen images. [`Gpu::init`] and [`FontBook::load`]
//! block, so run them off the UI thread. Window renderers and their targets stay on the UI thread.

mod atlas;
pub mod font;
pub mod frame;
mod glyph;
pub mod gpu;
mod image;
#[cfg(feature = "offscreen")]
pub mod offscreen;
mod paint;
mod pipelines;
mod place;
#[cfg(feature = "offscreen")]
pub mod png;
mod quad;
#[cfg(feature = "offscreen")]
pub mod scene;
mod slots;
mod sprite;
pub mod stats;
mod term_paint;

pub use font::{
    CellMetrics, FaceLoading, FaceRequest, FontBook, FontConfig, FontStyle, LoadedFace, default_text,
};
pub use frame::Renderer;
pub use glyph::{RasterDone, RasterJob, Rasterizer, SwashRasterizer};
pub use gpu::{AdapterSummary, Gpu, GpuError, Presented, TargetFormat, WindowTarget};
#[cfg(feature = "offscreen")]
pub use offscreen::{OffscreenRenderer, RenderError, render_offscreen};
#[cfg(feature = "offscreen")]
pub use png::{Comparison, Image, PngError, Tolerance, compare, diff_image};
#[cfg(feature = "offscreen")]
pub use scene::{Scene, SceneError};
pub use stats::FrameStats;
pub use term_paint::TermCopies;

#[cfg(test)]
mod testing {
    use std::path::Path;

    use ned_display::TextRendering;

    use crate::font::{FaceLoading, FontBook, FontConfig};

    /// Match the PNG goldens' text rendering and pixel scale on every platform.
    pub fn config() -> FontConfig {
        FontConfig {
            text: TextRendering::PLAIN,
            px_per_pt: ned_platform::fonts::PINNED_PX_PER_PT,
            portable_glyphs: true,
            ..FontConfig::default()
        }
    }

    pub fn fonts() -> FontBook {
        fonts_with(FaceLoading::Inline)
    }

    pub fn fonts_with(loading: FaceLoading) -> FontBook {
        book("fonts.conf", &config(), loading)
    }

    pub fn book(conf: &str, config: &FontConfig, loading: FaceLoading) -> FontBook {
        let conf = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fonts")
            .join(conf);
        let source = ned_platform::fonts::config_source(&conf).expect("the pinned fonts load");
        FontBook::load(&*source, config, loading).expect("the pinned family resolves")
    }
}
