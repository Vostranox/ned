// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Preview numeric colours only. X colour names stay plain.
//! The viewport decorator cannot create missing faces. It flags them for `view.visible_range`,
//! which has mutable editor access. The cache size doubles as the redraw epoch, so a new
//! colour can appear one frame later.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use ned_base::{BufferId, FaceId, KeymapId, ModeId, Pos, SubId, UnitId};
use ned_core::command::{Args, CmdError, CmdResult, CommandDef, Handler, Invocation};
use ned_core::cx::Cx;
use ned_core::decor::{HighlightSink, ViewCtx, ViewportDecorator};
use ned_core::editor::Editor;
use ned_core::event::bus::{Scope, Subscription};
use ned_core::event::hooks::HookErrors;
use ned_core::event::kinds::EventKind;
use ned_core::face::{ColorRef, FaceSpec};
use ned_core::mode::activate::set_minor;
use ned_core::mode::def::{Detect, ModeDef, ModeKind, ModePredicate};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::{Callback, Handle, Value};
use ned_display::Rgba;
use ned_text::Text;
use smallvec::SmallVec;

pub const MODE: &str = "color-preview";

const NAMESPACE: &str = "color-preview";

/// Above the syntax highlighting, under the searches' highlights.
const PRIORITY: i32 = 150;

/// Buffers share the face cache. Each has its own flag for missing faces.
#[derive(Clone, Debug, Default)]
struct Cache(Rc<RefCell<HashMap<Rgba, FaceId>>>, Cell<bool>);

#[derive(Debug)]
struct Listening(SubId);

#[derive(Debug, Default)]
struct Owner(Option<UnitId>);

#[derive(Clone, Debug, PartialEq, Eq)]
struct Written {
    range: Range<Pos>,
    color: Rgba,
}

fn colors(text: &str, base: Pos) -> Vec<Written> {
    let b = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let found = match b[i] {
            b'#' if i == 0 || !b[i - 1].is_ascii_alphanumeric() => hex(&text[i..]),
            b'r' | b'h' if i == 0 || !b[i - 1].is_ascii_alphanumeric() => function(&text[i..]),
            _ => None,
        };
        match found {
            Some((len, color)) => {
                out.push(Written {
                    range: base + i..base + i + len,
                    color,
                });
                i += len;
            }
            None => i += 1,
        }
    }
    out
}

fn hex(s: &str) -> Option<(usize, Rgba)> {
    let digits = s[1..].bytes().take_while(u8::is_ascii_hexdigit).count();
    let at = |i: usize| u8::from_str_radix(&s[1 + i..3 + i], 16).ok();
    let nibble = |i: usize| u8::from_str_radix(&s[1 + i..2 + i], 16).ok().map(|n| n * 17);
    let color = match digits {
        3 => rgba(nibble(0)?, nibble(1)?, nibble(2)?, 255),
        6 => rgba(at(0)?, at(2)?, at(4)?, 255),
        8 => rgba(at(0)?, at(2)?, at(4)?, at(6)?),
        _ => return None,
    };
    Some((1 + digits, color))
}

const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Rgba {
    Rgba { r, g, b, a }
}

/// Bound the search for `)` while leaving room for `hsla(360deg, 100%, 100%, 100%)` and spaces.
const FUNCTION_ARGS: usize = 64;

/// Check the whole function name before scanning ahead for `)` on every `r` or `h`.
fn function(s: &str) -> Option<(usize, Rgba)> {
    let (name, hsl) = [("rgba(", false), ("rgb(", false), ("hsla(", true), ("hsl(", true)]
        .into_iter()
        .find(|(name, _)| s.starts_with(name))?;
    let rest = &s[name.len()..];
    let window = rest
        .char_indices()
        .take_while(|&(i, c)| i <= FUNCTION_ARGS && c != '\n')
        .last()
        .map_or(0, |(i, c)| i + c.len_utf8());
    let close = rest[..window].find(')')?;
    let inside = &rest[..close];
    let values: Vec<&str> = inside
        .split(|c: char| c == ',' || c == '/' || c.is_whitespace())
        .filter(|v| !v.is_empty())
        .collect();
    if !(3..=4).contains(&values.len()) {
        return None;
    }
    let alpha = match values.get(3) {
        Some(a) => unit(a, 1.0)?,
        None => 1.0,
    };
    let (r, g, b) = if hsl {
        let h = values[0].trim_end_matches("deg").parse::<f64>().ok()?;
        hsl_to_rgb(h, unit(values[1], 100.0)?, unit(values[2], 100.0)?)
    } else {
        (
            unit(values[0], 255.0)?,
            unit(values[1], 255.0)?,
            unit(values[2], 255.0)?,
        )
    };
    let byte = |v: f64| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    Some((
        name.len() + close + 1,
        rgba(byte(r), byte(g), byte(b), byte(alpha)),
    ))
}

