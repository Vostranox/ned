// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Redisplay, the renderer and terminal grids must use the same scaled cells.
//! The mode line, echo area and floats keep the frame's size.

use ned_display::{KeyCode, KeySeq, MetricsTable};

use super::faces;
use crate::command::args::Args;
use crate::command::def::{CmdResult, CommandDef, Handler};
use crate::command::invocation::{Invocation, Prefix};
use crate::cx::Cx;
use crate::editor::Editor;
use crate::registry::{RegisterError, Registrar};

pub const TEXT_SCALE_ADJUST: &str = "ui.text_scale_adjust";
pub const TEXT_SCALE_UP: &str = "ui.text_scale_up";
pub const TEXT_SCALE_DOWN: &str = "ui.text_scale_down";
pub const TEXT_SCALE_RESET: &str = "ui.text_scale_reset";

pub const STEP_PCT: i32 = 10;

const STEPS: std::ops::RangeInclusive<i32> = {
    let (smallest, largest) = ned_display::SIZE_CLASS_RANGE;
    (smallest as i32 - 100) / STEP_PCT..=(largest as i32 - 100) / STEP_PCT
};

pub fn percent(steps: i32) -> u32 {
    u32::try_from(100 + steps.clamp(*STEPS.start(), *STEPS.end()) * STEP_PCT).unwrap_or(100)
}

pub fn current(ed: &Editor) -> u32 {
    percent(ed.ext.get::<super::Faces>().map_or(0, |f| f.scale))
}

pub fn text_pct(ed: &Editor) -> u16 {
    u16::try_from(current(ed)).unwrap_or(100)
}

/// `None` at 100% or an unmeasured size means use the frame's own metrics.
pub fn text_metrics(ed: &Editor, metrics: &MetricsTable) -> Option<MetricsTable> {
    metrics.scaled(text_pct(ed))
}

/// A buffer's share of the global scale is rounded to the nearest size class.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextShare(pub u16);

pub fn set_share(ed: &mut Editor, buf: ned_base::BufferId, pct: Option<u16>) {
    let pct = pct.filter(|&pct| pct != 100);
    let Some(b) = ed.buffers.get_mut(buf) else {
        return;
    };
    if b.ext.get::<TextShare>().map(|s| s.0) == pct {
        return;
    }
    match pct {
        Some(pct) => b.ext.insert(TextShare(pct)),
        None => b.ext.remove::<TextShare>(),
    };
    ed.dirty_mut().all = true;
}

pub(crate) fn share_of(ed: &Editor, buf: ned_base::BufferId) -> Option<u16> {
    ed.buffers.get(buf)?.ext.get::<TextShare>().map(|s| s.0)
}

/// Layout uses size classes ten percentage points apart.
pub fn shared_pct(pct: u16, share: u16) -> u16 {
    let (smallest, largest) = ned_display::SIZE_CLASS_RANGE;
    let exact = u32::from(pct) * u32::from(share);
    let tenths = (exact + 500) / 1000;
    u16::try_from(tenths * 10)
        .unwrap_or(largest)
        .clamp(smallest, largest)
}

pub(crate) fn buffer_text_pct(ed: &Editor, buf: ned_base::BufferId) -> u16 {
    let pct = text_pct(ed);
    share_of(ed, buf).map_or(pct, |share| shared_pct(pct, share))
}

pub fn buffer_text_metrics(
    ed: &Editor,
    buf: ned_base::BufferId,
    metrics: &MetricsTable,
) -> Option<MetricsTable> {
    metrics.scaled(buffer_text_pct(ed, buf))
}

/// Returns the scale in percent.
pub fn set_steps(ed: &mut Editor, steps: i32) -> u32 {
    let steps = steps.clamp(*STEPS.start(), *STEPS.end());
    if faces(ed).scale != steps {
        faces(ed).scale = steps;
        ed.dirty_mut().all = true;
        // A window keeps its pixels, but rows fitted to its text grid have a new width.
        let frames: Vec<_> = ed.frames.keys().collect();
        for frame in frames {
            crate::view::ops::layout_changed(ed, frame);
        }
    }
    percent(steps)
}

/// Image and PDF zoom remaps share this key interpretation. `None` resets the scale.
pub fn wanted(keys: &KeySeq) -> Option<i32> {
    let last = match keys {
        KeySeq::Keys(keys) => keys.last().map(|k| k.code()),
        _ => None,
    };
    match last {
        Some(KeyCode::Char('-' | '_')) => Some(-1),
        Some(KeyCode::Char('0')) => None,
        _ => Some(1),
    }
}

fn change(ed: &mut Editor, steps: Option<i32>) {
    let target = steps.map_or(0, |n| faces(ed).scale.saturating_add(n));
    let pct = set_steps(ed, target);
    ed.message(format!("Text scale {pct}%"));
}

fn adjust(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    crate::keymap::repeat::group_when_named(cx.editor(), inv);
    let by = |n: i32| match inv.prefix {
        Prefix::Number(count) => n.saturating_mul(i32::try_from(count).unwrap_or(1)),
        _ => n,
    };
    change(cx.editor(), wanted(&inv.keys).map(by));
    Ok(())
}

fn up(cx: &mut Cx<'_>, _inv: &Invocation, _args: &Args) -> CmdResult {
    change(cx.editor(), Some(1));
    Ok(())
}

fn down(cx: &mut Cx<'_>, _inv: &Invocation, _args: &Args) -> CmdResult {
    change(cx.editor(), Some(-1));
    Ok(())
}

fn reset(cx: &mut Cx<'_>, _inv: &Invocation, _args: &Args) -> CmdResult {
    change(cx.editor(), None);
    Ok(())
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.command(CommandDef::anywhere(
        TEXT_SCALE_ADJUST,
        "Make the text of every window larger (+, =), smaller (-) or its normal size (0), then go on with \
         those keys.",
        Handler::Sync(adjust),
    ))?;
    reg.command(CommandDef::anywhere(
        TEXT_SCALE_UP,
        "Make the text of every window one step larger. In a picture or a PDF its keys zoom in instead.",
        Handler::Sync(up),
    ))?;
    reg.command(CommandDef::anywhere(
        TEXT_SCALE_DOWN,
        "Make the text of every window one step smaller. In a picture or a PDF its keys zoom out instead.",
        Handler::Sync(down),
    ))?;
    reg.command(CommandDef::anywhere(
        TEXT_SCALE_RESET,
        "Show the text of every window at its normal size again. In a picture or a PDF its keys fit it \
         to the window instead.",
        Handler::Sync(reset),
    ))?;
    Ok(())
}
