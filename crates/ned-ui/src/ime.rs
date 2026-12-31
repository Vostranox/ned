// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The core restricts composition to text input states so the IME cannot swallow editor commands.

use std::sync::Arc;

use ned_base::InputSeq;
use ned_display::{
    FloatSnap, ImePurpose, ImeRequest, InputEvent, MetricsTable, RectPx, TermCursor, TermHandle, TextSource,
    ViewContent, ViewSnap,
};
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event::Ime;
use winit::window::Window;

use crate::overlay::{self, Z_PREEDIT};

fn clear(seq: InputSeq) -> InputEvent {
    InputEvent::Preedit {
        seq,
        text: Box::from(""),
        cursor: None,
    }
}

pub(crate) trait ImeWindow {
    fn set_ime_allowed(&self, allowed: bool);
    fn set_ime_purpose(&self, purpose: ImePurpose);
    /// Where the candidate window goes, in physical pixels of the window.
    fn set_ime_cursor_area(&self, area: RectPx);
}

impl ImeWindow for Window {
    fn set_ime_allowed(&self, allowed: bool) {
        ned_platform::gui::window::set_ime_allowed(self, allowed);
    }

    fn set_ime_purpose(&self, purpose: ImePurpose) {
        Window::set_ime_purpose(
            self,
            match purpose {
                ImePurpose::Normal => winit::window::ImePurpose::Normal,
                ImePurpose::Terminal => winit::window::ImePurpose::Terminal,
            },
        );
    }

    fn set_ime_cursor_area(&self, area: RectPx) {
        Window::set_ime_cursor_area(
            self,
            PhysicalPosition::new(area.x, area.y),
            PhysicalSize::new(area.w.max(1), area.h.max(1)),
        );
    }
}

/// Only the UI has the terminal cursor from the last extraction.
pub fn terminal_area(
    request: &ImeRequest,
    views: &[Arc<ViewSnap>],
    cursor_of: impl Fn(&TermHandle) -> Option<TermCursor>,
) -> ImeRequest {
    if request.purpose != ImePurpose::Terminal || request.area.is_some() {
        return *request;
    }
    let area = views.iter().filter(|v| v.selected).find_map(|view| {
        let ViewContent::Terminal(term) = &view.content else {
            return None;
        };
        let cursor = cursor_of(&term.term)?;
        let geom = &view.geom;
        // The grid starts below the header row, as `ned-render` places it.
        let top = view.header.as_ref().map_or(0, |h| u32::from(h.height));
        let (col, w) = geom.grid().span(u32::from(cursor.col), 1);
        let x = geom.text_x() + col;
        let y = top + u32::from(cursor.row) * u32::from(geom.cell_h);
        Some(RectPx {
            x: geom.rect.x.saturating_add(i32::try_from(x).ok()?),
            y: geom.rect.y.saturating_add(i32::try_from(y).ok()?),
            w,
            h: u32::from(geom.cell_h),
        })
    });
    ImeRequest { area, ..*request }
}

#[derive(Debug, Default)]
pub(crate) struct ImeState {
    allowed: bool,
    purpose: Option<ImePurpose>,
    area: Option<RectPx>,
    /// The IME cursor is a byte range, nonempty for the segment being converted.
    composing: Option<(String, Option<(usize, usize)>)>,
    /// winit sends an empty preedit before a commit in the same batch. Hold its sequence
    /// number for the commit to avoid a frame with a gap.
    clearing: Option<InputSeq>,
}

impl ImeState {
    pub fn new() -> ImeState {
        ImeState::default()
    }

    #[cfg(feature = "test-hooks")]
    pub fn allowed(&self) -> bool {
        self.allowed
    }

    /// Set purpose before enabling so winit sends it on enable. Send the area afterwards
    /// because text-input-v3 resets it. Even with the IME off, macOS positions its
    /// input-source indicator at the last area sent.
    pub fn follow(&mut self, window: &impl ImeWindow, request: &ImeRequest) {
        if request.allowed {
            if self.purpose != Some(request.purpose) {
                window.set_ime_purpose(request.purpose);
                self.purpose = Some(request.purpose);
            }
            if !self.allowed {
                tracing::debug!(target: "ned_ui", purpose = ?request.purpose, area = ?request.area, "the input method is allowed");
                window.set_ime_allowed(true);
                self.allowed = true;
                self.area = None;
            }
        } else if self.allowed {
            tracing::debug!(target: "ned_ui", "the input method is not allowed");
            window.set_ime_allowed(false);
            self.allowed = false;
        }
        if let Some(area) = request.area
            && self.area != Some(area)
        {
            window.set_ime_cursor_area(area);
            self.area = Some(area);
        }
    }

