// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Frame layout in cells. Side slots span the frame and share the space left by the windows.
//! The top slot takes spare rows first, reserving one for a selected bottom slot.

use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;

use ned_base::{BufferId, FrameId, OptionId, SubId, UnitId, ViewId};
use ned_display::{
    Antialiasing, Backdrop, MetricsTable, PointSize, RenderBackend, Rgba, SubpixelOrder, TextRendering,
    WindowSpec,
};
use ned_platform::dirs::Dirs;
use ned_platform::fs::{Bytes, SaveRequest};
use ned_platform::gpu;
use serde_json::Value as Json;

use super::float::Float;
use super::tab::{SideSlot, Tab};
use super::window::{CellRect, MIN_ROWS};
use crate::command::def::CmdError;
use crate::cx::Cx;
use crate::editor::{Editor, StartupInfo};
use crate::event::{EventKind, Scope, Subscription};
use crate::face::{self, theme::UI_THEME};
use crate::option::def::{default_of, live};
use crate::option::{OptFlags, OptScope, OptType, OptValue, OptionCell, OptionDef, frame_opt, opt, store};
use crate::prompt::echo::EchoArea;
use crate::registry::{RegisterError, Registrar};
use crate::runtime::TaskScope;
use crate::session::recipe::{value_from_json, value_to_json};
use crate::value::{Callback, RustCallback, Value};

#[derive(Debug)]
pub struct Frame {
    pub id: FrameId,
    /// Changes when the frame is parked, even if the UI misses the windowless snapshot.
    pub attachment: u64,
    /// Where this frame returns its buffer when popped in.
    pub pop_origin: Option<Box<super::pop::PopOrigin<FrameId, ViewId>>>,
    pub tabs: Vec<Tab>,
    pub current: usize,
    pub echo: EchoArea,
    pub floats: Vec<Float>,
    /// Its size in physical pixels.
    pub size_px: (u32, u32),
    pub scale: f32,
    pub focused: bool,
    /// Frames with their own display scale or font size can override the shared metrics.
    pub metrics: Option<Arc<MetricsTable>>,
    /// Minimize requests counted across snapshots.
    pub minimize: u32,
    /// System focus requests counted across snapshots.
    pub raise: u32,
    /// Layout reserves a mode line whenever there is room, regardless of this flag.
    pub mode_line: bool,
    pub opts: OptionCell,
    /// Padding on each side, in fractions of a row.
    pub mode_line_padding: f32,
    /// Gap above the hairline, in fractions of a row.
    pub mode_line_gap: f32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct FrameAreas {
    pub windows: CellRect,
    pub side: Option<(ViewId, CellRect)>,
    pub top: Option<(ViewId, CellRect)>,
    /// Includes the rows needed for padding and the gap.
    pub mode_line: Option<CellRect>,
    pub echo: CellRect,
}

pub fn metrics_of(cx: &mut Cx<'_>, frame: FrameId) -> Arc<MetricsTable> {
    let shared = cx.services().metrics.load_full();
    cx.editor()
        .frames
        .get(frame)
        .and_then(|f| f.metrics.clone())
        .unwrap_or(shared)
}

/// `None` updates shared metrics. Refit rows before redisplay because proportional text
/// and scaled windows can change width even on an unchanged grid.
pub fn set_metrics(cx: &mut Cx<'_>, frame: Option<FrameId>, table: Arc<MetricsTable>) {
    let needs_layout = |old: &MetricsTable| {
        old.grid() != table.grid()
            || old.cell_h != table.cell_h
            || old.sizes != table.sizes
            || old.prose != table.prose
    };
    let changed: Vec<FrameId> = match frame {
        None => {
            cx.editor().ext.remove::<InitialFontMetrics>();
            let old = cx.services().metrics.swap(Arc::clone(&table));
            let ed = cx.editor();
            ed.frames
                .iter()
                .filter(|(_, f)| f.metrics.is_none() && needs_layout(&old))
                .map(|(id, _)| id)
                .collect()
        }
        Some(id) => {
            let old = metrics_of(cx, id);
            match cx.editor().frames.get_mut(id) {
                Some(f) => {
                    f.metrics = Some(Arc::clone(&table));
                    needs_layout(&old).then_some(id).into_iter().collect()
                }
                None => Vec::new(),
            }
        }
    };
    let ed = cx.editor();
    ed.dirty_mut().all = true;
    for id in changed {
        super::ops::layout_changed(ed, id);
    }
}

pub fn metrics_of_view(cx: &mut Cx<'_>, view: ViewId) -> Arc<MetricsTable> {
    match super::ops::locate(cx.editor(), view) {
        Some(loc) => metrics_of(cx, loc.frame),
        None => cx.services().metrics.load_full(),
    }
}

impl Frame {
    pub fn tab(&self) -> Option<&Tab> {
        self.tabs.get(self.current)
    }

    pub fn tab_mut(&mut self) -> Option<&mut Tab> {
        self.tabs.get_mut(self.current)
    }

    /// Reserve at least one column and two rows for the window and echo area.
    pub fn cells(&self, metrics: &MetricsTable) -> (u32, u32) {
        let ch = u32::from(metrics.cell_h.max(1));
        (
            metrics.cols_in(self.size_px.0).max(1),
            (self.size_px.1 / ch).max(2),
        )
    }

    pub fn mode_line_padding_px(&self, metrics: &MetricsTable) -> u32 {
        self.mode_line_px(self.mode_line_padding, metrics)
    }

    pub fn mode_line_gap_px(&self, metrics: &MetricsTable) -> u32 {
        self.mode_line_px(self.mode_line_gap, metrics)
    }

    fn mode_line_px(&self, part: f32, metrics: &MetricsTable) -> u32 {
        (f32::from(metrics.cell_h.max(1)) * part.clamp(0.0, 1.0)).round() as u32
    }

    /// Use the spare pixels below the last whole row before taking rows from the windows.
    pub fn mode_line_room_rows(&self, metrics: &MetricsTable) -> u32 {
        let ch = u32::from(metrics.cell_h.max(1));
        let spare = self.size_px.1 % ch;
        (2 * self.mode_line_padding_px(metrics) + self.mode_line_gap_px(metrics))
            .saturating_sub(spare)
            .div_ceil(ch)
    }

