// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Render the final frame of a headless scenario. `cargo xtask png` requires the adapter
//! name and driver on standard error.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use ned_base::PoolConfig;
use ned_core::view::frame::{FontChoice, WindowParam, WindowSink};
use ned_display::{MetricsTable, Snapshot, TextRendering, UiMsg};
#[cfg(feature = "offscreen")]
use ned_render::{FontBook, FontConfig, OffscreenRenderer};

use crate::headless::ext;
use crate::headless::harness::{Harness, HarnessError, HarnessOpts};
use crate::headless::lua::{self, ScenarioFailure};

#[derive(Clone, Debug, PartialEq)]
pub struct RenderArgs {
    pub scene: PathBuf,
    pub cols: u16,
    /// Rows of the frame, the echo area included.
    pub rows: u16,
    pub scale: f32,
    pub out: PathBuf,
    /// PNG goldens use pinned fonts and Linux pixels per point on every platform.
    pub fonts_conf: Option<PathBuf>,
}

#[derive(Debug, thiserror::Error)]
pub enum RenderCliError {
    #[error("cannot read {path}: {source}")]
    Read { path: PathBuf, source: io::Error },
    #[error(transparent)]
    Harness(#[from] HarnessError),
    #[error("{message}\n--- screen ---\n{screen}")]
    Scene { message: String, screen: String },
    #[error("the scene's last snapshot has no frame")]
    NoFrame,
    #[error("no usable font: {0}")]
    Fonts(#[source] io::Error),
    #[cfg(feature = "offscreen")]
    #[error(transparent)]
    Render(#[from] ned_render::RenderError),
    #[cfg(feature = "offscreen")]
    #[error("cannot write {path}: {source}")]
    Write {
        path: PathBuf,
        source: ned_render::PngError,
    },
}

impl From<ScenarioFailure> for RenderCliError {
    fn from(failure: ScenarioFailure) -> Self {
        match failure {
            ScenarioFailure::Read { path, source } => RenderCliError::Read { path, source },
            ScenarioFailure::Harness(err) => RenderCliError::Harness(err),
            ScenarioFailure::Failed { message, screen } => RenderCliError::Scene { message, screen },
            ScenarioFailure::Extension(message) => RenderCliError::Scene {
                message,
                screen: String::new(),
            },
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rendered {
    pub size_px: (u32, u32),
    pub adapter: String,
}

#[cfg(feature = "offscreen")]
pub fn draw_png(
    snapshot: &Snapshot,
    fonts: FontBook,
    scale: f32,
    out: &Path,
) -> Result<(u32, u32), RenderCliError> {
    let frame = snapshot.frames.first().ok_or(RenderCliError::NoFrame)?;
    let mut renderer = OffscreenRenderer::new(fonts, scale)?;
    // The windows draw the same terminals from their own copies.
    renderer.renderer_mut().read_terminals_beside_windows();
    // Match the size used for layout, which can differ from the font book's default.
    renderer
        .renderer_mut()
        .set_font_size(frame.window.font_size.map(|size| size.points()));
    let image = renderer.render(frame, &snapshot.styles)?;
    image.write_png(out).map_err(|source| RenderCliError::Write {
        path: out.to_path_buf(),
        source,
    })?;
    Ok((image.width(), image.height()))
}

/// Font changes preserve the pixel dimensions set by the original cell size.
#[cfg(feature = "offscreen")]
pub fn render(
    args: &RenderArgs,
    fonts: FontBook,
    load: impl Fn(&FontConfig) -> io::Result<FontBook>,
) -> Result<Rendered, RenderCliError> {
    let chosen = Arc::new(Mutex::new(Chosen::default()));
    let mut harness = run(
        args,
        fonts.metrics_table(args.scale, 1),
        Some(Arc::clone(&chosen)),
    )?;
    let Chosen { font, text } = std::mem::take(&mut *chosen.lock().unwrap_or_else(PoisonError::into_inner));
    let fonts = match font {
        Some(font) => {
            let fonts = load(&font_config(font, fonts.config())).map_err(RenderCliError::Fonts)?;
            harness.send(UiMsg::Metrics(Arc::new(fonts.metrics_table(args.scale, 2))));
            harness.settle();
            fonts
        }
        None => fonts,
    };
    let font_size_override = harness
        .snapshot()
        .frames
        .first()
        .and_then(|f| Some((f.id, f.window.font_size?)));
    if let Some((frame, size)) = font_size_override {
        let table = fonts.metrics_table_at(size.points(), args.scale, 3);
        harness.send(UiMsg::FrameMetrics {
            frame,
            table: Arc::new(table),
        });
        harness.settle();
    }
    let snapshot = harness.snapshot();
    let frame = snapshot.frames.first().ok_or(RenderCliError::NoFrame)?;
    let mut renderer = OffscreenRenderer::new(fonts, args.scale)?;
    renderer
        .renderer_mut()
        .set_font_size(font_size_override.map(|(_, size)| size.points()));
    if let Some(text) = text {
        renderer.renderer_mut().set_text(text);
    }
    let adapter = renderer.gpu().adapter();
    let adapter = format!("{} ({})", adapter.name, adapter.driver);
    eprintln!("ned-editor: rendering on {adapter}");
    let image = renderer.render(frame, &snapshot.styles)?;
    image
        .write_png(&args.out)
        .map_err(|source| RenderCliError::Write {
            path: args.out.clone(),
            source,
        })?;
    Ok(Rendered {
        size_px: (image.width(), image.height()),
        adapter,
    })
}

#[cfg(feature = "offscreen")]
pub fn font_config(font: FontChoice, base: &FontConfig) -> FontConfig {
    FontConfig {
        family: font.family.to_string(),
        prose_family: font.prose_family.to_string(),
        size_pt: font.size_pt as f32,
        fallback_lang: font.fallback_lang.map(|lang| lang.to_string()),
        ..base.clone()
    }
}

pub fn run_scene(args: &RenderArgs, metrics: MetricsTable) -> Result<Arc<Snapshot>, RenderCliError> {
    let harness = run(args, metrics, None)?;
    Ok(Arc::clone(harness.snapshot()))
}

#[derive(Debug, Default)]
struct Chosen {
    font: Option<FontChoice>,
    text: Option<TextRendering>,
}

/// Keep local account names out of PNGs. `--test` needs real names for listing comparisons.
pub const FILE_OWNER: &str = "me";

/// This changes local user and group names for the rest of the process.
#[expect(
    clippy::disallowed_methods,
    reason = "a render reads its scene before it makes an editor"
)]
fn run(
    args: &RenderArgs,
    metrics: MetricsTable,
    chosen: Option<Arc<Mutex<Chosen>>>,
) -> Result<Harness, RenderCliError> {
    ned_platform::users::name_everyone(FILE_OWNER);
    let source = fs::read_to_string(&args.scene).map_err(|source| RenderCliError::Read {
        path: args.scene.clone(),
        source,
    })?;
    let (area, name) = lua::scenario_name(&args.scene);
    let mut harness = Harness::new(HarnessOpts {
        cols: args.cols,
        rows: args.rows,
        services: ext::for_scenario(&area, &source).map_err(ScenarioFailure::Extension)?,
        // One CPU permit keeps search results in traversal order across renders.
        cpu: Some(PoolConfig {
            cpu_permits: 1,
            ..PoolConfig::small()
        }),
        // The scene's home is its own and empty (`cargo xtask png`): the scene makes its files there.
        fixture_in_home: false,
        ..HarnessOpts::default()
    })?;
    resize(&mut harness, args, metrics);
    if let Some(chosen) = chosen {
        let sink = WindowSink(Arc::new(move |param| {
            let mut chosen = chosen.lock().unwrap_or_else(PoisonError::into_inner);
            match param {
                WindowParam::Font(font) => chosen.font = Some(font),
                WindowParam::Text(text) => chosen.text = Some(text),
                _ => {}
            }
        }));
        harness.update(|cx| cx.editor().ext.insert(sink));
    }
    let goldens = lua::golden_dir(&args.scene, &area, Path::new("tests/scenes"));
    let mut harness = lua::run_on(harness, &name, &source, goldens)?;
    harness.settle();
    Ok(harness)
}

fn resize(harness: &mut Harness, args: &RenderArgs, metrics: MetricsTable) {
    let size_px = (
        metrics.col_x(u32::from(args.cols)),
        u32::from(args.rows) * u32::from(metrics.cell_h),
    );
    let frame = harness.core().read(|r| r.editor().focused_frame()).ok().flatten();
    harness.send(UiMsg::Metrics(Arc::new(metrics)));
    if let Some(frame) = frame {
        harness.send(UiMsg::Resize {
            frame,
            size_px,
            scale: args.scale,
        });
    }
}
