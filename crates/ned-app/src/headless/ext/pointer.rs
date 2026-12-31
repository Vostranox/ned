// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Pointer scenarios hit-test the last snapshot. Rows include the window header, columns
//! start at the text area's left edge, and float coordinates start at the content box.
//! Axis arguments are Wayland surface pixels in vertical, horizontal order.

use std::sync::Arc;

use ned_base::{FrameId, InputSeq, ViewId, WireId};
use ned_core::value::Value;
use ned_display::{
    FrameSnap, InputEvent, Mods, MouseButton, PointerKind, PointerShape, UiMsg, hit_test, pointer_shape,
};

use crate::assemble::ServiceOverrides;
use crate::headless::harness::{CELL, Harness};
use crate::headless::screen;

pub fn services() -> ServiceOverrides {
    ServiceOverrides::default()
}

pub fn call(h: &mut Harness, call: &str, args: Vec<Value>) -> Result<Value, String> {
    let number = |i: usize| -> Result<f64, String> {
        match args.get(i) {
            None | Some(Value::Nil) => Ok(0.0),
            Some(Value::Int(n)) => Ok(*n as f64),
            Some(Value::Num(n)) => Ok(*n),
            Some(other) => Err(format!("`{call}` takes numbers, not {other:?}")),
        }
    };
    match call {
        "axis" => {
            let cell = (f32::from(CELL.0), f32::from(CELL.1));
            h.wheel(ned_display::touchpad_cells(number(1)?, number(0)?, cell), false);
        }
        "notch" => {
            let view = window(h, args.get(2))?;
            let frame = h.update(|cx| cx.editor().frame_showing(view)).ok_or("no frame")?;
            h.wheel_at(frame, view, (number(1)? as f32, number(0)? as f32), true);
        }
        "bands" => {
            let view = window(h, args.first())?;
            let shown = h
                .snapshot()
                .frames
                .iter()
                .flat_map(|f| &f.views)
                .find(|v| v.id == view)
                .ok_or("window is not visible")?;
            let ned_display::ViewContent::Text(text) = &shown.content else {
                return Err("a text window is required".into());
            };
            let rows = text
                .rows
                .iter()
                .filter(|r| r.shape.is_some())
                .map(|r| r.text.as_ref())
                .collect::<Vec<&str>>();
            return Ok(Value::from(rows.join("\n").as_str()));
        }
        // Like row_hashes, consume the frames from record_rows. Keep geometry,
        // cursor positions and highlighting comparable while a clock changes.
        "layouts" => {
            return Ok(Value::List(
                h.snapshots()
                    .iter()
                    .map(|snap| Value::Str(screen::layout(snap).into()))
                    .collect(),
            ));
        }
        "resize" => resize(h, number(0)?, number(1)?)?,
        "click" | "press" | "move" | "release" | "leave" => return pointer(h, call, args.first()),
        "focus" => focus(
            h,
            frame_id(&args)?,
            !matches!(args.get(1), Some(Value::Bool(false))),
        )?,
        "screen" => {
            let id = frame_id(&args)?;
            let text = h
                .frame_screen(id)
                .ok_or_else(|| format!("frame {} was not drawn", id.to_wire()))?;
            return Ok(Value::Str(text.into()));
        }
        _ => return Err(super::unknown("pointer", call)),
    }
    Ok(Value::Nil)
}

fn resize(h: &mut Harness, cols: f64, rows: f64) -> Result<(), String> {
    let pixels = |n: f64, size: u16| {
        (n >= 1.0 && n <= f64::from(u32::MAX) && n.fract() == 0.0)
            .then(|| (n as u32).checked_mul(u32::from(size)))
            .flatten()
    };
    let Some(size_px) = pixels(cols, CELL.0).zip(pixels(rows, CELL.1)) else {
        return Err(format!("`resize` takes a size of cells, not {cols} × {rows}"));
    };
    let frame = h
        .update(|cx| cx.editor().focused_frame())
        .ok_or("`resize` needs a focused frame")?;
    h.send(UiMsg::Resize {
        frame,
        size_px,
        scale: 1.0,
    });
    h.settle();
    Ok(())
}

fn frame_id(args: &[Value]) -> Result<FrameId, String> {
    match args.first() {
        Some(Value::Int(id)) => u64::try_from(*id).ok().and_then(FrameId::from_wire),
        _ => None,
    }
    .ok_or_else(|| format!("expected a frame id, got {:?}", args.first()))
}

/// After `frame.other` raises a frame, the core waits for the window manager to report focus.
fn focus(h: &mut Harness, frame: FrameId, focused: bool) -> Result<(), String> {
    if !h.update(|cx| cx.editor().frames.contains_key(frame)) {
        return Err(format!("no frame {}", frame.to_wire()));
    }
    h.send(UiMsg::Input(InputEvent::Focus { frame, focused }));
    h.settle();
    Ok(())
}

fn field<'v>(spec: Option<&'v Value>, name: &str) -> Option<&'v Value> {
    match spec {
        Some(Value::Map(map)) => map.get(name),
        _ => None,
    }
}

fn number(spec: Option<&Value>, name: &str) -> Result<Option<f64>, String> {
    match field(spec, name) {
        None | Some(Value::Nil) => Ok(None),
        Some(Value::Int(n)) => Ok(Some(*n as f64)),
        Some(Value::Num(n)) => Ok(Some(*n)),
        Some(other) => Err(format!("`{name}` is a number, not {other:?}")),
    }
}