    pub fn areas(&self, metrics: &MetricsTable) -> FrameAreas {
        self.areas_of(self.tab(), metrics)
    }

    /// Include the mode line, padding and gap when reserving space above the echo area.
    pub fn windows_min(&self, tab: Option<&Tab>, metrics: &MetricsTable) -> u32 {
        let rows = tab.map_or(MIN_ROWS, |t| t.root.min_body_rows()) + 1;
        rows + self.mode_line_room_rows(metrics)
    }

    pub fn areas_of(&self, tab: Option<&Tab>, metrics: &MetricsTable) -> FrameAreas {
        let (cols, rows) = self.cells(metrics);
        let bar_room = self.mode_line_room_rows(metrics);
        let windows_min = self.windows_min(tab, metrics);
        let echo_rows = echo_rows(self.echo.rows, rows, windows_min, self.echo.max_percent());
        let bar_rows = 1.min(rows - echo_rows - 1);
        let bar_room = bar_room.min((rows - echo_rows - bar_rows).saturating_sub(1));
        let body = rows - echo_rows - bar_rows - bar_room;
        let mut room = (rows - echo_rows).saturating_sub(windows_min);
        let mut take = |slot: Option<SideSlot>, reserve| {
            let slot = slot?;
            let rows = u32::from(slot.rows).min(room.saturating_sub(reserve));
            room -= rows;
            (rows > 0).then_some((slot.view, rows))
        };
        let reserve = tab.is_some_and(|t| t.side.is_some_and(|s| s.view == t.selected && s.rows > 0));
        let top = take(tab.and_then(|t| t.top), u32::from(reserve));
        let side = take(tab.and_then(|t| t.side), 0);
        let top_rows = top.map_or(0, |(_, rows)| rows);
        let windows_rows = body - top_rows - side.map_or(0, |(_, rows)| rows);
        let full_width = |row, rows| CellRect {
            col: 0,
            row,
            cols,
            rows,
        };
        FrameAreas {
            windows: full_width(top_rows, windows_rows),
            side: side.map(|(view, rows)| (view, full_width(top_rows + windows_rows, rows))),
            top: top.map(|(view, rows)| (view, full_width(0, rows))),
            mode_line: (bar_rows > 0).then(|| full_width(body, bar_rows + bar_room)),
            echo: full_width(rows - echo_rows, echo_rows),
        }
    }
}

/// A prompt list can override this limit.
pub const ECHO_MAX_PERCENT: u8 = 25;

pub fn echo_rows(wanted: u16, frame_rows: u32, windows_min: u32, percent: u8) -> u32 {
    let most = (frame_rows * u32::from(percent) / 100)
        .max(1)
        .min(frame_rows.saturating_sub(windows_min.max(1)).max(1));
    u32::from(wanted).clamp(1, most)
}

crate::declare_options! {
    /// The font family of every window, read before the first window opens; applies live.
    /// The windows load the family off their thread and draw with it from the first frame laid out on its
    /// cells. A family that is not installed (nor an alias such as `monospace`) keeps the windows' font,
    /// and the echo area says so.
    pub FONT_FAMILY: Arc<str> = "font.family", default Arc::from(DEFAULT_FONT_FAMILY), scopes GLOBAL,
        flags EARLY | PERSIST, example Arc::from("DejaVu Sans Mono"), apply apply_font;
    /// The family used for variable-pitch text in the project tree, Markdown preview and file picker.
    /// The windows load it with the grid font so prose uses its measured widths from the first frame.
    /// The default, `sans-serif`, selects the system sans. Changes apply live.
    pub FONT_PROSE_FAMILY: Arc<str> = "font.prose_family",
        default Arc::from(ned_display::metrics::DEFAULT_PROSE_FAMILY), scopes GLOBAL, flags EARLY | PERSIST,
        example Arc::from("Noto Sans"), apply apply_font;
    /// The font size in points of every window, read before the first window opens; applies live.
    /// A window keeps its size in pixels, so its columns and rows follow the new cells, and the text
    /// scale (`\[ui.text_scale_adjust]`) applies on top of the new size. A frame may have its own (`ned -c --set
    /// font.size=11`), which its window is measured and drawn at from its first frame.
    pub FONT_SIZE: f64 = "font.size", default 10.5, scopes GLOBAL | FRAME, flags EARLY | PERSIST,
        type crate::option::OptType::Number { min: 4.0, max: 96.0 }, example 12.0, apply apply_font;
    /// The language whose glyphs the fallback fonts prefer (`ja`, `zh-CN`), none when empty.
    /// Applies live.
    pub FONT_FALLBACK_LANG: Arc<str> = "font.fallback_lang", default Arc::from(""), scopes GLOBAL,
        flags EARLY | PERSIST, example Arc::from("ja"), apply apply_font;
    /// How glyph edges are smoothed. `grayscale` gives each pixel one coverage, as on a HiDPI display or a
    /// rotated screen. `subpixel` gives each colour subpixel of an LCD a coverage of its own, three times
    /// the horizontal resolution (Windows' ClearType), at the cost of more GPU time per frame; ned draws
    /// grayscale instead where that would be wrong: on a GPU without dual-source blending, in a
    /// translucent frame (`frame.opacity` below 100), at a scale factor of 2 or more, and for colour
    /// glyphs (emoji). Applies live.
    pub FONT_ANTIALIASING: Arc<str> = "font.antialiasing", default Arc::from(Antialiasing::Grayscale.name()),
        scopes GLOBAL, flags EARLY | PERSIST, type antialiasing_values(),
        example Arc::from(Antialiasing::Subpixel.name()), apply apply_text_rendering;
    /// The order of the display's colour subpixels from left to right, for `font.antialiasing = subpixel`:
    /// `rgb` (most LCDs) or `bgr`. A wrong order shows coloured fringes on the glyphs' edges. Applies live.
    pub FONT_SUBPIXEL_ORDER: Arc<str> = "font.subpixel_order", default Arc::from(SubpixelOrder::Rgb.name()),
        scopes GLOBAL, flags EARLY | PERSIST, type subpixel_order_values(),
        example Arc::from(SubpixelOrder::Bgr.name()), apply apply_text_rendering;
    /// Whether glyph outlines are fitted to the pixel grid by the font's hinting before they are
    /// rasterized: crisper stems at small sizes. A change rasterizes every glyph again. Applies live.
    pub FONT_HINTING: bool = "font.hinting", default true, scopes GLOBAL, flags EARLY | PERSIST,
        example false, apply apply_text_rendering;
    /// Whether a glyph whose pen falls between two pixels is drawn at the nearest quarter of a pixel
    /// rather than the nearest whole pixel: the text grid's glyphs on the font's true advance (8.4 px
    /// columns at 14 px), fallback glyphs centred in their cells, combining marks. The cells' edges, the cursor and the region stay on whole pixels either way.
    /// Applies live.
    pub FONT_SUBPIXEL_POSITIONING: bool = "font.subpixel_positioning", default true, scopes GLOBAL,
        flags EARLY | PERSIST, example false, apply apply_text_rendering;
    /// The display gamma glyph coverage is corrected for, from 1.0 (no correction) to 2.2: higher values
    /// draw light text on a dark background bolder and dark text on a light one thinner (default 1.8). On
    /// macOS the default is 1.0: CoreText's font smoothing already draws the text as heavy as AppKit's,
    /// which blends it uncorrected. Applies live.
    pub FONT_GAMMA: f64 = "font.gamma", default ned_platform::text::GAMMA, scopes GLOBAL,
        flags EARLY | PERSIST,
        type crate::option::OptType::Number { min: 1.0, max: 2.2 }, example 2.2, apply apply_text_rendering;
    /// How much the coverage of grayscale glyphs is raised, from 0 (as rasterized) to 10 (default 1):
    /// fully for text up to mid brightness, less and less above it, and not at all for text brighter than
    /// three quarters, such as a dark theme's light grey. On macOS the default is 0, as for `font.gamma`. Applies live.
    pub FONT_CONTRAST: f64 = "font.contrast", default ned_platform::text::CONTRAST, scopes GLOBAL,
        flags EARLY | PERSIST,
        type crate::option::OptType::Number { min: 0.0, max: 10.0 }, example 0.5, apply apply_text_rendering;
    /// The same as `font.contrast` for subpixel glyphs (default 0.5). Applies live.
    pub FONT_SUBPIXEL_CONTRAST: f64 = "font.subpixel_contrast", default 0.5, scopes GLOBAL,
        flags EARLY | PERSIST, type crate::option::OptType::Number { min: 0.0, max: 10.0 }, example 1.0,
        apply apply_text_rendering;
    /// Show the platform title bar (on by default). On macOS the frame background extends behind the three buttons
    /// and uses `frame.opacity` and `frame.backdrop`. Buffer text starts below the buttons.
    /// A menu bar set to hide slides over the title bar. On Windows 11 the caption takes the theme's background and shows no title. On Linux the
    /// compositor draws the decorations it offers (KDE and sway their own; a tiling one such as Hyprland
    /// may draw none); GNOME draws none for Wayland windows, so winit draws an Adwaita-style bar there.
    /// Off, the window has no bar or borders at all (on macOS it fills the
    /// screen to its top). Turn it off in init.lua with `ned.opt.frame.decorations = false`; a frame may
    /// have its own (`ned -c --set frame.decorations=false`). Applies live.
    pub FRAME_DECORATIONS: bool = "frame.decorations", default true,
        scopes GLOBAL | FRAME,
        flags EARLY | PERSIST, example false;
    /// The windows' background opacity in percent (100 opaque): every background drawn in the frame's
    /// own areas is translucent; text, cursors, images and cards stay opaque. A frame may have its own
    /// (`ned -c --set frame.opacity=70`). Applies live.
    pub FRAME_OPACITY: u32 = "frame.opacity", default 100, scopes GLOBAL | FRAME, flags EARLY | PERSIST,
        type crate::option::OptType::Int { min: 0, max: 100 }, example 90;
    /// The material behind a window with `frame.opacity` below 100. Choose `none` (default) for plain
    /// transparency, `blur` for a softened background (acrylic with DX12 on Windows 11), or `glass` for
    /// the system glass on macOS 26 and later. Elsewhere glass uses blur and Messages says so once.
    /// Set it live or in init.lua with `ned.opt.frame.backdrop = "glass"`.
    pub FRAME_BACKDROP: Arc<str> = "frame.backdrop", default Arc::from("none"), scopes GLOBAL | FRAME,
        flags EARLY | PERSIST, type OptType::Enum(Arc::from(Backdrop::NAMES.map(Arc::from))),
        example Arc::from("glass");
    /// The blur radius from 0 to 250 pixels at scale one (default 30), for blur and the glass
    /// fallback. Zero leaves only the frame tint. On Linux, a positive radius asks Wayland or
    /// KDE on X11 for blur and the compositor sets its strength. On macOS a fixed material takes
    /// over if the window server’s radius control is unavailable. System glass has its own strength.
    pub FRAME_BLUR: f64 = "frame.blur", default ned_display::DEFAULT_BLUR, scopes GLOBAL | FRAME,
        flags EARLY | PERSIST, type OptType::Number { min: 0.0, max: 250.0 }, example 24.0;
    /// Whether the windows are maximized. A frame may have its own: a window a window manager's rule
    /// sizes (a drop-down terminal) is better left unmaximized. Applies live.
    pub FRAME_MAXIMIZED: bool = "frame.maximized", default true, scopes GLOBAL | FRAME,
        flags EARLY | PERSIST, example false;
    /// The window title defaults to the product name. In a custom title, `%b` stands for the focused
    /// buffer's name. Unsaved changes put a dot before the title. Each frame can set its own title live.
    pub FRAME_TITLE: Arc<str> = "frame.title", default Arc::from(ned_platform::PRODUCT_NAME), scopes GLOBAL | FRAME,
        flags EARLY | PERSIST, example Arc::from(format!("%b - {}", ned_platform::PRODUCT_NAME));
    /// A new window's size when it is not maximized, `<width>x<height>` in logical pixels; the platform's
    /// choice when empty. Read when a window is made, and set in `init.lua` it sizes the first window
    /// before its first frame; it never resizes a shown one. A frame may have its own.
    pub FRAME_SIZE: Arc<str> = "frame.size", default Arc::from(""), scopes GLOBAL | FRAME,
        flags EARLY | PERSIST, type OptType::FrameSize, example Arc::from("1200x800");
    /// The windows' Wayland app id and X11 class (`WM_CLASS`), by which a window manager's rules find
    /// them; `ned` when empty. Read when a window is made: `ned -c --class NAME` gives the new frame its
    /// own, so a rule takes that window alone (Ghostty's `--class`).
    pub FRAME_CLASS: Arc<str> = "frame.class", default Arc::from(DEFAULT_CLASS), scopes GLOBAL | FRAME,
        flags EARLY | PERSIST, example Arc::from("com.local.quake");
    /// The empty border left and right of a window's cells, in logical pixels, in the frame's background
    /// (Ghostty's `window-padding-x`): 4 by default, so the mode line and the echo area do not touch the
    /// window's edge (the line numbers have the fringe before them too). A frame may have its own.
    /// Applies live.
    pub FRAME_PADDING_X: u16 = "frame.padding_x", default 4, scopes GLOBAL | FRAME, flags EARLY | PERSIST,
        type crate::option::OptType::Int { min: 0, max: 200 }, example 0;
    /// The same as `frame.padding_x` above and below the cells (Ghostty's `window-padding-y`): 4 by
    /// default, so the first row does not touch the window's top edge. Applies live.
    pub FRAME_PADDING_Y: u16 = "frame.padding_y", default 4, scopes GLOBAL | FRAME, flags EARLY | PERSIST,
        type crate::option::OptType::Int { min: 0, max: 200 }, example 0;
    /// Whether a window's cells sit in the middle of it: the padding grows on each side by half of what
    /// is too narrow for a whole cell, which is otherwise all right and below (Ghostty's
    /// `window-padding-balance`). On by default. A frame may have its own. Applies live.
    pub FRAME_PADDING_BALANCE: bool = "frame.padding_balance", default true, scopes GLOBAL | FRAME,
        flags EARLY | PERSIST, example false;
    /// The graphics API the windows draw with, for debugging a driver. `auto` takes the backends
    /// this platform has: Vulkan on Linux, Metal on macOS, on Windows DX12 on a hardware adapter, else
    /// Vulkan (DX12's software adapter, WARP, only when nothing better answers). One the platform lacks is
    /// refused. A change makes the device
    /// again and draws every window on it at once; a backend whose driver gives no device falls back to
    /// `auto`, and `Messages` names the adapter drawn on either way.
    pub RENDER_BACKEND: Arc<str> = "render.backend", default Arc::from(RenderBackend::Auto.name()),
        scopes GLOBAL, flags EARLY | PERSIST, type render_backend_values(),
        example Arc::from(RenderBackend::Vulkan.name()), apply apply_render_backend;
    /// Whether a changed frame may show at once, mid-refresh, rather than at the display's next refresh:
    /// a key reaches the screen up to a refresh sooner, at the cost of a tear line across the window while
    /// it changes. Only where the platform allows it (Windows with independent flip; Wayland through the
    /// compositor's tearing control); elsewhere frames wait for the refresh as before. Off by default.
    /// Applies live.
    pub RENDER_TEARING: bool = "render.tearing", default false, scopes GLOBAL, flags PERSIST,
        example true, apply apply_render_tearing;
    /// How long the first frame waits for `startup.done` and the font `init.lua` sets.
    /// Counted from the process start; then it shows what there is. `init.lua` may change it while it waits.
    pub FIRST_FRAME_DEADLINE_MS: u32 = "startup.first_frame_deadline_ms", default 400, scopes GLOBAL,
        flags EARLY, type crate::option::OptType::Int { min: 0, max: 10_000 }, apply apply_first_frame_deadline;
    /// How long a scroll glides to its new rows, in milliseconds: the rows ease out from where they were.
    /// 0 (the default) draws a scroll at once. Display only; a jump further than the window, an edit or a
    /// resize draws at once.
    pub SMOOTH_SCROLL_MS: u32 = "window.smooth_scroll_ms", default 0, scopes GLOBAL, flags PERSIST,
        type crate::option::OptType::Int { min: 0, max: 1000 }, example 120, apply apply_smooth_scroll;
}

pub const DEFAULT_FONT_FAMILY: &str = "JetBrainsMono Nerd Font Mono";

/// Must match the desktop entry.
pub const DEFAULT_CLASS: &str = "ned";

pub fn window_spec(ed: &Editor, frame: FrameId) -> WindowSpec {
    let class = frame_opt(ed, FRAME_CLASS, frame);
    WindowSpec {
        attachment: ed.frames.get(frame).map_or(0, |f| f.attachment),
        opacity: u8::try_from(frame_opt(ed, FRAME_OPACITY, frame).min(100)).unwrap_or(100),
        backdrop: Backdrop::from_name(&frame_opt(ed, FRAME_BACKDROP, frame)),
        blur: ned_display::BlurRadius::new(frame_opt(ed, FRAME_BLUR, frame)),
        decorations: frame_opt(ed, FRAME_DECORATIONS, frame),
        maximized: frame_opt(ed, FRAME_MAXIMIZED, frame),
        class: if class.is_empty() {
            Arc::from(DEFAULT_CLASS)
        } else {
            class
        },
        size: logical_size(&frame_opt(ed, FRAME_SIZE, frame)),
        padding: (
            frame_opt(ed, FRAME_PADDING_X, frame),
            frame_opt(ed, FRAME_PADDING_Y, frame),
        ),
        balance: frame_opt(ed, FRAME_PADDING_BALANCE, frame),
        font_size: own_font_size(ed, frame),
        pending_content: crate::server::terminal_pending(ed, frame),
        quick: crate::server::quick_spec(ed, frame),
    }
}

fn own(ed: &Editor, name: &str, frame: FrameId) -> Option<Value> {
    let id = ed.reg.options.id(name)?;
    store::held(ed, id, &OptScope::Frame(frame)).map(|(value, _)| value)
}

/// The main window keeps the global class.
pub fn own_class(ed: &Editor, frame: FrameId) -> Option<Arc<str>> {
    match own(ed, FRAME_CLASS.name, frame)? {
        Value::Str(class) => Some(class),
        _ => None,
    }
}

pub fn own_font_size(ed: &Editor, frame: FrameId) -> Option<PointSize> {
    f64::from_value(&own(ed, FONT_SIZE.name, frame)?).map(PointSize::new)
}

/// `<width>x<height>` (`frame.size`) as a size in logical pixels; `None` for anything else.
pub fn logical_size(text: &str) -> Option<(u32, u32)> {
    let (w, h) = text.split_once('x')?;
    let (w, h): (u32, u32) = (w.trim().parse().ok()?, h.trim().parse().ok()?);
    (w > 0 && h > 0).then_some((w, h))
}

#[derive(Clone, Debug, PartialEq)]
pub struct FontChoice {
    pub family: Arc<str>,
    pub prose_family: Arc<str>,
    pub size_pt: f64,
    pub fallback_lang: Option<Arc<str>>,
}

/// Shared changes go through [`WindowSink`]. Per-frame values travel in [`WindowSpec`].
#[derive(Clone, Debug, PartialEq)]
pub enum WindowParam {
    Text(TextRendering),
    Font(FontChoice),
    /// How long the first frame may wait, in milliseconds (`startup.first_frame_deadline_ms`).
    FirstFrameDeadline(u32),
    /// How long a scroll glides, in milliseconds (`window.smooth_scroll_ms`); 0 draws it at once.
    SmoothScroll(u32),
    Tearing(bool),
    /// Changing backends recreates the graphics device.
    Backend(RenderBackend),
    /// `None` unregisters the global key.
    QuickTerminalKey(Option<ned_display::keys::Key>),
}

#[derive(Clone)]
pub struct WindowSink(pub Arc<dyn Fn(WindowParam) + Send + Sync>);

impl std::fmt::Debug for WindowSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WindowSink").finish_non_exhaustive()
    }
}

