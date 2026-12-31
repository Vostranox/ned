// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Only the display glides. Hit tests and the IME follow the new rows immediately.
//! A second scroll starts from the rows' current positions to avoid a jump.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ned_base::ViewId;
use ned_display::{CursorDraw, DisplayRow, FrameSnap, RowKind, TextView, ViewContent, ViewSnap};

#[derive(Debug, Default)]
pub struct Glides {
    shown: HashMap<ViewId, Arc<ViewSnap>>,
    running: Vec<Glide>,
}

#[derive(Debug)]
struct Glide {
    to: Arc<ViewSnap>,
    /// The new view with the rows that scroll out beside its own.
    both: ViewSnap,
    /// Number of outgoing rows before the new rows in `both`.
    lead: usize,
    /// Where the first row of `both` is at the start, in pixels from the text area's top.
    from_px: i32,
    to_px: i32,
    start: Instant,
}

impl Glides {
    /// Redraw even an unchanged snapshot while gliding and once more when the glide ends.
    pub fn follow(&mut self, frame: Option<&FrameSnap>, duration: Duration, now: Instant) -> bool {
        let Some(frame) = frame.filter(|_| !duration.is_zero()) else {
            let ended = !self.running.is_empty();
            self.shown.clear();
            self.running.clear();
            return ended;
        };
        let was_running = !self.running.is_empty();
        for view in &frame.views {
            let Some(old) = self.shown.insert(view.id, Arc::clone(view)) else {
                continue;
            };
            if Arc::ptr_eq(&old, view) {
                continue;
            }
            let under_way = self.running.iter().position(|glide| glide.to.id == view.id);
            let glide = match under_way.map(|i| self.running.swap_remove(i)) {
                Some(glide) => glide.retarget(view).or_else(|| {
                    let top = glide.top_at(now.saturating_duration_since(glide.start), duration);
                    Glide::between(&glide.both, top, view, now)
                }),
                None => Glide::between(&old, 0, view, now),
            };
            self.running.extend(glide);
        }
        self.shown
            .retain(|id, _| frame.views.iter().any(|view| view.id == *id));
        self.running.retain(|glide| {
            now < glide.start + duration && frame.views.iter().any(|view| Arc::ptr_eq(view, &glide.to))
        });
        was_running || !self.running.is_empty()
    }

    pub fn running(&self) -> bool {
        !self.running.is_empty()
    }

    pub fn compose(&self, frame: &FrameSnap, duration: Duration, now: Instant) -> Option<FrameSnap> {
        if self.running.is_empty() {
            return None;
        }
        let mut glided = frame.clone();
        for glide in &self.running {
            if let Some(view) = glided.views.iter_mut().find(|view| Arc::ptr_eq(view, &glide.to)) {
                *view = Arc::new(glide.at(now.saturating_duration_since(glide.start), duration));
            }
        }
        Some(glided)
    }
}

impl Glide {
    fn between(old: &ViewSnap, top: i32, new: &Arc<ViewSnap>, start: Instant) -> Option<Glide> {
        let (ViewContent::Text(was), ViewContent::Text(now)) = (&old.content, &new.content) else {
            return None;
        };
        let same = old.geom == new.geom
            && was.buffer == now.buffer
            && was.version == now.version
            && was.images.is_empty()
            && now.images.is_empty();
        if !same {
            return None;
        }
        let scroll = scrolled(was, top, now, text_bottom(new))?;
        Some(Glide {
            to: Arc::clone(new),
            both: ViewSnap {
                content: ViewContent::Text(scroll.text),
                ..ViewSnap::clone(new)
            },
            lead: scroll.lead,
            from_px: scroll.from_px,
            to_px: scroll.to_px,
            start,
        })
    }

    /// Cursor or style changes on the same rows must not restart the glide.
    fn retarget(&self, new: &Arc<ViewSnap>) -> Option<Glide> {
        let (ViewContent::Text(target), ViewContent::Text(now), ViewContent::Text(both)) =
            (&self.to.content, &new.content, &self.both.content)
        else {
            return None;
        };
        let same = self.to.geom == new.geom
            && target.buffer == now.buffer
            && target.version == now.version
            && now.images.is_empty()
            && target.rows.len() == now.rows.len()
            && target.rows.iter().zip(&now.rows).all(|(a, b)| a.kind == b.kind);
        if !same {
            return None;
        }
        let trailing = both.rows.get(self.lead + now.rows.len()..).unwrap_or_default();
        let mut rows = Vec::with_capacity(both.rows.len());
        rows.extend(both.rows[..self.lead].iter().cloned());
        rows.extend(now.rows.iter().cloned());
        rows.extend(trailing.iter().cloned());
        let text = TextView {
            rows,
            cursors: shifted(&now.cursors, self.lead),
            ..now.clone()
        };
        Some(Glide {
            to: Arc::clone(new),
            both: ViewSnap {
                content: ViewContent::Text(text),
                ..ViewSnap::clone(new)
            },
            lead: self.lead,
            from_px: self.from_px,
            to_px: self.to_px,
            start: self.start,
        })
    }

