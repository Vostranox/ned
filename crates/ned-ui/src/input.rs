// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Key presses, pointer, wheel and IME events share one `InputSeq` counter.
//! Key releases and focus changes take no number.

use std::time::{Duration, Instant};

use ned_base::{FrameId, InputSeq, InterruptState, ViewId};
use ned_display::{
    FrameSnap, Hit, InputEvent, InputOrigin, Key, KeyInput, KeyboardOpts, MetricsTable, MouseButton,
    PointerKind, chord_of, hit_test, touchpad_cells,
};
use ned_platform::gui::keys;
use winit::event::Modifiers;
use winit::window::WindowId;

const MULTI_CLICK_TIME: Duration = Duration::from_millis(500);

/// Pixel tolerance for each coordinate relative to the previous press in a multi-click.
const MULTI_CLICK_FUZZ: f32 = 3.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Scroll {
    /// Lines (columns, rows); positive moves the content right and down, towards the beginning.
    Lines(f32, f32),
    /// Pixels, same signs.
    Pixels(f64, f64),
}

#[derive(Clone, Copy, Debug)]
struct Click {
    frame: FrameId,
    at: Instant,
    pos: (f32, f32),
    button: MouseButton,
    count: u8,
}

#[derive(Debug)]
pub(crate) struct InputState {
    seq: InputSeq,
    keyboard: KeyboardOpts,
    modifiers: Modifiers,
    pointer: (f32, f32),
    /// Physical coordinates survive a change of the frame's origin without pointer motion.
    window_pointer: Option<(WindowId, (f32, f32))>,
    held: Vec<MouseButton>,
    last_click: Option<Click>,
    hover: Option<Hit>,
}

impl InputState {
    pub fn new(keyboard: KeyboardOpts) -> InputState {
        InputState {
            seq: InputSeq::ZERO,
            keyboard,
            modifiers: Modifiers::default(),
            pointer: (0.0, 0.0),
            window_pointer: None,
            held: Vec::new(),
            last_click: None,
            hover: None,
        }
    }

    pub fn modifiers(&self) -> Modifiers {
        self.modifiers
    }

    pub fn set_modifiers(&mut self, state: Modifiers) {
        self.modifiers = state;
    }

    pub fn next_seq(&mut self) -> InputSeq {
        self.seq = self.seq.next();
        self.seq
    }

    pub fn chord(&self, key: &KeyInput) -> Option<ned_display::KeyOrText> {
        chord_of(key, &self.keyboard)
    }

    /// Configured interrupt keys signal a busy core before dispatch.
    pub fn key(
        &mut self,
        key: KeyInput,
        interrupt: &InterruptState,
        interrupt_keys: &[Key],
    ) -> Option<InputEvent> {
        let chord = self.chord(&key)?;
        let interrupt = chord
            .interrupts(interrupt_keys)
            .then(|| interrupt.on_quit_key())
            .flatten();
        Some(InputEvent::Key {
            seq: self.next_seq(),
            key,
            chord,
            interrupt,
            bypassed: false,
            origin: InputOrigin::Interactive,
        })
    }

    /// The pointer moved in physical window coordinates.
    pub fn moved_in(
        &mut self,
        window: WindowId,
        (x, y): (f32, f32),
        origin: (u32, u32),
        frame: Option<&FrameSnap>,
    ) -> Option<InputEvent> {
        self.window_pointer = Some((window, (x, y)));
        self.moved(x - origin.0 as f32, y - origin.1 as f32, frame)
    }

    pub fn moved(&mut self, x: f32, y: f32, frame: Option<&FrameSnap>) -> Option<InputEvent> {
        let previous = std::mem::replace(&mut self.pointer, (x, y));
        let frame = frame?;
        if !self.held.is_empty() {
            return Some(self.pointer_event(frame, PointerKind::Move));
        }
        let hit = hit_test(frame, x, y);
        // Redisplay tracks the pixel on the bar when its segments move under a still pointer.
        let moved_on_bar =
            hit.is_some_and(|h| h.area == ned_display::HitArea::ModeLine) && previous != (x, y);
        if hit == self.hover && !moved_on_bar {
            return None;
        }
        self.hover = hit;
        Some(self.event_with(frame, PointerKind::Move, hit))
    }

    pub fn hover(&self) -> Option<&Hit> {
        self.hover.as_ref()
    }

    /// Where the pointer was last, in frame pixels.
    pub fn position(&self) -> (f32, f32) {
        self.pointer
    }

    pub fn press(
        &mut self,
        button: MouseButton,
        now: Instant,
        frame: Option<&FrameSnap>,
    ) -> Option<InputEvent> {
        let frame = frame?;
        let count = match self.last_click {
            Some(last)
                if last.frame == frame.id
                    && last.button == button
                    && now.saturating_duration_since(last.at) <= MULTI_CLICK_TIME
                    && (last.pos.0 - self.pointer.0).abs() <= MULTI_CLICK_FUZZ
                    && (last.pos.1 - self.pointer.1).abs() <= MULTI_CLICK_FUZZ =>
            {
                last.count % 3 + 1
            }
            _ => 1,
        };
        self.last_click = Some(Click {
            frame: frame.id,
            at: now,
            pos: self.pointer,
            button,
            count,
        });
        if !self.held.contains(&button) {
            self.held.push(button);
        }
        Some(self.pointer_event(
            frame,
            PointerKind::Press {
                button,
                clicks: count,
            },
        ))
    }