pub(crate) fn to_windows(cx: &mut Cx<'_>, param: WindowParam) {
    if let Some(sink) = cx.editor().ext.get::<WindowSink>() {
        (sink.0)(param);
    }
}

/// Until the first shared font metrics arrive, publish grid-only frames but keep the
/// previous snapshot when any feature needs proportional widths.
#[derive(Debug, Default)]
pub struct InitialFontMetrics {
    pub(crate) needs_prose: bool,
}

pub fn hold_for_prose(ed: &mut Editor) -> bool {
    let Some(initial) = ed.ext.get_mut::<InitialFontMetrics>() else {
        return false;
    };
    initial.needs_prose = true;
    true
}

pub fn font_choice(ed: &Editor) -> FontChoice {
    let (buffer, view) = (BufferId::default(), ViewId::default());
    let lang = opt(ed, FONT_FALLBACK_LANG, buffer, view);
    FontChoice {
        family: opt(ed, FONT_FAMILY, buffer, view),
        prose_family: opt(ed, FONT_PROSE_FAMILY, buffer, view),
        size_pt: opt(ed, FONT_SIZE, buffer, view),
        fallback_lang: (!lang.is_empty()).then_some(lang),
    }
}

/// A frame-specific size reuses the shared font book at the size in its snapshot.
fn apply_font(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if frame_scoped(args) {
        return Ok(Value::Nil);
    }
    let font = font_choice(cx.editor());
    to_windows(cx, WindowParam::Font(font));
    Ok(Value::Nil)
}