    fn top_at(&self, elapsed: Duration, duration: Duration) -> i32 {
        let eased = ease_out(elapsed.as_secs_f32() / duration.as_secs_f32().max(f32::EPSILON));
        let travel = (self.to_px - self.from_px) as f32 * eased;
        self.from_px + travel.round() as i32
    }

    /// Trim rows above the view so the renderer needn't place them on every frame.
    fn at(&self, elapsed: Duration, duration: Duration) -> ViewSnap {
        let mut view = self.both.clone();
        let bottom = text_bottom(&view);
        if let ViewContent::Text(text) = &mut view.content {
            let mut top = self.top_at(elapsed, duration);
            let mut above = 0;
            while let Some(row) = text
                .rows
                .get(above)
                .filter(|row| top + i32::from(row.height) <= 0)
            {
                top += i32::from(row.height);
                above += 1;
            }
            let (mut end, mut y) = (above, top);
            while let Some(row) = text.rows.get(end).filter(|_| y < bottom) {
                y += i32::from(row.height);
                end += 1;
            }
            text.rows.truncate(end);
            text.rows.drain(..above);
            let (above, end) = (
                u32::try_from(above).unwrap_or(u32::MAX),
                u32::try_from(end).unwrap_or(u32::MAX),
            );
            text.cursors.retain(|cursor| (above..end).contains(&cursor.row));
            for cursor in &mut text.cursors {
                cursor.row -= above;
            }
            text.top_px = top;
        }
        view
    }
}

struct Scroll {
    text: TextView,
    lead: usize,
    from_px: i32,
    to_px: i32,
}

/// The full view height in pixels, an upper bound on the text area height.
fn text_bottom(view: &ViewSnap) -> i32 {
    i32::try_from(view.geom.rect.h).unwrap_or(i32::MAX)
}

fn shifted<C: FromIterator<CursorDraw>>(cursors: &[CursorDraw], lead: usize) -> C {
    let lead = u32::try_from(lead).unwrap_or(u32::MAX);
    cursors
        .iter()
        .map(|cursor| CursorDraw {
            row: cursor.row.saturating_add(lead),
            ..*cursor
        })
        .collect()
}

/// Both views must show the same buffer version. `top` includes any unfinished glide.
fn scrolled(was: &TextView, top: i32, now: &TextView, bottom: i32) -> Option<Scroll> {
    let first = |rows: &[Arc<DisplayRow>]| rows.first().map(|row| row.kind).filter(|kind| is_line(*kind));
    let (old_first, new_first) = (first(&was.rows)?, first(&now.rows)?);
    if old_first == new_first && top == 0 {
        return None;
    }
    if let Some(left) = was.rows.iter().position(|row| row.kind == new_first) {
        // Outgoing rows above the new ones shift the cursor indices.
        let mut from = top;
        let mut skip = 0;
        while skip < left && from + i32::from(was.rows[skip].height) <= 0 {
            from += i32::from(was.rows[skip].height);
            skip += 1;
        }
        let leaving = &was.rows[skip..left];
        let mut rows = Vec::with_capacity(leaving.len() + now.rows.len());
        rows.extend(leaving.iter().cloned());
        rows.extend(now.rows.iter().cloned());
        let text = TextView {
            rows,
            cursors: shifted(&now.cursors, leaving.len()),
            ..now.clone()
        };
        return Some(Scroll {
            text,
            lead: leaving.len(),
            from_px: from,
            to_px: -height(leaving),
        });
    }
    let came = now.rows.iter().position(|row| row.kind == old_first)?;
    // Old rows fill the bottom as new rows enter from above.
    let from = top - height(&now.rows[..came]);
    let kept = now.rows.len().saturating_sub(came).min(was.rows.len());
    let mut y = from + height(&now.rows);
    let mut rows = now.rows.clone();
    for row in &was.rows[kept..] {
        if y >= bottom {
            break;
        }
        rows.push(Arc::clone(row));
        y += i32::from(row.height);
    }
    Some(Scroll {
        text: TextView { rows, ..now.clone() },
        lead: 0,
        from_px: from,
        to_px: 0,
    })
}

fn is_line(kind: RowKind) -> bool {
    matches!(
        kind,
        RowKind::Text { .. } | RowKind::Virtual { .. } | RowKind::Fold { .. } | RowKind::Filler { .. }
    )
}

fn height(rows: &[Arc<DisplayRow>]) -> i32 {
    rows.iter().map(|row| i32::from(row.height)).sum()
}

fn ease_out(t: f32) -> f32 {
    1.0 - (1.0 - t.clamp(0.0, 1.0)).powi(3)
}
