// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! JSON `FrameSnap` scenes: renderer goldens without the core.

use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ned_base::{ErrorKind, Kinded};
use ned_display::{
    CellFlags, CellRange, CursorDraw, CursorShape, DisplayRow, EchoSnap, FloatShadow, FloatSnap, FrameSnap,
    FringeBitmap, FringeMark, GRAPH_DOWN, GRAPH_STEM, GRAPH_TURN, IconShape, Image, ImageFit, ImageId,
    ImeRequest, KeyInput, MetricsTable, RectPx, Rgba, RowKind, Run, RunFlags, Style, StyleFlags, StyleId,
    StyleTable, TermCell, TermCursor, TermOverlay, TermRows, TermSource, TermState, TermView, TextRendering,
    TextView, UnderlineKind, ViewContent, ViewGeom, ViewSnap, cluster_cells,
};
use serde::Deserialize;
use unicode_segmentation::UnicodeSegmentation;

use crate::font::FontConfig;
use crate::paint::{to_i32, to_u16};

#[derive(Debug, thiserror::Error)]
pub enum SceneError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("malformed scene: {0}")]
    Json(String),
}

impl Kinded for SceneError {
    fn kind(&self) -> ErrorKind {
        match self {
            SceneError::Io(err) => ErrorKind::of_io(err),
            SceneError::Json(_) => ErrorKind::InvalidArgument,
        }
    }
}

/// A colour written `#rrggbb` or `#rrggbbaa`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
struct Hex(Rgba);