/// Whether an applier's `args` (new value, old value, scope) change a frame's own value.
fn frame_scoped(args: &[Value]) -> bool {
    let Some(Value::Map(scope)) = args.get(2) else {
        return false;
    };
    scope.get("scope").and_then(Value::as_str) == Some("frame")
}

fn antialiasing_values() -> OptType {
    OptType::Enum(Arc::from(Antialiasing::ALL.map(|aa| Arc::from(aa.name()))))
}

fn subpixel_order_values() -> OptType {
    OptType::Enum(Arc::from(SubpixelOrder::ALL.map(|order| Arc::from(order.name()))))
}

pub fn text_rendering(ed: &Editor) -> TextRendering {
    let (buffer, view) = (BufferId::default(), ViewId::default());
    let defaults = TextRendering::DEFAULT;
    TextRendering {
        antialiasing: Antialiasing::from_name(&opt(ed, FONT_ANTIALIASING, buffer, view))
            .unwrap_or(defaults.antialiasing),
        subpixel_order: SubpixelOrder::from_name(&opt(ed, FONT_SUBPIXEL_ORDER, buffer, view))
            .unwrap_or(defaults.subpixel_order),
        hinting: opt(ed, FONT_HINTING, buffer, view),
        subpixel_positioning: opt(ed, FONT_SUBPIXEL_POSITIONING, buffer, view),
        gamma: opt(ed, FONT_GAMMA, buffer, view) as f32,
        contrast: opt(ed, FONT_CONTRAST, buffer, view) as f32,
        subpixel_contrast: opt(ed, FONT_SUBPIXEL_CONTRAST, buffer, view) as f32,
    }
}

