// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::time::Duration;

pub const SUPPORTED: bool = cfg!(any(target_os = "macos", windows));

pub const UNSUPPORTED: &str = "the window manager places a drop-down terminal here: bind its key to `ned -c \
     --class NAME --terminal` and give that class a rule (the server guide's drop-down terminal)";

/// The UI skips the slide for reduced motion.
pub const SLIDE: Duration = Duration::from_millis(200);

/// A rectangle in points (macOS) or physical pixels (Windows), `y` growing downward from the top left of
/// the primary screen.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Rect {
    pub fn lerp(self, to: Rect, t: f64) -> Rect {
        let t = t.clamp(0.0, 1.0);
        let mix = |a: f64, b: f64| a + (b - a) * t;
        Rect {
            x: mix(self.x, to.x),
            y: mix(self.y, to.y),
            w: mix(self.w, to.w),
            h: mix(self.h, to.h),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Edge {
    #[default]
    Top,
    Bottom,
    Left,
    Right,
}

/// Returns the shown and hidden rectangles. `screen` excludes the menu bar, Dock or taskbar.
pub fn placement(screen: Rect, edge: Edge, percent: u8) -> (Rect, Rect) {
    let share = f64::from(percent.clamp(10, 100)) / 100.0;
    let (w, h) = match edge {
        Edge::Top | Edge::Bottom => (screen.w, (screen.h * share).round()),
        Edge::Left | Edge::Right => ((screen.w * share).round(), screen.h),
    };
    let (x, y, hidden_x, hidden_y) = match edge {
        Edge::Top => (screen.x, screen.y, screen.x, screen.y - h),
        Edge::Bottom => (screen.x, screen.y + screen.h - h, screen.x, screen.y + screen.h),
        Edge::Left => (screen.x, screen.y, screen.x - w, screen.y),
        Edge::Right => (screen.x + screen.w - w, screen.y, screen.x + screen.w, screen.y),
    };
    let shown = Rect { x, y, w, h };
    let hidden = Rect {
        x: hidden_x,
        y: hidden_y,
        w,
        h,
    };
    (shown, hidden)
}

pub fn progress(elapsed: Duration, total: Duration, sliding_in: bool) -> f64 {
    if total.is_zero() {
        return 1.0;
    }
    let t = (elapsed.as_secs_f64() / total.as_secs_f64()).clamp(0.0, 1.0);
    if sliding_in {
        1.0 - (1.0 - t).powi(3)
    } else {
        t.powi(3)
    }
}