    /// Keep rescue keys out of the IME and clear any composition in the core.
    pub fn suspend(
        &mut self,
        window: &impl ImeWindow,
        next_seq: impl FnOnce() -> InputSeq,
    ) -> Option<InputEvent> {
        if self.allowed {
            window.set_ime_allowed(false);
            self.allowed = false;
        }
        self.end(next_seq)
    }

    pub fn event(&mut self, ime: Ime, next_seq: impl FnOnce() -> InputSeq) -> Option<InputEvent> {
        match ime {
            Ime::Preedit(text, _) if text.is_empty() => {
                if self.composing.take().is_some() {
                    self.clearing = Some(next_seq());
                }
                None
            }
            Ime::Preedit(text, cursor) => {
                let seq = self.clearing.take().unwrap_or_else(next_seq);
                self.composing = Some((text.clone(), cursor));
                let byte = |b: usize| u32::try_from(b).unwrap_or(u32::MAX);
                Some(InputEvent::Preedit {
                    seq,
                    text: text.into_boxed_str(),
                    cursor: cursor.map(|(start, end)| (byte(start), byte(end))),
                })
            }
            // The core may already have selected a different view since the last draw.
            Ime::Commit(text) if !text.is_empty() => {
                self.composing = None;
                Some(InputEvent::Text {
                    seq: self.clearing.take().unwrap_or_else(next_seq),
                    text: text.into_boxed_str(),
                    source: TextSource::Ime,
                })
            }
            Ime::Commit(_) | Ime::Disabled => self.end(next_seq),
            // Wayland focus-in re-enables text-input-v3 without a cursor rectangle. Resend it.
            Ime::Enabled => {
                self.area = None;
                None
            }
        }
    }

    /// Flush before the next input or at the end of the batch.
    pub fn flush(&mut self) -> Option<InputEvent> {
        self.clearing.take().map(clear)
    }

    /// A hiding panel's composition and held clear belong to that panel alone.
    pub fn discard(&mut self) {
        self.composing = None;
        self.clearing = None;
    }

    fn end(&mut self, next_seq: impl FnOnce() -> InputSeq) -> Option<InputEvent> {
        let composed = self.composing.take().is_some();
        let seq = self.clearing.take().or_else(|| composed.then(next_seq))?;
        Some(clear(seq))
    }

    /// Only terminals need an overlay. Drawing it before the core updates inline text
    /// could briefly show the composition in the wrong place.
    pub fn overlay(&self, request: &ImeRequest, metrics: &MetricsTable) -> Option<FloatSnap> {
        if request.purpose != ImePurpose::Terminal {
            return None;
        }
        let (text, cursor) = self.composing.as_ref()?;
        let area = request.area?;
        let cells = overlay::cells(text);
        let segment = cursor.map(|(start, end)| boundary_at(text, start)..boundary_at(text, end));
        let row = overlay::styled_row(text, segment, (request.style, request.segment), metrics);
        let rect = RectPx {
            x: area.x,
            y: area.y,
            w: metrics.col_x(cells),
            h: u32::from(metrics.cell_h),
        };
        Some(overlay::float(Z_PREEDIT, rect, vec![row], 0))
    }
}