fn apply_text_rendering(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    let text = text_rendering(cx.editor());
    to_windows(cx, WindowParam::Text(text));
    Ok(Value::Nil)
}

fn milliseconds(args: &[Value]) -> Option<u32> {
    u32::try_from(args.first()?.as_int()?).ok()
}

/// `init.lua` can still change the deadline while the first frame waits.
fn apply_first_frame_deadline(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let ms = milliseconds(args).unwrap_or_else(FIRST_FRAME_DEADLINE_MS.default);
    to_windows(cx, WindowParam::FirstFrameDeadline(ms));
    Ok(Value::Nil)
}

fn apply_smooth_scroll(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let ms = milliseconds(args).unwrap_or_else(SMOOTH_SCROLL_MS.default);
    to_windows(cx, WindowParam::SmoothScroll(ms));
    Ok(Value::Nil)
}

fn apply_render_tearing(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let on = args.first().and_then(Value::as_bool).unwrap_or(false);
    to_windows(cx, WindowParam::Tearing(on));
    Ok(Value::Nil)
}

fn render_backend_values() -> OptType {
    OptType::Enum(Arc::from(
        RenderBackend::ALL.map(|backend| Arc::from(backend.name())),
    ))
}

fn apply_render_backend(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let name = args.first().and_then(Value::as_str).unwrap_or_default();
    let backend = RenderBackend::from_name(name).unwrap_or_default();
    if backend != RenderBackend::Auto && !gpu::BACKENDS.contains(&name) {
        let has: Vec<String> = [RenderBackend::Auto.name()]
            .iter()
            .chain(gpu::BACKENDS)
            .map(|name| format!("`{name}`"))
            .collect();
        return Err(CmdError::user(format!(
            "`{name}` is not on {}, which has {}",
            std::env::consts::OS,
            and_list(&has)
        )));
    }
    to_windows(cx, WindowParam::Backend(backend));
    Ok(Value::Nil)
}