fn unit(v: &str, full: f64) -> Option<f64> {
    match v.strip_suffix('%') {
        Some(pct) => pct.parse::<f64>().ok().map(|p| p / 100.0),
        None => v.parse::<f64>().ok().map(|n| n / full),
    }
}

/// HSL (`h` in degrees, `s` and `l` fractions) as RGB fractions.
fn hsl_to_rgb(h: f64, s: f64, l: f64) -> (f64, f64, f64) {
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let hue = h.rem_euclid(360.0) / 60.0;
    let x = c * (1.0 - (hue % 2.0 - 1.0).abs());
    let (r, g, b) = match hue as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = l - c / 2.0;
    (r + m, g + m, b + m)
}

fn dark(color: Rgba) -> bool {
    let luminance =
        (0.2126 * f64::from(color.r) + 0.7152 * f64::from(color.g) + 0.0722 * f64::from(color.b)) / 255.0;
    luminance < 0.5
}

fn face_of(ed: &mut Editor, cache: &Cache, color: Rgba) -> FaceId {
    if let Some(&face) = cache.0.borrow().get(&color) {
        return face;
    }
    let name = format!(
        "rainbow-#{:02x}{:02x}{:02x}{:02x}",
        color.r, color.g, color.b, color.a
    );
    let text = if dark(color) {
        Rgba::rgb(255, 255, 255)
    } else {
        Rgba::rgb(0, 0, 0)
    };
    let face = ned_core::face::ensure_face(ed, &name);
    if let Some(spec) = ed.reg.faces.get_mut(face) {
        *spec = FaceSpec {
            fg: Some(ColorRef::Rgba(text)),
            bg: Some(ColorRef::Rgba(color)),
            ..FaceSpec::default()
        };
    }
    ned_core::face::invalidate(ed);
    cache.0.borrow_mut().insert(color, face);
    face
}

fn cache(ed: &mut Editor) -> Cache {
    ed.ext.get_or_default::<Cache>().clone()
}

fn make_faces(ed: &mut Editor, b: BufferId) {
    let cache = cache(ed);
    if let Some(local) = ed.buffers.get(b).and_then(|b| b.ext.get::<Cache>()) {
        local.1.set(false);
    }
    let Some(text) = ed.buffers.get(b).map(|buffer| buffer.text().clone()) else {
        return;
    };
    let shown: Vec<Range<Pos>> = ed
        .views
        .values()
        .filter(|v| v.buffer == b)
        .flat_map(|v| v.shown.iter().cloned())
        .collect();
    for part in shown {
        let (start, shown) = slice(&text, part);
        for written in colors(&shown, start) {
            face_of(ed, &cache, written.color);
        }
    }
}

fn slice(text: &Text, range: Range<Pos>) -> (Pos, Cow<'_, str>) {
    let end = text.floor_char_boundary(range.end.min(text.len()));
    let start = text.floor_char_boundary(range.start.min(end));
    (start, text.slice(start..end).to_cow())
}

fn on(ed: &Editor, b: BufferId) -> bool {
    ed.reg
        .modes
        .id(MODE)
        .is_some_and(|m| ed.buffers.get(b).is_some_and(|buffer| buffer.minors.contains(&m)))
}

fn visible_changed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let ed = cx.editor();
    let view = match args.get(1) {
        Some(Value::Handle(Handle::View(view))) => *view,
        _ => return Ok(Value::Nil),
    };
    // Reparse the visible text only if the decorator found a colour without a face.
    if let Some(b) = ed.views.get(view).map(|v| v.buffer)
        && on(ed, b)
        && ed
            .buffers
            .get(b)
            .and_then(|b| b.ext.get::<Cache>())
            .is_some_and(|cache| cache.1.get())
    {
        make_faces(ed, b);
    }
    Ok(Value::Nil)
}

struct Painter;