/// The grapheme boundary at or before this IME byte offset.
fn boundary_at(text: &str, at: usize) -> usize {
    use unicode_segmentation::UnicodeSegmentation;
    if at >= text.len() {
        return text.len();
    }
    text.grapheme_indices(true)
        .take_while(|(offset, _)| *offset <= at)
        .last()
        .map_or(0, |(offset, _)| offset)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    #[test]
    fn an_ime_segment_cannot_separate_an_accent_from_its_letter() {
        let text = "e\u{301}a";
        assert_eq!(boundary_at(text, 1), 0);
        assert_eq!(boundary_at(text, 3), 3);
    }

    #[derive(Default)]
    struct Recorder(RefCell<Vec<bool>>);

    impl ImeWindow for Recorder {
        fn set_ime_allowed(&self, allowed: bool) {
            self.0.borrow_mut().push(allowed);
        }

        fn set_ime_purpose(&self, _: ImePurpose) {}

        fn set_ime_cursor_area(&self, _: RectPx) {}
    }

    fn request(allowed: bool) -> ImeRequest {
        ImeRequest {
            allowed,
            purpose: ImePurpose::Normal,
            area: Some(CURSOR),
            ..ImeRequest::default()
        }
    }

    const CURSOR: RectPx = RectPx {
        x: 80,
        y: 40,
        w: 8,
        h: 20,
    };

    #[test]
    fn the_overlay_suspends_the_ime_and_drops_the_composition() {
        let window = Recorder::default();
        let mut ime = ImeState::new();
        ime.follow(&window, &request(true));
        ime.event(Ime::Preedit("にほ".into(), None), || InputSeq(3));
        let cleared = ime.suspend(&window, || InputSeq(4));
        assert!(matches!(
            cleared,
            Some(InputEvent::Preedit { seq: InputSeq(4), ref text, .. }) if text.is_empty()
        ));
        let terminal = ImeRequest {
            purpose: ImePurpose::Terminal,
            ..request(true)
        };
        assert!(
            ime.overlay(&terminal, &MetricsTable::default()).is_none(),
            "nothing composed"
        );
        assert!(ime.suspend(&window, || InputSeq(5)).is_none(), "once");
        ime.follow(&window, &request(true));
        assert_eq!(*window.0.borrow(), [true, false, true]);
    }

    #[test]
    fn a_commit_after_forbid_still_reaches_the_core_in_place_of_the_clear() {
        for empty_preedit in [false, true] {
            let window = Recorder::default();
            let mut ime = ImeState::new();
            ime.follow(&window, &request(true));
            let mut seq = InputSeq(0);
            let mut next = || {
                seq = seq.next();
                seq
            };
            let preedit = ime.event(Ime::Preedit("x".into(), None), &mut next);
            assert!(matches!(
                preedit,
                Some(InputEvent::Preedit { seq: InputSeq(1), .. })
            ));
            ime.follow(&window, &request(false));
            if empty_preedit {
                assert!(ime.event(Ime::Preedit(String::new(), None), &mut next).is_none());
            }
            assert_eq!(
                ime.event(Ime::Commit("x".into()), &mut next),
                Some(InputEvent::Text {
                    seq: InputSeq(2),
                    text: "x".into(),
                    source: TextSource::Ime,
                })
            );
            assert!(ime.event(Ime::Disabled, &mut next).is_none());
            assert!(ime.flush().is_none());
            assert_eq!(seq, InputSeq(2));
        }
    }

    #[test]
    fn compositions_and_commits_become_input_events() {
        let mut ime = ImeState::new();
        ime.follow(&Recorder::default(), &request(true));
        let mut seq = InputSeq(10);
        let mut next = || {
            seq = seq.next();
            seq
        };
        assert!(ime.event(Ime::Enabled, &mut next).is_none());
        assert!(
            ime.event(Ime::Preedit(String::new(), None), &mut next).is_none(),
            "nothing to clear"
        );
        let preedit = ime.event(Ime::Preedit("にほ".into(), Some((0, 6))), &mut next);
        assert!(matches!(
            preedit,
            Some(InputEvent::Preedit { seq: InputSeq(11), ref text, cursor: Some((0, 6)) }) if &**text == "にほ"
        ));
        assert!(
            ime.event(Ime::Preedit(String::new(), None), &mut next).is_none(),
            "the clear waits for the commit"
        );
        let commit = ime.event(Ime::Commit("日本".into()), &mut next);
        assert!(
            matches!(
                commit,
                Some(InputEvent::Text { seq: InputSeq(12), ref text, source: TextSource::Ime }) if &**text == "日本"
            ),
            "the commit takes the clear's place: {commit:?}"
        );
        assert!(ime.flush().is_none(), "nothing held");
        ime.event(Ime::Preedit("か".into(), None), &mut next);
        assert!(ime.event(Ime::Preedit(String::new(), None), &mut next).is_none());
        let next_preedit = ime.event(Ime::Preedit("き".into(), None), &mut next);
        assert!(
            matches!(
                next_preedit,
                Some(InputEvent::Preedit {
                    seq: InputSeq(14),
                    ..
                })
            ),
            "a preedit takes the clear's place too: {next_preedit:?}"
        );
        assert!(ime.event(Ime::Preedit(String::new(), None), &mut next).is_none());
        assert!(
            matches!(ime.flush(), Some(InputEvent::Preedit { seq: InputSeq(15), ref text, .. }) if text.is_empty()),
            "a composition cancelled is cleared when winit's batch ends"
        );
        assert!(ime.flush().is_none(), "once");
        ime.event(Ime::Preedit("か".into(), None), &mut next);
        assert!(
            matches!(ime.event(Ime::Disabled, &mut next), Some(InputEvent::Preedit { ref text, .. }) if text.is_empty()),
            "a composition cut short is cleared in the core"
        );
        assert!(ime.event(Ime::Disabled, &mut next).is_none());
    }
}