fn and_list(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

pub const EARLY_CACHE_FILE: &str = "early.json";

const EARLY_CACHE_FORMAT: &str = "ned-early";

const EARLY_CACHE_VERSION: u64 = 1;

/// The palette key of the background a window clears to before its first frame.
const BACKGROUND: &str = "bg0";

/// Window class is fixed at creation. Size can still be requested later, and the core
/// cannot tell whether the window manager honoured the request.
const MADE_WITH: [&str; 1] = [FRAME_CLASS.name];

/// The first window can open before startup files finish applying the user's settings.
/// Cache only global options changed by startup files, with their values before and after.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct EarlyCache {
    options: BTreeMap<Arc<str>, Cached>,
    background: Option<Rgba>,
}

#[derive(Clone, Debug, PartialEq)]
struct Cached {
    settings: Value,
    value: Value,
}

impl EarlyCache {
    pub fn of(
        settings: &[(Arc<str>, Value)],
        effective: &[(Arc<str>, Value)],
        background: Option<Rgba>,
    ) -> EarlyCache {
        let options: BTreeMap<Arc<str>, Cached> = effective
            .iter()
            .filter_map(|(name, value)| {
                let before = value_in(settings, name)?;
                (before != value).then(|| {
                    let cached = Cached {
                        settings: before.clone(),
                        value: value.clone(),
                    };
                    (Arc::clone(name), cached)
                })
            })
            .collect();
        let background = background.filter(|_| options.contains_key(UI_THEME.name));
        EarlyCache { options, background }
    }

    /// Validate both values against the current option type. Enum names or ranges may have changed.
    pub fn fitted(mut self, ed: &Editor) -> EarlyCache {
        self.options.retain(|name, cached| {
            let Some(def) = ed
                .reg
                .options
                .id(name)
                .and_then(|id| live(ed, id))
                .filter(|def| def.flags.contains(OptFlags::EARLY))
            else {
                return false;
            };
            let fits = |value: &mut Value| {
                *value = def.ty.normalize(std::mem::replace(value, Value::Nil));
                def.ty.check(value).is_ok()
            };
            fits(&mut cached.settings) && fits(&mut cached.value)
        });
        if !self.options.contains_key(UI_THEME.name) {
            self.background = None;
        }
        self
    }

    pub fn parse(text: &str) -> Option<EarlyCache> {
        let json: Json = serde_json::from_str(text).ok()?;
        let format = json.get("format").and_then(Json::as_str);
        let version = json.get("version").and_then(Json::as_u64);
        if format != Some(EARLY_CACHE_FORMAT) || version != Some(EARLY_CACHE_VERSION) {
            return None;
        }
        let options = json
            .get("options")?
            .as_object()?
            .iter()
            .filter_map(|(name, cached)| {
                let cached = Cached {
                    settings: value_from_json(cached.get("settings")?),
                    value: value_from_json(cached.get("value")?),
                };
                Some((Arc::from(name.as_str()), cached))
            })
            .collect();
        let background = json
            .get("background")
            .and_then(Json::as_str)
            .and_then(Rgba::from_hex);
        Some(EarlyCache { options, background })
    }

    pub fn render(&self) -> String {
        let options: serde_json::Map<String, Json> = self
            .options
            .iter()
            .map(|(name, cached)| {
                let entry = serde_json::json!({
                    "settings": value_to_json(&cached.settings),
                    "value": value_to_json(&cached.value),
                });
                (name.to_string(), entry)
            })
            .collect();
        let mut file = serde_json::json!({
            "format": EARLY_CACHE_FORMAT,
            "version": EARLY_CACHE_VERSION,
            "options": options,
        });
        if let Some(background) = self.background {
            file["background"] = Json::from(background.to_string());
        }
        format!("{file:#}\n")
    }

    /// Reuse the last startup result only while `settings.toml` still supplies the same value.
    pub fn first_window(&self, settings: &[(Arc<str>, Value)]) -> Vec<(Arc<str>, Value)> {
        settings
            .iter()
            .map(|(name, value)| match self.options.get(name) {
                Some(cached) if cached.settings == *value => (Arc::clone(name), cached.value.clone()),
                _ => (Arc::clone(name), value.clone()),
            })
            .collect()
    }

    /// Use the cached background only when the first window takes the cached theme.
    pub fn background(&self, settings: &[(Arc<str>, Value)]) -> Option<Rgba> {
        let theme = self.options.get(UI_THEME.name)?;
        (value_in(settings, UI_THEME.name) == Some(&theme.settings))
            .then_some(self.background)
            .flatten()
    }
}

fn value_in<'a>(values: &'a [(Arc<str>, Value)], name: &str) -> Option<&'a Value> {
    values.iter().find(|(n, _)| &**n == name).map(|(_, v)| v)
}

