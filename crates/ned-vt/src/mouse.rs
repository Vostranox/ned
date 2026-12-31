// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use crate::keys::VtMods;
use crate::modes::VtInputModes;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum MouseAction {
    /// A button went down (wheel turns are presses of the wheel buttons).
    #[default]
    Press,
    Release,
    Motion,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MouseButton {
    Left,
    Middle,
    Right,
    WheelUp,
    WheelDown,
    WheelLeft,
    WheelRight,
    Back,
    Forward,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct VtMouse {
    pub action: MouseAction,
    /// The button, `None` for motion without one.
    pub button: Option<MouseButton>,
    pub mods: VtMods,
    /// The pointer's x in pixels from the grid's left edge (negative or beyond the grid during a drag
    /// out of it; a value that is not finite reads as 0).
    pub x: f32,
    /// The pointer's y in pixels from the grid's top edge (as `x`).
    pub y: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WheelRoute {
    Report,
    CursorKeys,
    Scrollback,
}

/// Follow herdr's `wheel_routing` priority for mouse reports, cursor keys and scrollback.
pub fn wheel_route(modes: &VtInputModes) -> WheelRoute {
    if modes.mouse_reporting() {
        WheelRoute::Report
    } else if modes.alt_screen && modes.alternate_scroll {
        WheelRoute::CursorKeys
    } else {
        WheelRoute::Scrollback
    }
}

/// `less -X` needs page keys on the primary screen. It sets cursor-key mode,
/// while zsh's line editor also sets bracketed paste.
pub fn page_keys_scroll(modes: &VtInputModes) -> bool {
    !modes.alt_screen && !modes.mouse_reporting() && (!modes.app_cursor || modes.bracketed_paste)
}

#[cfg(feature = "ghostty")]
pub use encoder::MouseEncoder;

#[cfg(feature = "ghostty")]
mod encoder {
    #![expect(
        unsafe_code,
        reason = "libghostty-vt mouse encoder; every block states its SAFETY"
    )]

    use std::ptr;

    use ned_vt_sys as ffi;

    use super::{MouseAction, MouseButton, VtMouse};
    use crate::backend::{MouseEncoding, TermSize, VtError};
    use crate::ghostty::{append_with, check, ghostty_mods};
    use crate::modes::{MouseFormat, MouseTracking, VtInputModes};

    /// Mode 1002 needs the held buttons across events. Only SGR pixel mode reports
    /// motion within the same cell.
    #[derive(Debug)]
    pub struct MouseEncoder {
        encoder: ffi::GhosttyMouseEncoder,
        event: ffi::GhosttyMouseEvent,
        held: u16,
        applied: Option<(MouseTracking, MouseFormat, TermSize)>,
    }

    // SAFETY: the handles belong to this value alone and libghostty has no thread affinity.
    unsafe impl Send for MouseEncoder {}

    impl Drop for MouseEncoder {
        fn drop(&mut self) {
            // SAFETY: both handles are ours and freed once.
            unsafe {
                ffi::ghostty_mouse_event_free(self.event);
                ffi::ghostty_mouse_encoder_free(self.encoder);
            }
        }
    }

    impl MouseEncoding for MouseEncoder {
        fn new() -> Result<Self, VtError> {
            let mut encoder = ptr::null_mut();
            let mut event = ptr::null_mut();
            // SAFETY: out pointers to fresh handles; a null allocator selects libghostty's default.
            check(unsafe { ffi::ghostty_mouse_encoder_new(ptr::null(), &raw mut encoder) })?;
            // SAFETY: as above.
            if let Err(e) = check(unsafe { ffi::ghostty_mouse_event_new(ptr::null(), &raw mut event) }) {
                // SAFETY: the encoder was created above and is not used again.
                unsafe { ffi::ghostty_mouse_encoder_free(encoder) };
                return Err(e);
            }
            let dedupe = true;
            // SAFETY: the option takes a bool, read during the call.
            unsafe {
                ffi::ghostty_mouse_encoder_setopt(
                    encoder,
                    ffi::GhosttyMouseEncoderOption_GHOSTTY_MOUSE_ENCODER_OPT_TRACK_LAST_CELL,
                    (&raw const dedupe).cast(),
                );
            }
            Ok(Self {
                encoder,
                event,
                held: 0,
                applied: None,
            })
        }

        fn release_button(&mut self, button: MouseButton) {
            self.track_buttons(&VtMouse {
                button: Some(button),
                action: MouseAction::Release,
                ..VtMouse::default()
            });
        }

        fn encode(
            &mut self,
            modes: &VtInputModes,
            size: TermSize,
            event: &VtMouse,
            out: &mut Vec<u8>,
        ) -> Result<bool, VtError> {
            self.track_buttons(event);
            if !modes.mouse_reporting() {
                return Ok(false);
            }
            self.apply(modes, size);
            self.describe(event, size);
            let (encoder, raw_event) = (self.encoder, self.event);
            let written = append_with(out, 32, |buf, len, written| {
                // SAFETY: live handles; libghostty writes at most `len` bytes to `buf`.
                unsafe { ffi::ghostty_mouse_encoder_encode(encoder, raw_event, buf.cast(), len, written) }
            })?;
            Ok(written > 0)
        }
    }

    impl MouseEncoder {
        /// Wheel presses have no matching release, so counting them would leave a button held.
        fn track_buttons(&mut self, event: &VtMouse) {
            let Some(bit) = event
                .button
                .filter(|b| !is_wheel(*b))
                .map(|b| 1u16 << button_index(b))
            else {
                return;
            };
            match event.action {
                MouseAction::Press => self.held |= bit,
                MouseAction::Release => self.held &= !bit,
                MouseAction::Motion => {}
            }
            let any = self.held != 0;
            // SAFETY: the option takes a bool, read during the call.
            unsafe {
                ffi::ghostty_mouse_encoder_setopt(
                    self.encoder,
                    ffi::GhosttyMouseEncoderOption_GHOSTTY_MOUSE_ENCODER_OPT_ANY_BUTTON_PRESSED,
                    (&raw const any).cast(),
                );
            }
        }

        fn apply(&mut self, modes: &VtInputModes, size: TermSize) {
            let wanted = (modes.mouse, modes.mouse_format, size);
            if self.applied == Some(wanted) {
                return;
            }
            let tracking = match modes.mouse {
                MouseTracking::Off => ffi::GhosttyMouseTrackingMode_GHOSTTY_MOUSE_TRACKING_NONE,
                MouseTracking::X10 => ffi::GhosttyMouseTrackingMode_GHOSTTY_MOUSE_TRACKING_X10,
                MouseTracking::Normal => ffi::GhosttyMouseTrackingMode_GHOSTTY_MOUSE_TRACKING_NORMAL,
                MouseTracking::Button => ffi::GhosttyMouseTrackingMode_GHOSTTY_MOUSE_TRACKING_BUTTON,
                MouseTracking::Any => ffi::GhosttyMouseTrackingMode_GHOSTTY_MOUSE_TRACKING_ANY,
            };
            let format = match modes.mouse_format {
                MouseFormat::X10 => ffi::GhosttyMouseFormat_GHOSTTY_MOUSE_FORMAT_X10,
                MouseFormat::Utf8 => ffi::GhosttyMouseFormat_GHOSTTY_MOUSE_FORMAT_UTF8,
                MouseFormat::Sgr => ffi::GhosttyMouseFormat_GHOSTTY_MOUSE_FORMAT_SGR,
                MouseFormat::Urxvt => ffi::GhosttyMouseFormat_GHOSTTY_MOUSE_FORMAT_URXVT,
                MouseFormat::SgrPixels => ffi::GhosttyMouseFormat_GHOSTTY_MOUSE_FORMAT_SGR_PIXELS,
            };
            let geometry = encoder_size(size);
            // SAFETY: each option gets a pointer to a value of its documented type, read during the call.
            unsafe {
                use ffi::{
                    GhosttyMouseEncoderOption_GHOSTTY_MOUSE_ENCODER_OPT_EVENT as EVENT,
                    GhosttyMouseEncoderOption_GHOSTTY_MOUSE_ENCODER_OPT_FORMAT as FORMAT,
                    GhosttyMouseEncoderOption_GHOSTTY_MOUSE_ENCODER_OPT_SIZE as SIZE,
                };
                ffi::ghostty_mouse_encoder_setopt(self.encoder, EVENT, (&raw const tracking).cast());
                ffi::ghostty_mouse_encoder_setopt(self.encoder, FORMAT, (&raw const format).cast());
                ffi::ghostty_mouse_encoder_setopt(self.encoder, SIZE, (&raw const geometry).cast());
            }
            self.applied = Some(wanted);
        }

        fn describe(&mut self, event: &VtMouse, size: TermSize) {
            let action = match event.action {
                MouseAction::Press => ffi::GhosttyMouseAction_GHOSTTY_MOUSE_ACTION_PRESS,
                MouseAction::Release => ffi::GhosttyMouseAction_GHOSTTY_MOUSE_ACTION_RELEASE,
                MouseAction::Motion => ffi::GhosttyMouseAction_GHOSTTY_MOUSE_ACTION_MOTION,
            };
            let position = ffi::GhosttyMousePosition {
                x: convertible(event.x, size.cell_width),
                y: convertible(event.y, size.cell_height),
            };
            // Motion reports carry the button held (a drag), which winit's motion events do not name.
            let button = event.button.or_else(|| self.first_held());
            // SAFETY: the event is live and every value is passed by value.
            unsafe {
                ffi::ghostty_mouse_event_set_action(self.event, action);
                match button {
                    Some(button) => ffi::ghostty_mouse_event_set_button(self.event, ghostty_button(button)),
                    None => ffi::ghostty_mouse_event_clear_button(self.event),
                }
                ffi::ghostty_mouse_event_set_mods(self.event, ghostty_mods(event.mods));
                ffi::ghostty_mouse_event_set_position(self.event, position);
            }
        }
    }

    impl MouseEncoder {
        fn first_held(&self) -> Option<MouseButton> {
            HELD_ORDER
                .into_iter()
                .find(|b| self.held & (1 << button_index(*b)) != 0)
        }
    }

    /// Zig safety checks are off. Keep dimensions nonzero and grid pixels within `u32`.
    fn encoder_size(size: TermSize) -> ffi::GhosttyMouseEncoderSize {
        let (cell_width, cell_height) = (cell_pixels(size.cell_width), cell_pixels(size.cell_height));
        ffi::GhosttyMouseEncoderSize {
            size: std::mem::size_of::<ffi::GhosttyMouseEncoderSize>(),
            screen_width: u32::from(size.cols.max(1)) * cell_width,
            screen_height: u32::from(size.rows.max(1)) * cell_height,
            cell_width,
            cell_height,
            ..ffi::GhosttyMouseEncoderSize::default()
        }
    }

    fn cell_pixels(pixels: u32) -> u32 {
        pixels.clamp(1, u32::from(u16::MAX))
    }

    /// libghostty converts cells to `u16` and SGR pixels to `i32`.
    /// Preserve drag direction even outside the grid.
    fn convertible(offset: f32, cell: u32) -> f32 {
        const PIXEL_LIMIT: f32 = 1.0e9;
        if !offset.is_finite() {
            return 0.0;
        }
        let limit = (f32::from(u16::MAX) * cell_pixels(cell) as f32).min(PIXEL_LIMIT);
        offset.clamp(-limit, limit)
    }

    /// The buttons a drag can hold, in the order a report prefers them.
    const HELD_ORDER: [MouseButton; 5] = [
        MouseButton::Left,
        MouseButton::Middle,
        MouseButton::Right,
        MouseButton::Back,
        MouseButton::Forward,
    ];

    fn is_wheel(button: MouseButton) -> bool {
        matches!(
            button,
            MouseButton::WheelUp | MouseButton::WheelDown | MouseButton::WheelLeft | MouseButton::WheelRight
        )
    }

    fn button_index(button: MouseButton) -> u16 {
        match button {
            MouseButton::Left => 0,
            MouseButton::Middle => 1,
            MouseButton::Right => 2,
            MouseButton::Back => 3,
            MouseButton::Forward => 4,
            MouseButton::WheelUp
            | MouseButton::WheelDown
            | MouseButton::WheelLeft
            | MouseButton::WheelRight => 5,
        }
    }

    /// libghostty uses X11 button numbers, with 4–7 reserved for the wheel.
    fn ghostty_button(button: MouseButton) -> ffi::GhosttyMouseButton {
        match button {
            MouseButton::Left => ffi::GhosttyMouseButton_GHOSTTY_MOUSE_BUTTON_LEFT,
            MouseButton::Middle => ffi::GhosttyMouseButton_GHOSTTY_MOUSE_BUTTON_MIDDLE,
            MouseButton::Right => ffi::GhosttyMouseButton_GHOSTTY_MOUSE_BUTTON_RIGHT,
            MouseButton::WheelUp => ffi::GhosttyMouseButton_GHOSTTY_MOUSE_BUTTON_FOUR,
            MouseButton::WheelDown => ffi::GhosttyMouseButton_GHOSTTY_MOUSE_BUTTON_FIVE,
            MouseButton::WheelLeft => ffi::GhosttyMouseButton_GHOSTTY_MOUSE_BUTTON_SIX,
            MouseButton::WheelRight => ffi::GhosttyMouseButton_GHOSTTY_MOUSE_BUTTON_SEVEN,
            MouseButton::Back => ffi::GhosttyMouseButton_GHOSTTY_MOUSE_BUTTON_EIGHT,
            MouseButton::Forward => ffi::GhosttyMouseButton_GHOSTTY_MOUSE_BUTTON_NINE,
        }
    }
}
