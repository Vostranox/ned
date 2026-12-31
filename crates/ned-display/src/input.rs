// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The same key events feed the keymaps and terminal encoders.
//! The core processes input before services and timers. A foreground invocation
//! holds input at the gate unless its pending menu takes it.

use std::fmt;
use std::sync::Arc;

use tokio::sync::mpsc;

use ned_base::{BufferId, FrameId, InputSeq, ViewId};

use crate::hit::{Hit, HitTarget};
use crate::keys::Key;
use crate::msg::UiMsg;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NamedKey {
    /// Return or numpad Enter.
    Enter,
    Tab,
    Backspace,
    Escape,
    Space,
    Delete,
    Insert,
    Home,
    End,
    PageUp,
    PageDown,
    ArrowUp,
    ArrowDown,
    ArrowLeft,
    ArrowRight,
    F(u8),
    Shift,
    Control,
    Alt,
    Super,
    CapsLock,
    NumLock,
    ScrollLock,
    PrintScreen,
    Pause,
    ContextMenu,
    Other,
}

impl NamedKey {
    pub fn is_modifier(self) -> bool {
        matches!(
            self,
            NamedKey::Shift
                | NamedKey::Control
                | NamedKey::Alt
                | NamedKey::Super
                | NamedKey::CapsLock
                | NamedKey::NumLock
                | NamedKey::ScrollLock
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Logical {
    /// A character key, after Shift and AltGr (Ctrl not applied).
    Char(Box<str>),
    Named(NamedKey),
    /// A dead key, with its combining character if known.
    Dead(Option<char>),
    Unidentified,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Location {
    #[default]
    Standard,
    Left,
    Right,
    Numpad,
}

bitflags::bitflags! {
    /// Modifiers. Left and right are not distinguished (unknown on Wayland).
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct Mods: u8 {
        const SHIFT = 1;
        const CTRL = 1 << 1;
        /// Alt is Meta (`M-`) in key bindings.
        const ALT = 1 << 2;
        /// Command on macOS (`s-` in key bindings).
        const SUPER = 1 << 3;
    }
}

impl Mods {
    /// Control+Alt passes this check even when `chord_of` treats it as AltGr.
    pub fn has_command(self) -> bool {
        self.intersects(Mods::CTRL | Mods::ALT | Mods::SUPER)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct KeyInput {
    /// The physical key as its W3C `code` name ("KeyA", "NumpadEnter", "Unidentified").
    pub code: Box<str>,
    pub logical: Logical,
    /// The text the key produces (`Some("x")` even for C-x on Wayland; `None` on release).
    pub text: Option<Box<str>>,
    /// The text with every modifier applied (xkb's Control transform: C-x → `"\u{18}"`).
    pub text_all_mods: Option<Box<str>>,
    pub unmodified: Logical,
    pub location: Location,
    pub mods: Mods,
    pub pressed: bool,
    pub repeat: bool,
    /// The original press's input number, shared by its repeats. Zero before routing or without a press.
    pub press: InputSeq,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum KeyOrText {
    Chord(Key),
    /// Unmodified Space counts as text.
    /// For a single character, try its binding before the printable slot.
    Text(Box<str>),
}

impl KeyOrText {
    /// The UI checks for an interrupt before dispatching the press.
    pub fn interrupts(&self, keys: &[Key]) -> bool {
        self.key().is_some_and(|key| keys.contains(&key))
    }

    pub fn key(&self) -> Option<Key> {
        match self {
            KeyOrText::Chord(key) => Some(*key),
            KeyOrText::Text(text) => {
                let mut chars = text.chars();
                match (chars.next(), chars.next()) {
                    (Some(c), None) => Some(Key::char(c)),
                    _ => None,
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum InputOrigin {
    #[default]
    Interactive,
    /// Replayed (keyboard macros, `repeat`, `ned.input.feed`): never expires the input gate.
    Replay,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TextSource {
    Ime,
    Paste,
    Drop,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MouseButton {
    Left,
    Middle,
    Right,
    Back,
    Forward,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PointerKind {
    Press { button: MouseButton, clicks: u8 },
    Release { button: MouseButton },
    Move,
    Leave,
}

#[derive(Clone, Debug, PartialEq)]
pub enum InputEvent {
    Key {
        seq: InputSeq,
        key: KeyInput,
        chord: KeyOrText,
        /// The interrupt's sequence number if the UI fired one for this press (`on_quit_key`).
        interrupt: Option<u64>,
        /// The UI already sent the key to the focused terminal. The core clears the echo.
        bypassed: bool,
        origin: InputOrigin,
    },
    /// Queue after the press and any repeats, using the original press's sequence number.
    KeyUp {
        press: InputSeq,
    },
    Text {
        seq: InputSeq,
        text: Box<str>,
        source: TextSource,
    },
    /// Empty text clears composition. In terminals the UI draws it at the program's cursor.
    Preedit {
        seq: InputSeq,
        text: Box<str>,
        /// The preedit's cursor as a byte range.
        cursor: Option<(u32, u32)>,
    },
    /// Hit-test against the frame the user saw.
    Pointer {
        seq: InputSeq,
        frame: FrameId,
        kind: PointerKind,
        hit: Option<Hit>,
        /// The position in frame pixels.
        pos: (f32, f32),
        mods: Mods,
    },
    Wheel {
        seq: InputSeq,
        frame: FrameId,
        view: Option<ViewId>,
        /// The target on the shown frame, including the grid position for terminal mouse reports.
        target: HitTarget,
        /// Ignore the scroll if the view has switched buffers since this frame.
        buffer: Option<BufferId>,
        /// Rows to scroll (positive: towards the end).
        rows: f32,
        cols: f32,
        /// `rows` and `cols` count wheel notches when true, touchpad movement in cells otherwise.
        discrete: bool,
        mods: Mods,
    },
    Focus {
        frame: FrameId,
        focused: bool,
    },
}

impl InputEvent {
    /// The event's sequence number (key releases and focus changes have none).
    pub fn seq(&self) -> Option<InputSeq> {
        match self {
            InputEvent::Key { seq, .. }
            | InputEvent::Text { seq, .. }
            | InputEvent::Preedit { seq, .. }
            | InputEvent::Pointer { seq, .. }
            | InputEvent::Wheel { seq, .. } => Some(*seq),
            InputEvent::KeyUp { .. } | InputEvent::Focus { .. } => None,
        }
    }
}

/// Pixels of text movement per pixel of touchpad travel before applying `mouse.touchpad_scroll_factor`.
pub const TOUCHPAD_TRAVEL: f32 = 4.0;

/// Positive deltas move right and towards the end, following Wayland axis values.
pub fn touchpad_cells(x: f64, y: f64, cell: (f32, f32)) -> (f32, f32) {
    let cells = |px: f64, size: f32| px as f32 * TOUCHPAD_TRAVEL / size.max(1.0);
    (cells(x, cell.0), cells(y, cell.1))
}

pub fn input_lane() -> (InputSender, InputLane) {
    let (tx, rx) = mpsc::unbounded_channel();
    (InputSender { tx, tap: None }, InputLane { rx })
}

/// Runs on the sending thread just before enqueueing, even if the lane has closed.
/// Key latency probes start timing here so they include time in the queue.
pub type InputTap = Arc<dyn Fn(&UiMsg) + Send + Sync>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the input lane is closed")]
pub struct InputClosed;

#[derive(Clone)]
pub struct InputSender {
    tx: mpsc::UnboundedSender<UiMsg>,
    tap: Option<InputTap>,
}

impl fmt::Debug for InputSender {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InputSender")
            .field("closed", &self.is_closed())
            .field("tapped", &self.tap.is_some())
            .finish()
    }
}

impl InputSender {
    pub fn send(&self, m: UiMsg) {
        if let Some(tap) = &self.tap {
            tap(&m);
        }
        // A closed lane means the core thread ended; the rescue path, not the sender, handles that.
        let _ = self.tx.send(m);
    }

    pub fn try_send(&self, m: UiMsg) -> Result<(), InputClosed> {
        if let Some(tap) = &self.tap {
            tap(&m);
        }
        self.tx.send(m).map_err(|_| InputClosed)
    }

    pub fn tapped(mut self, tap: InputTap) -> InputSender {
        self.tap = Some(tap);
        self
    }

    pub fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }

    /// The core's handle to its own lane must not keep its input loop alive.
    pub fn downgrade(&self) -> WeakInputSender {
        WeakInputSender {
            tx: self.tx.downgrade(),
            tap: self.tap.clone(),
        }
    }
}

#[derive(Clone)]
pub struct WeakInputSender {
    tx: mpsc::WeakUnboundedSender<UiMsg>,
    tap: Option<InputTap>,
}

impl fmt::Debug for WeakInputSender {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WeakInputSender")
            .field("tapped", &self.tap.is_some())
            .finish_non_exhaustive()
    }
}

impl WeakInputSender {
    pub fn upgrade(&self) -> Option<InputSender> {
        Some(InputSender {
            tx: self.tx.upgrade()?,
            tap: self.tap.clone(),
        })
    }
}

#[derive(Debug)]
pub struct InputLane {
    rx: mpsc::UnboundedReceiver<UiMsg>,
}

impl InputLane {
    pub async fn recv(&mut self) -> Option<UiMsg> {
        self.rx.recv().await
    }

    pub fn try_recv(&mut self) -> Option<UiMsg> {
        self.rx.try_recv().ok()
    }

    pub fn is_empty(&self) -> bool {
        self.rx.is_empty()
    }

    pub fn len(&self) -> usize {
        self.rx.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::msg::{LifecycleEvent, QuitSource};

    #[test]
    fn a_weak_sender_never_keeps_the_lane_open() {
        let (sender, mut lane) = input_lane();
        let weak = sender.downgrade();
        weak.upgrade()
            .expect("the lane is open")
            .send(UiMsg::Lifecycle(LifecycleEvent::QuitRequested {
                source: QuitSource::Ended,
            }));
        drop(sender);
        assert!(weak.upgrade().is_none(), "the last sender is gone");
        assert!(matches!(
            lane.try_recv(),
            Some(UiMsg::Lifecycle(LifecycleEvent::QuitRequested {
                source: QuitSource::Ended,
            }))
        ));
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("a runtime");
        assert!(rt.block_on(lane.recv()).is_none(), "the lane closed");
    }
}