#[derive(Debug, Default)]
pub struct EarlyStart {
    pub settings: Vec<(Arc<str>, Value)>,
    /// The last run's values; empty under `--safe`, or without a readable file.
    pub cache: EarlyCache,
}

impl EarlyStart {
    pub fn new(ed: &Editor, cache: EarlyCache) -> EarlyStart {
        EarlyStart {
            settings: early_values(ed),
            cache: cache.fitted(ed),
        }
    }
}

pub fn early_values(ed: &Editor) -> Vec<(Arc<str>, Value)> {
    early_options(ed, |id, _| store::value(ed, id, None, None))
}

fn early_options(ed: &Editor, value: impl Fn(OptionId, &OptionDef) -> Value) -> Vec<(Arc<str>, Value)> {
    let mut early: Vec<(Arc<str>, Value)> = ed
        .reg
        .options
        .iter()
        .filter(|(id, def)| def.flags.contains(OptFlags::EARLY) && ed.reg.options.id(&def.name) == Some(*id))
        .map(|(id, def)| (Arc::clone(&def.name), value(id, def)))
        .collect();
    early.sort_by(|a, b| a.0.cmp(&b.0));
    early
}

/// After startup and under `-Q` or `--safe`, bypass the cache.
pub fn first_window(ed: &Editor) -> Vec<(Arc<str>, Value)> {
    let values = early_values(ed);
    match ed.ext.get::<EarlyStart>() {
        Some(start) => start.cache.first_window(&values),
        None => values,
    }
}

pub fn first_background(ed: &Editor) -> Option<Rgba> {
    ed.ext
        .get::<EarlyStart>()
        .and_then(|start| start.cache.background(&early_values(ed)))
        .or_else(|| face::palette_color(ed, BACKGROUND))
}

fn window_params(ed: &Editor, changed: impl Fn(&str) -> bool) -> Vec<WindowParam> {
    let font = [
        FONT_FAMILY.name,
        FONT_PROSE_FAMILY.name,
        FONT_SIZE.name,
        FONT_FALLBACK_LANG.name,
    ];
    let text = [
        FONT_ANTIALIASING.name,
        FONT_SUBPIXEL_ORDER.name,
        FONT_HINTING.name,
        FONT_SUBPIXEL_POSITIONING.name,
        FONT_GAMMA.name,
        FONT_CONTRAST.name,
        FONT_SUBPIXEL_CONTRAST.name,
    ];
    let mut params = Vec::new();
    if font.into_iter().any(&changed) {
        params.push(WindowParam::Font(font_choice(ed)));
    }
    if text.into_iter().any(&changed) {
        params.push(WindowParam::Text(text_rendering(ed)));
    }
    if changed(RENDER_BACKEND.name) {
        let backend =
            RenderBackend::from_name(&opt(ed, RENDER_BACKEND, BufferId::default(), ViewId::default()));
        params.push(WindowParam::Backend(backend.unwrap_or_default()));
    }
    if changed(FIRST_FRAME_DEADLINE_MS.name) {
        params.push(WindowParam::FirstFrameDeadline(opt(
            ed,
            FIRST_FRAME_DEADLINE_MS,
            BufferId::default(),
            ViewId::default(),
        )));
    }
    params
}

/// If startup leaves a setting unchanged, its applier never runs to replace a stale cached
/// value. A server waiting for its first window needs no warning about fixed options.
fn at_startup_done(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    let ed = cx.editor();
    let Some(start) = ed.ext.get::<EarlyStart>() else {
        return Ok(Value::Nil);
    };
    let shown = start.cache.first_window(&start.settings);
    let now = early_values(ed);
    let unapplied = |name: &str| {
        let settings = value_in(&start.settings, name);
        value_in(&shown, name) != settings && value_in(&now, name) == settings
    };
    let windowless = crate::server::awaiting_first_window(ed);
    let stale: Vec<String> = MADE_WITH
        .iter()
        .filter(|_| !windowless)
        .filter_map(|name| {
            let (first, value) = (value_in(&shown, name)?, value_in(&now, name)?);
            (first != value && value_in(&start.settings, name) != Some(first)).then(|| {
                format!(
                    "[ned][warning] {name}: the first window keeps the last run's {} (the startup files now give {}, which new windows and the next start take)",
                    value_to_json(first),
                    value_to_json(value)
                )
            })
        })
        .collect();
    for param in window_params(ed, unapplied) {
        to_windows(cx, param);
    }
    for line in stale {
        cx.editor().messages.push(line);
    }
    Ok(Value::Nil)
}

/// Preserve the normal startup cache when running with `-Q` or `--safe`.
fn at_startup_idle(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    let ed = cx.editor();
    if ed.ext.get::<StartupInfo>().is_some_and(|info| !info.user_code()) {
        return Ok(Value::Nil);
    }
    let Some(path) = ed
        .ext
        .get::<Dirs>()
        .map(|dirs| dirs.state().join(EARLY_CACHE_FILE))
    else {
        return Ok(Value::Nil);
    };
    let start = ed.ext.remove::<EarlyStart>();
    let ed = cx.editor();
    let (settings, last) = match start {
        Some(start) => (start.settings, Some(start.cache)),
        None => (early_options(ed, |_, def| default_of(def)), None),
    };
    let cache = EarlyCache::of(&settings, &early_values(ed), face::palette_color(ed, BACKGROUND));
    if last.as_ref() == Some(&cache) {
        return Ok(Value::Nil);
    }
    cx.spawn(TaskScope::Detached, "early.cache", move |core| {
        Box::pin(async move {
            let request = SaveRequest {
                create_parents: true,
                replace_protected: true,
                ..SaveRequest::default()
            };
            let text = Bytes::from(cache.render().into_bytes());
            if let Err(err) = core.services().vfs.save(&path, text, &request).await {
                tracing::warn!(target: "ned_core", path = %path.display(), %err, "the early values are not cached");
            }
        })
    });
    Ok(Value::Nil)
}