impl ViewportDecorator for Painter {
    fn decorate(&mut self, v: &ViewCtx<'_>, _r: Range<Pos>, out: &mut HighlightSink) {
        let Some(cache) = v.buffer_ext.get::<Cache>() else {
            return;
        };
        let faces = cache.0.borrow();
        for part in v.shown {
            let (start, shown) = slice(v.text, part.clone());
            for written in colors(&shown, start) {
                match faces.get(&written.color) {
                    Some(&face) => out.push(written.range, face, PRIORITY),
                    // Request face creation on `view.visible_range`.
                    None => cache.1.set(true),
                }
            }
        }
    }

    fn epoch(&self, v: &ViewCtx<'_>) -> u64 {
        v.buffer_ext.get::<Cache>().map_or(0, |cache| {
            u64::try_from(cache.0.borrow().len()).unwrap_or(u64::MAX)
        })
    }
}

fn enable(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let Some(Value::Handle(Handle::Buffer(b))) = args.first() else {
        return Ok(Value::Nil);
    };
    let ed = cx.editor();
    let shared = cache(ed);
    let owner = match ed.ext.get::<Owner>().and_then(|o| o.0) {
        Some(unit) => unit,
        None => {
            let unit = ed.units.open("color-preview");
            ed.ext.get_or_default::<Owner>().0 = Some(unit);
            unit
        }
    };
    let sub = ed.subscribe(Subscription {
        id: SubId::default(),
        kind: EventKind::ViewVisibleRange,
        priority: 0,
        scope: Scope::Buffer(*b),
        once: false,
        is_async: false,
        callback: Callback::Rust(Rc::new(visible_changed)),
        owner,
    });
    if let Some(buffer) = ed.buffers.get_mut(*b) {
        buffer.ext.insert(shared);
        if let Some(Listening(old)) = buffer.ext.insert(Listening(sub)) {
            ed.reg.subscriptions.remove(old);
        }
    }
    make_faces(ed, *b);
    Ok(Value::Nil)
}

fn disable(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let ed = cx.editor();
    if let Some(Value::Handle(Handle::Buffer(b))) = args.first()
        && let Some(buffer) = ed.buffers.get_mut(*b)
    {
        buffer.ext.remove::<Cache>();
        if let Some(Listening(sub)) = buffer.ext.remove::<Listening>() {
            ed.reg.subscriptions.remove(sub);
        }
    }
    Ok(Value::Nil)
}

fn theme_file(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let Some(Value::Handle(Handle::Buffer(b))) = args.first() else {
        return Ok(Value::Bool(false));
    };
    let theme = cx
        .editor()
        .buffers
        .get(*b)
        .and_then(|buffer| buffer.file.as_ref())
        .is_some_and(|file| {
            file.path.extension().is_some_and(|e| e == "toml")
                && file
                    .path
                    .parent()
                    .and_then(|dir| dir.file_name())
                    .is_some_and(|dir| dir == "themes")
        });
    Ok(Value::Bool(theme))
}

fn toggle(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    let mode = ed
        .reg
        .modes
        .id(MODE)
        .ok_or_else(|| CmdError::user("No rainbow mode"))?;
    let now = on(ed, inv.buffer);
    set_minor(cx, inv.buffer, mode, !now, HookErrors::Report).map_err(|e| CmdError::user(e.to_string()))
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.mode(ModeDef {
        id: ModeId(0),
        name: Arc::from(MODE),
        kind: ModeKind::Minor { global: false },
        parent: None,
        extra_parents: SmallVec::new(),
        lighter: Some(Arc::from(" Colours")),
        keymap: KeymapId(0),
        options: Vec::new(),
        detect: Detect::default(),
        language: None,
        initial_state: None,
        setup: Some(Callback::Rust(Rc::new(enable))),
        teardown: Some(Callback::Rust(Rc::new(disable))),
        globalize: Some(ModePredicate::Script(Callback::Rust(Rc::new(theme_file)))),
        owner: UnitId::default(),
        doc: Arc::from("Paint the colours written in the text in their colour."),
    })?;
    reg.command(CommandDef::anywhere(
        "color.preview_toggle",
        "Paint the colours written in the buffer (#RGB, #RRGGBB, rgb(), hsl()) in their colour, or stop.",
        Handler::Sync(toggle),
    ))?;
    reg.decorator(NAMESPACE, Box::new(Painter));
    Ok(())
}