    pub fn release(&mut self, button: MouseButton, frame: Option<&FrameSnap>) -> Option<InputEvent> {
        let was_held = self.held.contains(&button);
        self.held.retain(|b| *b != button);
        if !was_held {
            return None;
        }
        Some(self.pointer_event(frame?, PointerKind::Release { button }))
    }

    pub fn left(&mut self, frame: Option<&FrameSnap>) -> Option<InputEvent> {
        self.window_pointer = None;
        let hovered = self.hover.take().is_some();
        if self.held.is_empty() && !hovered {
            return None;
        }
        self.held.clear();
        Some(self.pointer_event(frame?, PointerKind::Leave))
    }

    /// A wheel message can arrive before the window's first motion or after a leave.
    pub fn wheel_in(
        &mut self,
        window: WindowId,
        origin: (u32, u32),
        scroll: Scroll,
        cell: (f32, f32),
        frame: Option<&FrameSnap>,
        event_position: impl FnOnce() -> Option<(f32, f32)>,
    ) -> Option<InputEvent> {
        let (x, y) = match self.window_pointer {
            Some((id, pos)) if id == window => pos,
            _ => event_position()?,
        };
        self.pointer = (x - origin.0 as f32, y - origin.1 as f32);
        self.wheel(scroll, cell, frame)
    }

    pub fn wheel(
        &mut self,
        scroll: Scroll,
        cell: (f32, f32),
        frame: Option<&FrameSnap>,
    ) -> Option<InputEvent> {
        let frame = frame?;
        let hit = hit_test(frame, self.pointer.0, self.pointer.1);
        let view = hit.and_then(|hit| hit.view);
        // Positive winit deltas point toward the start of the buffer.
        let (cols, rows) = match scroll {
            Scroll::Lines(x, y) => (-x, -y),
            Scroll::Pixels(x, y) => {
                let cell = view.and_then(|id| scaled_cell(frame, id)).unwrap_or(cell);
                touchpad_cells(-x, -y, cell)
            }
        };
        if cols == 0.0 && rows == 0.0 {
            return None;
        }
        Some(InputEvent::Wheel {
            seq: self.next_seq(),
            frame: frame.id,
            view,
            target: hit.map(|hit| hit.target).unwrap_or_default(),
            buffer: hit.and_then(|hit| hit.buffer),
            rows,
            cols,
            discrete: matches!(scroll, Scroll::Lines(..)),
            mods: keys::modifiers(self.modifiers.state()),
        })
    }

    /// Send the leave before the focus change. Releases may go to another window.
    pub fn focus_lost(&mut self, frame: Option<&FrameSnap>) -> Option<InputEvent> {
        if self.held.is_empty() {
            return None;
        }
        self.held.clear();
        Some(self.pointer_event(frame?, PointerKind::Leave))
    }

    pub fn focus(&mut self, frame: FrameId, focused: bool) -> InputEvent {
        if !focused {
            // A release that happens outside the window never arrives.
            self.held.clear();
        }
        InputEvent::Focus { frame, focused }
    }

    fn pointer_event(&mut self, frame: &FrameSnap, kind: PointerKind) -> InputEvent {
        let hit = hit_test(frame, self.pointer.0, self.pointer.1);
        self.event_with(frame, kind, hit)
    }

    fn event_with(&mut self, frame: &FrameSnap, kind: PointerKind, hit: Option<Hit>) -> InputEvent {
        InputEvent::Pointer {
            seq: self.next_seq(),
            frame: frame.id,
            kind,
            hit,
            pos: self.pointer,
            mods: keys::modifiers(self.modifiers.state()),
        }
    }
}

/// Touchpad deltas use this window's physical pixels. Shared metrics use the first window's scale.
pub(crate) fn cell_at(metrics: &MetricsTable, scale: f64) -> (f32, f32) {
    let k = if metrics.scale > 0.0 {
        scale as f32 / metrics.scale
    } else {
        1.0
    };
    (metrics.advance() * k, f32::from(metrics.cell_h) * k)
}

fn scaled_cell(frame: &FrameSnap, id: ViewId) -> Option<(f32, f32)> {
    let geom = &frame.views.iter().find(|v| v.id == id)?.geom;
    geom.text_scale?;
    Some((geom.grid().px(), f32::from(geom.cell_h)))
}

