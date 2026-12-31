// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Only a spinner that made it into a visible row needs a timer. A tick shares the last
//! snapshot's rows, layouts and styles. Both the GPU and text output read the phase at draw time.

use std::sync::Arc;
use std::time::Instant;

use ned_base::{FrameId, ViewId, budget};
use ned_display::{
    DisplayRow, FrameSnap, IconShape, LifecycleEvent, Publisher, RectPx, StyleTable, ViewContent, ViewSnap,
};
use smallvec::SmallVec;

use super::Redisplay;
use crate::editor::Editor;
use crate::files::marks::{Spinner, spinner_step};

#[derive(Debug, Default)]
pub(crate) struct Spinners {
    pub(crate) clock: Spinner,
    hidden: SmallVec<[FrameId; 1]>,
    suspended: bool,
    pub(super) visibility_changed: bool,
}

impl Spinners {
    pub(super) fn visible_frame(&self, frame: &FrameSnap) -> bool {
        !self.suspended
            && !self.hidden.contains(&frame.id)
            && frame.window.quick.is_none_or(|q| q.shown)
            && frame.size_px.0 > 0
            && frame.size_px.1 > 0
    }

    pub(crate) fn lifecycle(&mut self, event: LifecycleEvent) {
        match event {
            LifecycleEvent::Occluded { frame, occluded } => {
                self.hidden.retain(|id| *id != frame);
                if occluded {
                    self.hidden.push(frame);
                }
            }
            LifecycleEvent::Suspended => self.suspended = true,
            LifecycleEvent::Resumed => self.suspended = false,
            _ => return,
        }
        self.visibility_changed = true;
    }

    pub(super) fn show(
        &mut self,
        ed: &mut Editor,
        frames: &mut [FrameSnap],
        styles: &StyleTable,
        now: Instant,
        offscreen: bool,
    ) {
        self.visibility_changed = false;
        self.hidden.retain(|id| ed.frames.get(*id).is_some());
        let mut shown = false;
        let mut windows = SmallVec::<[ViewId; 4]>::new();
        let mut any = false;
        for frame in frames {
            if self.visible_frame(frame) {
                shown = true;
                windows.extend(frame.views.iter().map(|v| v.id));
                windows.extend(frame.floats.iter().filter_map(|f| f.view));
                if visible(frame, styles) {
                    frame.spinner = Some(if offscreen {
                        spinner_step(ed)
                    } else {
                        self.clock.show(ed, now)
                    });
                    any = true;
                }
            }
        }
        if offscreen {
            return;
        }
        ed.timers.pause_redraws(!shown);
        crate::image::animation_visibility(ed, &windows);
        crate::files::sync::poll_windows(ed, windows.into_iter(), now);
        if !any {
            self.clock.stop();
        }
    }
}

impl Redisplay {
    pub(crate) fn turn_spinners(&mut self, now: Instant, publisher: &Publisher) {
        let phase = self.spinners.clock.advance(now);
        let Some(mut snapshot) = publisher.for_animation() else {
            return;
        };
        for frame in &mut snapshot.frames {
            if frame.spinner.is_some() {
                frame.spinner = Some(phase);
            }
        }
        self.seq += 1;
        snapshot.seq = self.seq;
        snapshot.times.built = budget::monotonic_us();
        snapshot.times.published = snapshot.times.built;
        publisher.publish(snapshot);
    }
}

pub(super) fn spins(row: &DisplayRow, styles: &StyleTable, width: u32) -> bool {
    row.runs.iter().any(|run| {
        run.x < width
            && run.w > 0
            && styles.get(run.style).icon == Some(IconShape::Spinner)
            && !row.run_text(run).trim().is_empty()
    })
}

fn rows_spin(rows: &[Arc<DisplayRow>], rect: RectPx, offset: i32, styles: &StyleTable) -> bool {
    if rect.w == 0 || rect.h == 0 {
        return false;
    }
    let mut y = rect.y.saturating_add(offset);
    for row in rows {
        if y >= rect.bottom() {
            break;
        }
        y = y.saturating_add(i32::from(row.height));
        if y > rect.y && spins(row, styles, rect.w) {
            return true;
        }
    }
    false
}

fn visible(frame: &FrameSnap, styles: &StyleTable) -> bool {
    let view_spins = |view: &ViewSnap| {
        if view.geom.rect.h == 0 {
            return false;
        }
        if view
            .header
            .iter()
            .chain(&view.mode_line)
            .any(|r| spins(r, styles, view.geom.rect.w))
        {
            return true;
        }
        let ViewContent::Text(text) = &view.content else {
            return false;
        };
        rows_spin(&text.rows, view.text_area(), text.top_px, styles)
    };
    let echo = &frame.echo;
    frame
        .mode_line
        .as_ref()
        .is_some_and(|bar| bar.rect.h > 0 && spins(&bar.row, styles, bar.rect.w))
        || frame.views.iter().chain(&echo.prompt).any(|v| view_spins(v))
        || frame
            .floats
            .iter()
            .any(|float| float.terminal.is_none() && rows_spin(&float.rows, float.rows_box(), 0, styles))
        || (echo.own_prompt().is_none() && rows_spin(&echo.rows, echo.rect, 0, styles))
}
