// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The quick terminal slides without redrawing. Give back the keyboard when the slide out starts.

use std::time::{Duration, Instant};

use ned_display::{QuickEdge, QuickSpec};
use ned_platform::gui::quick::{self as platform, Edge, Rect, SLIDE};
use winit::window::Window;

pub(crate) const STEP: Duration = Duration::from_millis(8);

fn edge(edge: QuickEdge) -> Edge {
    match edge {
        QuickEdge::Top => Edge::Top,
        QuickEdge::Bottom => Edge::Bottom,
        QuickEdge::Left => Edge::Left,
        QuickEdge::Right => Edge::Right,
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Slide {
    from: Rect,
    to: Rect,
    start: Instant,
    total: Duration,
    sliding_in: bool,
}

impl Slide {
    pub(crate) fn at(&self, now: Instant) -> (Rect, bool) {
        let elapsed = now.saturating_duration_since(self.start);
        let t = ned_platform::quick::progress(elapsed, self.total, self.sliding_in);
        (self.from.lerp(self.to, t), elapsed >= self.total)
    }
}

#[derive(Debug, Default)]
pub(crate) struct QuickWindow {
    pub adopted: bool,
    /// Shown or showing (the last spec followed said so).
    pub shown: bool,
    /// Its frames shown and hidden on the screen it showed on last.
    pub rects: Option<(Rect, Rect)>,
    pub slide: Option<Slide>,
    pub had_focus: bool,
}

impl QuickWindow {
    pub(crate) fn follow(&mut self, window: &Window, spec: Option<QuickSpec>, now: Instant) -> bool {
        let Some(spec) = spec else {
            return false;
        };
        if !self.adopted {
            self.adopted = platform::adopt(window);
        }
        if spec.shown == self.shown {
            return false;
        }
        if spec.shown {
            let previous = self.rects;
            let Some((shown, hidden)) = self.place_on(platform::screen(), spec) else {
                return false;
            };
            self.had_focus = window.has_focus();
            if platform::reduce_motion()
                || platform::crosses_screen(shown, hidden)
                || (self.slide.is_some() && previous != self.rects)
            {
                self.slide = None;
                platform::place(window, shown);
                platform::show(window);
                return true;
            }
            // Reverse a slide from the panel's current position to avoid a jump.
            let from = self.slide.take().map_or(hidden, |slide| slide.at(now).0);
            platform::place(window, from);
            platform::show(window);
            self.slide = Some(Slide {
                from,
                to: shown,
                start: now,
                total: SLIDE,
                sliding_in: true,
            });
        } else {
            self.shown = false;
            let Some((shown, hidden)) = self.rects else {
                platform::hide(window);
                return false;
            };
            if platform::reduce_motion() || platform::crosses_screen(shown, hidden) {
                self.slide = None;
                platform::hide(window);
                return true;
            }
            let from = self.slide.take().map_or(shown, |slide| slide.at(now).0);
            self.slide = Some(Slide {
                from,
                to: hidden,
                start: now,
                total: SLIDE,
                sliding_in: false,
            });
            platform::release(window);
        }
        self.step(window, now);
        true
    }

    fn place_on(&mut self, screen: Option<Rect>, spec: QuickSpec) -> Option<(Rect, Rect)> {
        let rects = platform::placement(screen?, edge(spec.edge), spec.size);
        self.rects = Some(rects);
        self.shown = true;
        Some(rects)
    }

    pub(crate) fn stays(&self, spec: Option<QuickSpec>) -> bool {
        spec.is_none() || self.shown
    }

    /// A hide request can reach the window before the slide starts. A focus loss can come first too.
    pub(crate) fn accepts_input(&self, spec: Option<QuickSpec>) -> bool {
        spec.is_none_or(|q| q.shown && self.shown && self.had_focus)
    }

    pub(crate) fn step(&mut self, window: &Window, now: Instant) -> Option<Instant> {
        let slide = self.slide?;
        let (rect, done) = slide.at(now);
        platform::place(window, rect);
        if !done {
            return Some(now + STEP);
        }
        self.slide = None;
        if !slide.sliding_in {
            platform::hide(window);
        }
        None
    }

    /// On macOS a focus loss queued at creation can arrive before the first gain.
    /// Counting it would immediately hide the panel.
    pub(crate) fn focus_changed(&mut self, focused: bool) -> bool {
        if !self.shown {
            return false;
        }
        if focused {
            self.had_focus = true;
            return false;
        }
        std::mem::take(&mut self.had_focus)
    }

    pub(crate) fn wake_at(&self, now: Instant) -> Option<Instant> {
        self.slide.map(|_| now + STEP)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_panel_stops_taking_input_before_the_first_step_out() {
        let mut quick = QuickWindow {
            shown: true,
            ..QuickWindow::default()
        };
        let spec = QuickSpec {
            shown: true,
            edge: QuickEdge::Top,
            size: 50,
            autohide: true,
        };
        assert!(quick.accepts_input(None), "an ordinary window");
        quick.focus_changed(true);
        assert!(quick.accepts_input(Some(spec)));
        assert!(!quick.accepts_input(Some(QuickSpec { shown: false, ..spec })));
        quick.shown = false;
        assert!(!quick.accepts_input(Some(spec)), "a new show still waits");
        quick.shown = true;
        assert!(quick.focus_changed(false));
        assert!(!quick.accepts_input(Some(spec)), "autohide");
        quick.focus_changed(true);
        assert!(quick.accepts_input(Some(spec)));
    }
}