pub(crate) fn button(button: winit::event::MouseButton) -> Option<MouseButton> {
    use winit::event::MouseButton as Winit;
    Some(match button {
        Winit::Left => MouseButton::Left,
        Winit::Middle => MouseButton::Middle,
        Winit::Right => MouseButton::Right,
        Winit::Back => MouseButton::Back,
        Winit::Forward => MouseButton::Forward,
        Winit::Other(_) => return None,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ned_display::HitTarget;

    use super::*;
    use crate::test_support::{frame, frame_id, view};

    fn press(input: &mut InputState, spec: &str, interrupt: &InterruptState) -> Option<InputEvent> {
        let keys = ned_display::parse_keys("C-g").expect("one key");
        input.key(KeyInput::spec(spec)[0].clone(), interrupt, keys.keys())
    }

    #[test]
    fn c_g_fires_the_interrupt_only_while_the_core_is_busy() {
        let interrupt = InterruptState::default();
        let mut input = InputState::new(KeyboardOpts::default());
        let Some(InputEvent::Key { interrupt: idle, .. }) = press(&mut input, "C-g", &interrupt) else {
            panic!("C-g is sent");
        };
        assert_eq!(idle, None, "an idle core handles the bound command");
        let quit = interrupt.quit.get();
        let busy = interrupt.busy();
        let Some(InputEvent::Key { interrupt: fired, .. }) = press(&mut input, "C-g", &interrupt) else {
            panic!("C-g is sent");
        };
        assert_eq!(fired, Some(1));
        assert!(
            interrupt.fired() && interrupt.quit.get() > quit,
            "the quit generation moved"
        );
        let Some(InputEvent::Key { interrupt: other, .. }) = press(&mut input, "C-t", &interrupt) else {
            panic!("C-t is sent");
        };
        assert_eq!(other, None, "only configured keys interrupt");
        let Some(InputEvent::Key { interrupt: plain, .. }) = press(&mut input, "C-f", &interrupt) else {
            panic!("C-f is sent");
        };
        assert_eq!(plain, None);
        drop(busy);
    }

    #[test]
    fn a_stationary_wheel_uses_the_new_balanced_padding_of_its_own_window() {
        let scene = ned_render::Scene::parse(
            r##"{ "cols": 80, "rows": 8, "clear": "#181818", "styles": [{ "fg": "#ffffff" }],
                 "views": [{ "rect": [0, 0, 80, 5], "fringes": false,
                             "terminal": { "fg": "#ffffff", "bg": "#232323" } }] }"##,
        )
        .expect("terminal");
        let mut frame = scene.frame(&MetricsTable::fixed(8, 20, 15), &scene.styles());
        frame.window.padding = (4, 0);
        frame.window.balance = true;
        let mut input = InputState::new(KeyboardOpts::default());
        let id = WindowId::from(1_u64);
        assert_eq!(frame.origin(1.0).0, 4);
        input.moved_in(id, (85.0, 10.0), frame.origin(1.0), Some(&frame));
        let mut turn = |window, frame: &FrameSnap| {
            input.wheel_in(
                window,
                frame.origin(1.0),
                Scroll::Lines(0.0, 1.0),
                (8.0, 20.0),
                Some(frame),
                || None,
            )
        };
        assert!(matches!(
            turn(id, &frame),
            Some(InputEvent::Wheel {
                target: HitTarget::Cell { col: 10, .. },
                ..
            })
        ));
        frame.size_px.0 += 6;
        assert_eq!(frame.origin(1.0).0, 7);
        assert!(matches!(
            turn(id, &frame),
            Some(InputEvent::Wheel {
                target: HitTarget::Cell { col: 9, .. },
                ..
            })
        ));
        assert_eq!(turn(WindowId::from(2_u64), &frame), None);
    }

    #[test]
    fn touchpad_rows_over_scaled_text_are_its_rows() {
        let mut scaled = view(1);
        scaled.geom.cell_w = 16;
        scaled.geom.cell_h = 40;
        scaled.geom.text_scale = Some(200);
        let frame = frame(frame_id(1), vec![Arc::new(scaled)]);
        let mut input = InputState::new(KeyboardOpts::default());
        input.moved(10.0, 10.0, Some(&frame));
        let Some(InputEvent::Wheel { rows, .. }) =
            input.wheel(Scroll::Pixels(0.0, -40.0), (8.0, 20.0), Some(&frame))
        else {
            panic!("a pixel scroll is sent");
        };
        assert_eq!(rows, 4.0, "160 px of text are four rows of 40 px");
        let Some(InputEvent::Wheel { rows, .. }) =
            input.wheel(Scroll::Lines(0.0, -3.0), (8.0, 20.0), Some(&frame))
        else {
            panic!("a wheel event is sent");
        };
        assert_eq!(rows, 3.0, "a wheel's notches stay lines");
    }

    #[test]
    fn losing_focus_forgets_held_buttons() {
        let frame = frame(frame_id(1), Vec::new());
        let mut input = InputState::new(KeyboardOpts::default());
        input.press(MouseButton::Right, Instant::now(), Some(&frame));
        assert_eq!(
            input.focus(frame.id, false),
            InputEvent::Focus {
                frame: frame.id,
                focused: false
            }
        );
        assert_eq!(
            input.release(MouseButton::Right, Some(&frame)),
            None,
            "the release outside the window never came; nothing is held"
        );
    }
}