fn window(h: &mut Harness, spec: Option<&Value>) -> Result<ViewId, String> {
    let buffer = match field(spec, "buffer") {
        None | Some(Value::Nil) => None,
        Some(Value::Str(name)) => Some(name),
        Some(other) => Err(format!("`buffer` is a name, not {other:?}"))?,
    };
    h.update(|cx| {
        let ed = cx.editor();
        match buffer {
            Some(name) => ed
                .buffers
                .by_name(name)
                .and_then(|b| ed.view_showing(b))
                .ok_or_else(|| format!("no window shows {name}")),
            None => ed
                .focused_frame()
                .and_then(|f| ed.focused_view(f))
                .ok_or_else(|| "no window is selected".to_owned()),
        }
    })
}

fn pixel(frame: &FrameSnap, view: ViewId, spec: Option<&Value>) -> Result<(f32, f32), String> {
    if let (Some(x), Some(y)) = (number(spec, "x")?, number(spec, "y")?) {
        return Ok((x as f32, y as f32));
    }
    let (row, col) = (
        number(spec, "row")?.unwrap_or(0.0) as f32,
        number(spec, "col")?.unwrap_or(0.0) as f32,
    );
    if let Some(float) = frame.floats.iter().find(|f| f.view == Some(view)) {
        // Floats use the same cell size as every window in the frame.
        let geom = &frame.views.first().ok_or("the frame shows no window")?.geom;
        let content = float.content_box();
        let x = content.x as f32 + (col + 0.5) * geom.grid().px();
        let y = content.y as f32 + (row + 0.5) * f32::from(geom.cell_h);
        return Ok((x, y));
    }
    let shown = frame
        .views
        .iter()
        .find(|v| v.id == view)
        .ok_or("the window is not on the last frame drawn")?;
    let geom = &shown.geom;
    let x = geom.rect.x as f32 + geom.text_x() as f32 + (col + 0.5) * geom.grid().px();
    let y = geom.rect.y as f32 + (row + 0.5) * f32::from(geom.cell_h);
    Ok((x, y))
}

fn button(spec: Option<&Value>) -> Result<MouseButton, String> {
    match field(spec, "button") {
        None | Some(Value::Nil) => Ok(MouseButton::Left),
        Some(Value::Str(name)) => match &**name {
            "left" => Ok(MouseButton::Left),
            "middle" => Ok(MouseButton::Middle),
            "right" => Ok(MouseButton::Right),
            other => Err(format!("no mouse button `{other}`")),
        },
        Some(other) => Err(format!("`button` is a name, not {other:?}")),
    }
}

fn pointer(h: &mut Harness, call: &str, spec: Option<&Value>) -> Result<Value, String> {
    let view = window(h, spec)?;
    h.settle();
    let snap = Arc::clone(h.snapshot());
    let id = h
        .core()
        .read(|r| r.editor().frame_showing(view))
        .map_err(|e| e.to_string())?
        .ok_or("no frame")?;
    let frame = snap
        .frames
        .iter()
        .find(|frame| frame.id == id)
        .ok_or("no frame was drawn")?;
    let pos = pixel(frame, view, spec)?;
    let hit = hit_test(frame, pos.0, pos.1);
    let button = button(spec)?;
    let mods = match field(spec, "modifiers") {
        None => Mods::empty(),
        Some(Value::Str(prefix)) => ned_display::parse_keys(&format!("{prefix}-<mouse-1>"))
            .map_err(|e| e.to_string())?
            .keys()[0]
            .mods(),
        _ => return Err("click modifiers must be a key modifier string".to_owned()),
    };
    let kinds = match call {
        "click" => {
            let clicks = number(spec, "clicks")?.unwrap_or(1.0).clamp(1.0, 3.0) as u8;
            vec![
                PointerKind::Press { button, clicks },
                PointerKind::Release { button },
            ]
        }
        "press" => vec![PointerKind::Press {
            button,
            clicks: number(spec, "clicks")?.unwrap_or(1.0).clamp(1.0, 3.0) as u8,
        }],
        "move" => vec![PointerKind::Move],
        "release" => vec![PointerKind::Release { button }],
        _ => vec![PointerKind::Leave],
    };
    for kind in kinds {
        h.send(UiMsg::Input(InputEvent::Pointer {
            seq: InputSeq::default(),
            frame: frame.id,
            kind,
            hit,
            pos,
            mods,
        }));
    }
    h.settle();
    if call == "leave" {
        return Ok(Value::Nil);
    }
    // The event may have changed what's under the pointer. Use the new snapshot for its shape.
    let answered = h.snapshot();
    let hit = answered
        .frames
        .iter()
        .find(|f| f.id == frame.id)
        .and_then(|f| hit_test(f, pos.0, pos.1));
    let shape = match pointer_shape(hit.as_ref(), answered.hover.as_ref()) {
        PointerShape::Arrow => "arrow",
        PointerShape::Text => "text",
        PointerShape::Hand => "hand",
        PointerShape::ColResize => "col-resize",
        PointerShape::RowResize => "row-resize",
    };
    Ok(Value::Str(Arc::from(shape)))
}