impl TryFrom<String> for Hex {
    type Error = String;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        Rgba::from_hex(&s)
            .map(Hex)
            .ok_or_else(|| format!("`{s}` is not #rrggbb or #rrggbbaa"))
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scene {
    #[serde(default)]
    pub description: String,
    /// The fontconfig file of `tests/fonts/` the scene is drawn with.
    #[serde(default = "default_fonts")]
    fonts: String,
    #[serde(default)]
    font: FontJson,
    #[serde(default = "unit_scale")]
    scale: f32,
    cols: u16,
    rows: u16,
    clear: Hex,
    styles: Vec<StyleJson>,
    #[serde(default)]
    views: Vec<ViewJson>,
    #[serde(default)]
    dividers: Vec<DividerJson>,
    #[serde(default)]
    floats: Vec<FloatJson>,
    #[serde(default)]
    echo: EchoJson,
    /// The width of the version-control bars in logical pixels (`git.gutter_bar_width`).
    #[serde(default = "default_vc_bar_width")]
    vc_bar_width: u8,
    /// The directory the scene was loaded from: image files are relative to it.
    #[serde(skip)]
    dir: PathBuf,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FontJson {
    #[serde(default = "default_family")]
    family: String,
    #[serde(default = "default_prose_family")]
    prose_family: String,
    #[serde(default = "default_size")]
    size_pt: f32,
    #[serde(default)]
    fallback_lang: Option<String>,
    /// Quarter-pixel positioning is opt-in for goldens and on by default in the editor.
    #[serde(default)]
    subpixel_positioning: bool,
}

impl Default for FontJson {
    fn default() -> Self {
        let font = FontConfig::default();
        Self {
            family: font.family,
            prose_family: font.prose_family,
            size_pt: font.size_pt,
            fallback_lang: font.fallback_lang,
            subpixel_positioning: false,
        }
    }
}

fn default_prose_family() -> String {
    FontConfig::default().prose_family
}

fn default_fonts() -> String {
    "fonts.conf".to_owned()
}

fn default_family() -> String {
    FontConfig::default().family
}

fn default_size() -> f32 {
    FontConfig::default().size_pt
}

fn unit_scale() -> f32 {
    1.0
}

fn default_vc_bar_width() -> u8 {
    2
}

fn yes() -> bool {
    true
}

fn regular() -> u16 {
    400
}

fn full_size() -> u16 {
    100
}

fn one() -> u16 {
    1
}

fn two() -> u8 {
    2
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct StyleJson {
    fg: Hex,
    #[serde(default)]
    bg: Option<Hex>,
    #[serde(default = "regular")]
    weight: u16,
    #[serde(default)]
    italic: bool,
    #[serde(default = "full_size")]
    size: u16,
    #[serde(default)]
    underline: Option<UnderlineJson>,
    #[serde(default)]
    overline: Option<Hex>,
    #[serde(default)]
    strike: Option<Hex>,
    #[serde(default)]
    boxed: Option<BoxJson>,
    #[serde(default)]
    pill: Option<Hex>,
    #[serde(default)]
    inverse: bool,
    #[serde(default)]
    hatch: bool,
    #[serde(default)]
    graph: bool,
    #[serde(default)]
    block: bool,
    #[serde(default)]
    icon: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct UnderlineJson {
    #[serde(default)]
    kind: UnderlineKindJson,
    color: Hex,
}

#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum UnderlineKindJson {
    #[default]
    Line,
    Wave,
    Double,
    Dotted,
    Dashed,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BoxJson {
    color: Hex,
    #[serde(default = "one")]
    width: u16,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ViewJson {
    /// Column, row, columns and rows of the view, mode line included.
    rect: [u16; 4],
    #[serde(default)]
    gutter: u16,
    /// One-cell fringes on both sides.
    #[serde(default = "yes")]
    fringes: bool,
    /// Margins in cells: left, right.
    #[serde(default)]
    margins: [u16; 2],
    #[serde(default)]
    selected: Option<bool>,
    #[serde(default)]
    header: Option<RowJson>,
    #[serde(default)]
    rows: Vec<RowJson>,
    #[serde(default)]
    mode_line: Option<RowJson>,
    #[serde(default)]
    cursors: Vec<CursorJson>,
    #[serde(default)]
    terminal: Option<TermJson>,
    #[serde(default)]
    images: Vec<ImageJson>,
}

/// `rect` is x, y, width and height in pixels from the container's top-left corner.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ImageJson {
    id: u64,
    rect: [i32; 4],
    #[serde(default)]
    fit: FitJson,
    #[serde(default)]
    file: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum FitJson {
    #[default]
    Contain,
    Cover,
    Stretch,
    Actual,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ShadowJson {
    style: u32,
    blur: u16,
    #[serde(default)]
    offset: [i16; 2],
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RowJson {
    #[serde(default)]
    runs: Vec<RunJson>,
    #[serde(default)]
    gutter: Option<GutterJson>,
    /// A style whose background fills from the last run to the area's right edge.
    #[serde(default)]
    extend: Option<u32>,
    /// A style whose background fills the fringes, margins and gutter beside a body row (a line band).
    #[serde(default)]
    band: Option<u32>,
    #[serde(default)]
    left: Option<FringeJson>,
    #[serde(default)]
    right: Option<FringeJson>,
    /// Margin columns count from the view's left edge.
    #[serde(default)]
    margin: Vec<RunJson>,
    /// Style of the rounded highlight under the row.
    #[serde(default)]
    shape: Option<u32>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FringeJson {
    bitmap: BitmapJson,
    #[serde(default)]
    style: u32,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum BitmapJson {
    RightCurlyArrow,
    LeftCurlyArrow,
    LeftArrow,
    RightArrow,
    RightTriangle,
    DoubleArrow,
    FoldCollapsed,
    FoldExpanded,
    Bookmark,
    VcsAdded,
    VcsChanged,
    VcsDeleted,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RunJson {
    text: String,
    #[serde(default)]
    style: u32,
    /// The earliest column the run can start at. By default it follows the previous run immediately.
    #[serde(default)]
    col: Option<u16>,
    #[serde(default)]
    fg: Option<Hex>,
    #[serde(default)]
    bg: Option<Hex>,
    #[serde(default)]
    cap: Option<SideJson>,
    #[serde(default)]
    fake: Option<FakeJson>,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
enum SideJson {
    Left,
    Right,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
enum FakeJson {
    Box,
    Bar,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DividerJson {
    /// The divider occupies the pixel just before this column's left edge.
    col: u16,
    row: u16,
    rows: u16,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FloatJson {
    z: u16,
    /// Column, row, columns and rows, border included.
    rect: [u16; 4],
    #[serde(default)]
    border: Option<BorderJson>,
    #[serde(default)]
    rows: Vec<RowJson>,
    /// The scrollbar thumb: first row and rows.
    #[serde(default)]
    scrollbar: Option<[u16; 2]>,
    #[serde(default)]
    radius: u16,
    #[serde(default)]
    shadow: Option<ShadowJson>,
    /// Pixels between its border and its rows on every side; the float grows by them around `rect`.
    #[serde(default)]
    padding: u16,
    #[serde(default)]
    images: Vec<ImageJson>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BorderJson {
    style: u32,
    #[serde(default = "one_px")]
    width: u8,
}

fn one_px() -> u8 {
    1
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TermJson {
    fg: Hex,
    bg: Hex,
    #[serde(default)]
    lines: Vec<Vec<CellsJson>>,
    #[serde(default)]
    cursor: Option<TermCursorJson>,
    #[serde(default)]
    state: TermStateJson,
    #[serde(default)]
    copy_cursor: Option<TermCursorJson>,
    #[serde(default)]
    marks: Vec<MarkJson>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CellsJson {
    text: String,
    #[serde(default)]
    fg: Option<Hex>,
    #[serde(default)]
    bg: Option<Hex>,
    #[serde(default)]
    bold: bool,
    #[serde(default)]
    italic: bool,
    #[serde(default)]
    underline: bool,
    #[serde(default)]
    strike: bool,
    #[serde(default)]
    dim: bool,
    #[serde(default)]
    inverse: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TermCursorJson {
    row: u16,
    col: u16,
    #[serde(default = "box_shape")]
    shape: ShapeJson,
    #[serde(default = "yes")]
    visible: bool,
    #[serde(default)]
    color: Option<Hex>,
}

fn box_shape() -> ShapeJson {
    ShapeJson::Box
}

#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum TermStateJson {
    #[default]
    Char,
    Copy,
    Passthrough,
    Exited,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MarkJson {
    /// Row and column of the first cell.
    start: [u16; 2],
    /// Row and column of the cell after the last.
    end: [u16; 2],
    style: u32,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GutterJson {
    text: String,
    #[serde(default)]
    style: u32,
    /// `[from, to, style]` with byte offsets into the text.
    #[serde(default)]
    faces: Vec<[u32; 3]>,
    #[serde(default)]
    left: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CursorJson {
    row: u32,
    col: u16,
    /// Cells under a box or hollow cursor (2 on a wide character).
    #[serde(default = "one")]
    cells: u16,
    shape: ShapeJson,
    /// Pixels of a bar or underline cursor.
    #[serde(default = "two")]
    width: u8,
    #[serde(default)]
    style: u32,
    #[serde(default = "yes")]
    primary: bool,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
enum ShapeJson {
    Box,
    Bar,
    Hollow,
    Underline,
    Hidden,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct EchoJson {
    #[serde(default)]
    rows: Vec<RowJson>,
    #[serde(default)]
    prompt: Option<ViewJson>,
}

impl Scene {
    pub fn parse(json: &str) -> Result<Scene, SceneError> {
        let scene: Scene = serde_json::from_str(json).map_err(|e| SceneError::Json(e.to_string()))?;
        // Bound the work before building grids, even for views outside a small frame. Each row costs at
        // least a cell, even in a grid without columns.
        let mut remaining = 4 * 1024 * 1024u32;
        for view in scene
            .views
            .iter()
            .chain(&scene.echo.prompt)
            .filter(|v| v.terminal.is_some())
        {
            let cells = u32::from(view.rect[2].max(1)) * u32::from(view.rect[3]);
            remaining = remaining
                .checked_sub(cells)
                .ok_or_else(|| SceneError::Json("terminal grids are too large".into()))?;
        }
        Ok(scene)
    }

    pub fn load(path: &Path) -> Result<Scene, SceneError> {
        let mut scene = Scene::parse(&std::fs::read_to_string(path).map_err(SceneError::Io)?)?;
        scene.dir = path.parent().map(Path::to_path_buf).unwrap_or_default();
        Ok(scene)
    }

    pub fn image_files(&self) -> Vec<(ImageId, PathBuf)> {
        self.views
            .iter()
            .chain(&self.echo.prompt)
            .flat_map(|v| &v.images)
            .chain(self.floats.iter().flat_map(|f| &f.images))
            .filter_map(|i| Some((ImageId(i.id), self.dir.join(i.file.as_deref()?))))
            .collect()
    }

    pub fn fonts_conf(&self) -> &str {
        &self.fonts
    }

    /// Goldens use plain rendering and Linux pixels per point on every platform.
    /// Scenes default to whole-pixel positioning.
    pub fn font(&self) -> FontConfig {
        FontConfig {
            family: self.font.family.clone(),
            prose_family: self.font.prose_family.clone(),
            size_pt: self.font.size_pt,
            px_per_pt: ned_platform::fonts::PINNED_PX_PER_PT,
            fallback_lang: self.font.fallback_lang.clone(),
            text: TextRendering {
                subpixel_positioning: self.font.subpixel_positioning,
                ..TextRendering::PLAIN
            },
            portable_glyphs: true,
        }
    }

    pub fn scale(&self) -> f32 {
        self.scale
    }

    /// The renderer relies on scenes with different styles having different epochs.
    pub fn styles(&self) -> StyleTable {
        let styles: Vec<Style> = self.styles.iter().map(style).collect();
        let mut hasher = rustc_hash::FxHasher::default();
        styles.hash(&mut hasher);
        let mut styles = styles.into_iter();
        let default = styles.next().unwrap_or(Style::plain(Rgba::rgb(0xff, 0xff, 0xff)));
        StyleTable::new(hasher.finish(), default, styles)
    }

    pub fn frame(&self, metrics: &MetricsTable, styles: &StyleTable) -> FrameSnap {
        let grid = Grid { metrics, styles };
        let size_px = (grid.x(self.cols), grid.y(self.rows));
        let views = self
            .views
            .iter()
            .enumerate()
            .map(|(i, v)| Arc::new(grid.view(v, i == 0)))
            .collect();
        let echo = match &self.echo.prompt {
            Some(prompt) => {
                let view = grid.view(prompt, true);
                EchoSnap {
                    rect: view.geom.rect,
                    rows: Vec::new(),
                    prompt: Some(Arc::new(view)),
                    over: None,
                }
            }
            None => {
                let lines = u16::try_from(self.echo.rows.len()).unwrap_or(u16::MAX).max(1);
                let top = self.rows.saturating_sub(lines);
                EchoSnap {
                    rect: RectPx {
                        x: 0,
                        y: to_i32(grid.y(top)),
                        w: size_px.0,
                        h: grid.y(lines),
                    },
                    rows: self
                        .echo
                        .rows
                        .iter()
                        .map(|r| grid.row(r, RowKind::Echo))
                        .collect(),
                    prompt: None,
                    over: None,
                }
            }
        };
        FrameSnap {
            id: Default::default(),
            size_px,
            clear: self.clear.0,
            title: Arc::from(self.description.as_str()),
            views,
            dividers: self.dividers.iter().map(|d| grid.divider(d)).collect(),
            echo: Arc::new(echo),
            floats: self.floats.iter().map(|f| Arc::new(grid.float(f))).collect(),
            ime: ImeRequest::default(),
            divider: StyleId::DEFAULT,
            vc_bar_width: self.vc_bar_width,
            minimize: 0,
            raise: 0,
            activation: None,
            window: ned_display::WindowSpec::default(),
            spinner: None,
            metrics_epoch: 0,
            mode_line: None,
        }
    }
}

fn style(json: &StyleJson) -> Style {
    let mut flags = StyleFlags::empty();
    flags.set(StyleFlags::INVERSE, json.inverse);
    flags.set(StyleFlags::HATCH, json.hatch);
    flags.set(StyleFlags::GRAPH, json.graph);
    flags.set(StyleFlags::BLOCK, json.block);
    Style {
        fg: json.fg.0,
        bg: json.bg.map(|c| c.0),
        weight: json.weight,
        italic: json.italic,
        size_pct: json.size,
        underline: json
            .underline
            .as_ref()
            .map(|u| (underline_kind(u.kind), u.color.0)),
        overline: json.overline.map(|c| c.0),
        strike: json.strike.map(|c| c.0),
        boxed: json
            .boxed
            .as_ref()
            .map(|b| (b.color.0, u8::try_from(b.width).unwrap_or(u8::MAX))),
        pill: json.pill.map(|c| c.0),
        flags,
        icon: json.icon.as_deref().and_then(IconShape::of_name),
    }
}

fn underline_kind(kind: UnderlineKindJson) -> UnderlineKind {
    match kind {
        UnderlineKindJson::Line => UnderlineKind::Line,
        UnderlineKindJson::Wave => UnderlineKind::Wave,
        UnderlineKindJson::Double => UnderlineKind::Double,
        UnderlineKindJson::Dotted => UnderlineKind::Dotted,
        UnderlineKindJson::Dashed => UnderlineKind::Dashed,
    }
}

struct Grid<'a> {
    metrics: &'a MetricsTable,
    styles: &'a StyleTable,
}

impl Grid<'_> {
    fn x(&self, cells: u16) -> u32 {
        self.metrics.col_x(u32::from(cells))
    }

    /// With a fractional advance, the same number of columns can span different pixel widths.
    fn w(&self, col: u16, cells: u16) -> u32 {
        self.metrics.span(u32::from(col), u32::from(cells)).1
    }

    fn y(&self, rows: u16) -> u32 {
        u32::from(rows) * u32::from(self.metrics.cell_h)
    }

    fn rect(&self, [col, row, cols, rows]: [u16; 4]) -> RectPx {
        RectPx {
            x: to_i32(self.x(col)),
            y: to_i32(self.y(row)),
            w: self.w(col, cols),
            h: self.y(rows),
        }
    }

    fn view(&self, json: &ViewJson, first: bool) -> ViewSnap {
        let cell_w = self.metrics.cell_w;
        let fringe = if json.fringes { cell_w } else { 0 };
        let cols = |cells: u16| to_u16(self.x(cells));
        let geom = ViewGeom {
            rect: self.rect(json.rect),
            fringe_w: [fringe; 2],
            margin_w: json.margins.map(cols),
            gutter_w: cols(json.gutter),
            cell_w,
            advance: Some(self.metrics.grid()),
            cell_h: self.metrics.cell_h,
            text_scale: None,
            scaled_header: false,
        };
        let content = match &json.terminal {
            Some(term) => ViewContent::Terminal(self.terminal(term, &geom, json)),
            None => {
                let rows = json
                    .rows
                    .iter()
                    .enumerate()
                    .map(|(line, r)| {
                        let line = u32::try_from(line).unwrap_or(u32::MAX);
                        self.row(r, RowKind::Text { line, sub: 0 })
                    })
                    .collect();
                ViewContent::Text(TextView {
                    buffer: Default::default(),
                    version: Default::default(),
                    rows,
                    top_px: 0,
                    cursors: json.cursors.iter().map(|c| self.cursor(c)).collect(),
                    images: json.images.iter().map(image).collect(),
                })
            }
        };
        ViewSnap {
            id: Default::default(),
            geom,
            selected: json.selected.unwrap_or(first),
            content,
            header: json.header.as_ref().map(|r| self.row(r, RowKind::Header)),
            mode_line: json.mode_line.as_ref().map(|r| self.row(r, RowKind::ModeLine)),
        }
    }

    fn cursor(&self, json: &CursorJson) -> CursorDraw {
        CursorDraw {
            row: json.row,
            x: self.x(json.col),
            w: self.w(json.col, json.cells),
            shape: shape(json.shape, json.width),
            style: StyleId(json.style),
            primary: json.primary,
        }
    }

    fn divider(&self, json: &DividerJson) -> RectPx {
        RectPx {
            x: to_i32(self.x(json.col)).saturating_sub(1),
            y: to_i32(self.y(json.row)),
            w: 1,
            h: self.y(json.rows),
        }
    }

    fn float(&self, json: &FloatJson) -> FloatSnap {
        let rect = self.rect(json.rect);
        let pad = json.padding;
        FloatSnap {
            z: json.z,
            rect: RectPx {
                x: rect.x.saturating_sub(i32::from(pad)),
                y: rect.y.saturating_sub(i32::from(pad)),
                w: rect.w + 2 * u32::from(pad),
                h: rect.h + 2 * u32::from(pad),
            },
            border: json.border.as_ref().map(|b| (StyleId(b.style), b.width)),
            rows: json.rows.iter().map(|r| self.row(r, RowKind::Float)).collect(),
            scrollbar: json.scrollbar.map(|[first, rows]| (first, rows)),
            view: None,
            source: None,
            bar: StyleId::DEFAULT,
            radius: json.radius,
            shadow: json.shadow.as_ref().map(|s| FloatShadow {
                style: StyleId(s.style),
                blur_px: s.blur,
                offset_px: (s.offset[0], s.offset[1]),
            }),
            padding_px: pad,
            fill: StyleId::DEFAULT,
            pane: None,
            terminal: None,
            images: json.images.iter().map(image).collect(),
        }
    }

    fn terminal(&self, json: &TermJson, geom: &ViewGeom, view: &ViewJson) -> TermView {
        let chrome = u16::from(view.header.is_some()) + u16::from(view.mode_line.is_some());
        let rows = view.rect[3].saturating_sub(chrome);
        let text_w = geom
            .rect
            .w
            .saturating_sub(geom.text_x() + u32::from(geom.fringe_w[1]) + u32::from(geom.margin_w[1]));
        let cols = to_u16(geom.grid().cols_in(text_w));
        let state = match json.state {
            TermStateJson::Char => TermState::Char,
            TermStateJson::Copy => TermState::Copy,
            TermStateJson::Passthrough => TermState::Passthrough,
            TermStateJson::Exited => TermState::Exited,
        };
        let overlay = TermOverlay {
            cursor: json.copy_cursor.as_ref().map(term_cursor),
            marks: json
                .marks
                .iter()
                .map(|m| {
                    let range = CellRange {
                        start: (m.start[0], m.start[1]),
                        end: (m.end[0], m.end[1]),
                    };
                    (range, StyleId(m.style))
                })
                .collect(),
        };
        TermView {
            preview: false,
            term: Arc::new(SceneTerm::new(term_rows(json, cols, rows))),
            buffer: ned_base::BufferId::default(),
            cols,
            rows,
            state,
            overlay: Arc::new(overlay),
        }
    }

    fn row(&self, json: &RowJson, kind: RowKind) -> Arc<DisplayRow> {
        let mut text = String::new();
        let mut runs = Vec::with_capacity(json.runs.len());
        let mut x = 0u32;
        let (mut height, mut baseline) = (self.metrics.cell_h, self.metrics.baseline);
        let mut margin = Vec::with_capacity(json.margin.len());
        let mut margin_x = 0u32;
        for (list, out, x) in [
            (&json.runs, &mut runs, &mut x),
            (&json.margin, &mut margin, &mut margin_x),
        ] {
            for run in list {
                let (laid, size) = self.run(run, *x, &mut text);
                *x = laid.x + laid.w;
                out.push(laid);
                height = height.max(size.row_h);
                baseline = baseline.max(size.ascent);
            }
        }
        let mut row = DisplayRow::new(kind, height, baseline);
        row.text = text.into();
        row.runs = runs.into();
        row.margin = (!margin.is_empty()).then(|| margin.into());
        row.gutter = json.gutter.as_ref().map(|g| ned_display::Gutter {
            text: g.text.as_str().into(),
            style: StyleId(g.style),
            faces: g
                .faces
                .iter()
                .map(|&[from, to, style]| (from..to, StyleId(style)))
                .collect(),
            left: g.left,
        });
        let mark = |f: &FringeJson| FringeMark {
            bitmap: bitmap(f.bitmap),
            style: StyleId(f.style),
        };
        row.fringe = [&json.left, &json.right].map(|side| side.as_ref().map(mark));
        row.extend = json.extend.map(StyleId);
        row.band = json.band.map(StyleId);
        let radius = ned_display::small_radius(u32::from(height));
        row.shape = json.shape.map(|style| (StyleId(style), radius));
        Arc::new(row.sealed())
    }

    fn run(&self, run: &RunJson, x: u32, text: &mut String) -> (Run, ned_display::SizeMetrics) {
        let style = self.styles.get(StyleId(run.style));
        let size = self.metrics.size(style.size_pct);
        let x = run.col.map_or(x, |col| x.max(self.x(col)));
        let mut cells = 0u16;
        let mut wide = false;
        // Graph marks in a separate run overlay the previous cell.
        let marks = run
            .text
            .chars()
            .all(|c| matches!(c, GRAPH_STEM | GRAPH_DOWN | GRAPH_TURN));
        for cluster in run.text.graphemes(true).filter(|_| !marks) {
            let width = cluster_cells(cluster).max(1);
            wide |= width == 2;
            cells = cells.saturating_add(u16::from(width));
        }
        let mut flags = RunFlags::empty();
        flags.set(
            RunFlags::ASCII,
            run.text.is_ascii() && run.text.len() == usize::from(cells),
        );
        flags.set(RunFlags::WIDE, wide);
        flags.set(RunFlags::CAP_LEFT, matches!(run.cap, Some(SideJson::Left)));
        flags.set(RunFlags::CAP_RIGHT, matches!(run.cap, Some(SideJson::Right)));
        flags.set(RunFlags::FAKE_BOX, matches!(run.fake, Some(FakeJson::Box)));
        flags.set(RunFlags::FAKE_BAR, matches!(run.fake, Some(FakeJson::Bar)));
        let start = u32::try_from(text.len()).unwrap_or(u32::MAX);
        text.push_str(&run.text);
        // Only default-sized text starting on a column edge follows the snapped grid.
        let col = self.metrics.col_at(x);
        let w = if style.size_pct == 100 && self.metrics.col_x(col) == x {
            self.metrics.span(col, u32::from(cells)).1
        } else {
            size.grid().col_x(u32::from(cells))
        };
        let laid = Run {
            x,
            w,
            cells,
            text: (start, u32::try_from(text.len()).unwrap_or(u32::MAX)),
            style: StyleId(run.style),
            fg: run.fg.map(|c| c.0),
            bg: run.bg.map(|c| c.0),
            flags,
            marks: StyleId::DEFAULT,
        };
        (laid, size)
    }
}

fn image(json: &ImageJson) -> Image {
    let [x, y, w, h] = json.rect;
    Image {
        id: ImageId(json.id),
        rect: RectPx {
            x,
            y,
            w: u32::try_from(w).unwrap_or(0),
            h: u32::try_from(h).unwrap_or(0),
        },
        fit: match json.fit {
            FitJson::Contain => ImageFit::Contain,
            FitJson::Cover => ImageFit::Cover,
            FitJson::Stretch => ImageFit::Stretch,
            FitJson::Actual => ImageFit::Actual,
        },
    }
}

fn shape(json: ShapeJson, width: u8) -> CursorShape {
    match json {
        ShapeJson::Box => CursorShape::Box,
        ShapeJson::Bar => CursorShape::Bar(width),
        ShapeJson::Hollow => CursorShape::Hollow,
        ShapeJson::Underline => CursorShape::Underline(width),
        ShapeJson::Hidden => CursorShape::Hidden,
    }
}

fn bitmap(json: BitmapJson) -> FringeBitmap {
    use ned_text::VcsKind;
    match json {
        BitmapJson::RightCurlyArrow => FringeBitmap::RightCurlyArrow,
        BitmapJson::LeftCurlyArrow => FringeBitmap::LeftCurlyArrow,
        BitmapJson::LeftArrow => FringeBitmap::LeftArrow,
        BitmapJson::RightArrow => FringeBitmap::RightArrow,
        BitmapJson::RightTriangle => FringeBitmap::RightTriangle,
        BitmapJson::DoubleArrow => FringeBitmap::DoubleArrow,
        BitmapJson::FoldCollapsed => FringeBitmap::FoldCollapsed,
        BitmapJson::FoldExpanded => FringeBitmap::FoldExpanded,
        BitmapJson::Bookmark => FringeBitmap::Bookmark,
        BitmapJson::VcsAdded => FringeBitmap::Vcs(VcsKind::Added),
        BitmapJson::VcsChanged => FringeBitmap::Vcs(VcsKind::Changed),
        BitmapJson::VcsDeleted => FringeBitmap::Vcs(VcsKind::Deleted),
    }
}

fn term_cursor(json: &TermCursorJson) -> TermCursor {
    TermCursor {
        col: json.col,
        row: json.row,
        in_viewport: true,
        visible: json.visible,
        shape: shape(json.shape, 2),
        color: json.color.map(|c| c.0),
    }
}

/// Apply inverse video here to match the cells supplied by the terminal engine.
fn term_rows(json: &TermJson, cols: u16, rows: u16) -> TermRows {
    let mut out = TermRows::default();
    out.resize(cols, rows);
    out.default_fg = json.fg.0;
    out.default_bg = json.bg.0;
    if let Some(cursor) = &json.cursor {
        out.cursor = term_cursor(cursor);
    }
    let blank = TermCell {
        fg: json.fg.0,
        bg: json.bg.0,
        ..TermCell::default()
    };
    out.cells.iter_mut().for_each(|cell| *cell = blank);
    for (y, line) in json.lines.iter().enumerate().take(usize::from(rows)) {
        let y = u16::try_from(y).unwrap_or(u16::MAX);
        let mut col = 0usize;
        let mut clusters = Vec::new();
        for cells in line {
            let mut flags = CellFlags::empty();
            flags.set(CellFlags::BOLD, cells.bold);
            flags.set(CellFlags::ITALIC, cells.italic);
            flags.set(CellFlags::UNDERLINE, cells.underline);
            flags.set(CellFlags::STRIKE, cells.strike);
            flags.set(CellFlags::DIM, cells.dim);
            flags.set(CellFlags::INVERSE, cells.inverse);
            let (mut fg, mut bg) = (
                cells.fg.map_or(json.fg.0, |c| c.0),
                cells.bg.map_or(json.bg.0, |c| c.0),
            );
            if cells.inverse {
                std::mem::swap(&mut fg, &mut bg);
            }
            for cluster in cells.text.graphemes(true) {
                let wide = cluster_cells(cluster) == 2;
                let row = out.row_mut(y);
                let Some(cell) = row.get_mut(col) else {
                    break;
                };
                let mut chars = cluster.chars();
                let ch = chars.next().unwrap_or(' ');
                let mut cell_flags = flags;
                cell_flags.set(CellFlags::WIDE, wide);
                cell_flags.set(CellFlags::CLUSTER, chars.next().is_some());
                *cell = TermCell {
                    ch,
                    fg,
                    bg,
                    flags: cell_flags,
                };
                if cell_flags.contains(CellFlags::CLUSTER) {
                    clusters.push((u16::try_from(col).unwrap_or(u16::MAX), Box::from(cluster)));
                }
                if wide && let Some(spacer) = row.get_mut(col + 1) {
                    *spacer = TermCell {
                        ch: ' ',
                        fg,
                        bg,
                        flags: flags | CellFlags::SPACER,
                    };
                }
                col += if wide { 2 } else { 1 };
            }
        }
        if let Some(slot) = out.clusters.get_mut(usize::from(y)) {
            *slot = clusters;
        }
    }
    out
}

struct SceneTerm {
    rows: TermRows,
    extracted: AtomicBool,
}

impl SceneTerm {
    fn new(rows: TermRows) -> SceneTerm {
        SceneTerm {
            rows,
            extracted: AtomicBool::new(false),
        }
    }
}

impl TermSource for SceneTerm {
    fn extract(&self, out: &mut TermRows, full: bool) -> ned_display::Extracted {
        if self.extracted.swap(true, Ordering::Relaxed) && !full {
            return ned_display::Extracted::Same;
        }
        *out = self.rows.clone();
        out.dirty = vec![true; usize::from(self.rows.rows)];
        ned_display::Extracted::Rows
    }

    fn send_key(&self, _: &KeyInput) -> bool {
        false
    }

    fn send_text(&self, _: &str) {}
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn terminal_grids_are_bounded_before_allocating_any_rows() {
        // A grid with no columns still allocates its rows.
        for (cols, count) in [(65535, 1), (0, 65)] {
            let view = json!({"rect": [0, 0, cols, 65535], "terminal": {"fg": "#ffffff", "bg": "#000000"}});
            let scene = json!({
                "cols": 40, "rows": 5, "clear": "#181818", "styles": [], "views": vec![view; count]
            })
            .to_string();
            assert!(
                matches!(Scene::parse(&scene), Err(SceneError::Json(why)) if why.contains("terminal grids"))
            );
        }
    }
}