fn on_startup(unit: UnitId, kind: EventKind, callback: RustCallback) -> Subscription {
    Subscription {
        id: SubId::default(),
        kind,
        priority: 0,
        scope: Scope::Global,
        once: true,
        is_async: false,
        callback: Callback::Rust(callback),
        owner: unit,
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    let unit = reg.unit();
    reg.on(on_startup(unit, EventKind::StartupDone, Rc::new(at_startup_done)));
    reg.on(on_startup(unit, EventKind::StartupIdle, Rc::new(at_startup_idle)));
    Ok(())
}

#[cfg(test)]
mod tests {
    use slotmap::SlotMap;

    use super::*;
    use crate::view::tab::SideSlot;
    use crate::view::window::{Axis, WindowTree};

    fn frame(root: WindowTree, side: Option<SideSlot>) -> Frame {
        let selected = root.first();
        Frame {
            id: FrameId::default(),
            attachment: 0,
            pop_origin: None,
            tabs: vec![Tab {
                root,
                side,
                ..Tab::new(None, selected)
            }],
            current: 0,
            echo: EchoArea::default(),
            floats: Vec::new(),
            size_px: (80 * 8, 24 * 20),
            scale: 1.0,
            focused: true,
            metrics: None,
            minimize: 0,
            raise: 0,
            mode_line: true,
            opts: OptionCell::default(),
            mode_line_padding: 0.0,
            mode_line_gap: 0.0,
        }
    }

    #[test]
    fn a_grown_echo_area_leaves_stacked_windows_their_minimums() {
        let mut views: SlotMap<ViewId, ()> = SlotMap::with_key();
        let ids: Vec<ViewId> = (0..10).map(|_| views.insert(())).collect();
        let mut root = WindowTree::Leaf(ids[0]);
        for pair in ids.windows(2) {
            root.split(pair[0], pair[1], Axis::Vertical, true, 0.5);
        }
        let mut f = frame(root, None);
        f.echo.rows = 6;
        let areas = f.areas(&MetricsTable::fixed(8, 20, 15));
        assert_eq!(areas.echo.rows, 6, "a quarter of 24 rows");
        assert_eq!(
            areas.windows.rows, 17,
            "ten windows and more, above the mode line"
        );
        let rows: Vec<u32> = f.tabs[0]
            .root
            .layout(areas.windows)
            .iter()
            .map(|(_, r)| r.rows)
            .collect();
        assert!(rows.iter().all(|r| *r >= 1), "{rows:?}");
    }

    fn values(entries: &[(&str, Value)]) -> Vec<(Arc<str>, Value)> {
        entries.iter().map(|(n, v)| (Arc::from(*n), v.clone())).collect()
    }

    #[test]
    fn the_cache_reads_what_it_wrote_and_nothing_else() {
        let cache = EarlyCache::of(
            &values(&[
                ("font.size", Value::Num(10.5)),
                ("render.backend", Value::from("auto")),
                ("ui.theme", Value::from("dusk")),
            ]),
            &values(&[
                ("font.size", Value::Num(16.0)),
                ("render.backend", Value::from("vulkan")),
                ("ui.theme", Value::from("dawn")),
            ]),
            Some(Rgba::rgb(0xfb, 0xf1, 0xc7)),
        );
        let text = cache.render();
        assert!(text.contains(r#""format": "ned-early""#), "{text}");
        assert!(text.contains(r##""background": "#fbf1c7""##), "{text}");
        assert_eq!(EarlyCache::parse(&text), Some(cache.clone()));
        let newer = text.replace(r#""version": 1"#, r#""version": 2"#);
        assert_eq!(EarlyCache::parse(&newer), None, "another version is not read");
        assert_eq!(EarlyCache::parse("{"), None);
        assert_eq!(EarlyCache::parse("{}"), None);
    }

    #[test]
    fn frame_sizes_are_checked_before_a_window_opens() {
        let t = crate::server::tests::TestCore::new();
        t.read(|ed| {
            let scope = OptScope::Frame(FrameId::default());
            let id = ed.reg.options.id(FRAME_SIZE.name).unwrap();
            assert_eq!(live(ed, id).unwrap().ty.describe(), "a string");
            for text in ["", "1200x800", "640 x 480"] {
                assert!(store::from_text(ed, FRAME_SIZE.name, text, &scope).is_ok());
            }
            for text in ["0x700", "900x0", "wide", "1x4294967296"] {
                let error = store::from_text(ed, FRAME_SIZE.name, text, &scope).unwrap_err();
                assert!(error.to_string().contains("1200x800"));
            }
        });
    }

    #[test]
    fn the_first_window_takes_only_cached_values_its_options_take() {
        let mut ed = Editor::new(ned_display::RouteEpoch::new());
        let unit = ed.units.open("ned-core");
        crate::install(&mut Registrar::new(
            &mut ed,
            unit,
            crate::registry::OwnerClass::Base,
        ))
        .expect("the core registers");
        let file = r##"{ "format": "ned-early", "version": 1, "background": "#202840", "options": {
            "font.size": { "settings": 10.5, "value": 1000000 },
            "frame.opacity": { "settings": 100, "value": 80 },
            "font.family": { "settings": "JetBrainsMono Nerd Font Mono", "value": 7 },
            "gone.option": { "settings": 1, "value": 2 },
            "render.backend": { "settings": "auto", "value": "removed-name" }
        } }"##;
        let cache = EarlyCache::parse(file).expect("read").fitted(&ed);
        let kept: Vec<&str> = cache.options.keys().map(|name| &**name).collect();
        assert_eq!(kept, ["frame.opacity"], "only the value its option takes");
        assert_eq!(cache.background, None, "no theme is cached, so no background");
        let whole = r#"{ "format": "ned-early", "version": 1, "options": {
            "font.size": { "settings": 10.5, "value": 16 }
        } }"#;
        let cache = EarlyCache::parse(whole).expect("read").fitted(&ed);
        let settings = vec![(Arc::from("font.size"), Value::Num(10.5))];
        assert_eq!(
            cache.first_window(&settings),
            vec![(Arc::from("font.size"), Value::Num(16.0))]
        );
    }
}
