// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Windows shares the default input context between windows on a thread. ned keeps the user's mode
//! separately for each window and keyboard layout across changes in IME permission.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Mode {
    pub open: bool,
    /// IMM gets and sets the conversion and sentence flags together. Some IMEs only report open status.
    pub conversion: Option<(u32, u32)>,
}

pub(super) trait Imm {
    fn associated(&self) -> bool;
    fn set_associated(&self, associated: bool);
    /// Identify the layout by its full HKL, since different layouts can share a language.
    fn read(&self) -> Option<(usize, Mode)>;
    fn set_open(&self, open: bool) -> bool;
    fn set_conversion(&self, conversion: u32, sentence: u32) -> bool;
}

impl Mode {
    fn changed_from(self, other: Mode) -> bool {
        self.open != other.open || self.conversion.zip(other.conversion).is_some_and(|(a, b)| a != b)
    }

    fn restore(self, imm: &impl Imm, current: Mode) -> bool {
        let change_open = current.open != self.open;
        if change_open && !imm.set_open(self.open) {
            return false;
        }
        // Opening the IME can itself change the conversion mode.
        if let Some((conversion, sentence)) = self.conversion
            && (change_open || current.conversion != self.conversion)
        {
            return imm.set_conversion(conversion, sentence);
        }
        true
    }
}

struct Saved {
    mode: Mode,
    /// Retry across missing contexts until restored or the user changes mode.
    pending: bool,
}

#[derive(Clone, Copy, Default)]
enum State {
    #[default]
    Forbidden,
    /// Until the layout and focus settle, notifications can describe a reset or come from our setters.
    Switching,
    /// The context was missing, or a write failed and left this layout and mode in effect.
    Waiting(Option<(usize, Mode)>),
    Active(usize),
}

#[derive(Default)]
pub(super) struct Modes {
    state: Cell<State>,
    saved: RefCell<HashMap<usize, Saved>>,
}

impl Modes {
    pub fn set_allowed(&self, imm: &impl Imm, allowed: bool, set_winit: impl FnOnce()) {
        if !allowed {
            self.remember(imm);
        }
        self.state.set(State::Forbidden);
        set_winit();
        if allowed {
            if !imm.associated() {
                imm.set_associated(true);
            }
            self.state.set(State::Switching);
        }
        self.resume(imm);
    }

    pub fn remember(&self, imm: &impl Imm) {
        let (active, observed) = match self.state.get() {
            State::Forbidden | State::Switching => return,
            State::Waiting(None) => (None, None),
            State::Waiting(Some((layout, mode))) => (Some(layout), Some(mode)),
            State::Active(layout) => (Some(layout), None),
        };
        let Some((layout, mut mode)) = imm.read() else {
            return;
        };
        if active.is_some_and(|active| active != layout) {
            return;
        }
        let mut saved = self.saved.borrow_mut();
        if let Some(last) = saved.get(&layout) {
            if last.pending && observed.is_none_or(|previous| !mode.changed_from(previous)) {
                // A missing reading tells us nothing about a change in the user's choice.
                mode.conversion = mode.conversion.or_else(|| observed.and_then(|m| m.conversion));
                self.state.set(State::Waiting(Some((layout, mode))));
                return;
            }
            mode.conversion = mode.conversion.or(last.mode.conversion);
        }
        saved.insert(layout, Saved { mode, pending: false });
        self.state.set(State::Active(layout));
    }

    pub fn pause(&self) {
        if !matches!(self.state.get(), State::Forbidden) {
            self.state.set(State::Switching);
        }
    }

    pub fn resume(&self, imm: &impl Imm) {
        match self.state.get() {
            State::Forbidden => {
                // winit gates composition events, but IACE_CHILDREN can leave this HWND attached.
                if imm.associated() {
                    imm.set_associated(false);
                }
                return;
            }
            State::Active(_) => return,
            State::Switching | State::Waiting(_) => {}
        }
        self.state.set(State::Switching);
        let Some((layout, current)) = imm.read() else {
            self.state.set(State::Waiting(None));
            return;
        };
        // First visit takes the system's choice. Release the borrow before calling back into IMM.
        let mode = self.saved.borrow().get(&layout).map_or(current, |last| last.mode);
        let pending = !mode.restore(imm, current);
        self.saved.borrow_mut().insert(layout, Saved { mode, pending });
        self.state.set(if pending {
            // A successful open followed by a rejected conversion can leave a third mode.
            State::Waiting(imm.read().filter(|(id, _)| *id == layout))
        } else {
            State::Active(layout)
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const JP: usize = 0x0411_0411;
    const US: usize = 0x0409_0409;
    const DIRECT: Mode = Mode {
        open: false,
        conversion: Some((0, 0)),
    };
    const HIRAGANA: Mode = Mode {
        open: true,
        conversion: Some((0x19, 1)),
    };
    const KATAKANA: Mode = Mode {
        open: true,
        conversion: Some((0x1b, 2)),
    };

    #[derive(Default)]
    struct Fake {
        context: Cell<Option<(usize, Mode)>>,
        detached: Cell<Option<(usize, Mode)>>,
        writes: Cell<usize>,
        reject_conversion: Cell<bool>,
    }

    impl Imm for Fake {
        fn associated(&self) -> bool {
            self.context.get().is_some()
        }

        fn set_associated(&self, associated: bool) {
            assert_ne!(self.associated(), associated);
            if associated {
                self.context.set(self.detached.take());
            } else {
                self.detached.set(self.context.take());
            }
        }

        fn read(&self) -> Option<(usize, Mode)> {
            self.context.get()
        }

        fn set_open(&self, open: bool) -> bool {
            let (layout, _) = self.read().unwrap();
            self.context.set(Some((layout, Mode { open, ..DIRECT })));
            self.writes.set(self.writes.get() + 1);
            true
        }

        fn set_conversion(&self, conversion: u32, sentence: u32) -> bool {
            if self.reject_conversion.get() {
                return false;
            }
            let (layout, mut mode) = self.read().unwrap();
            mode.conversion = Some((conversion, sentence));
            self.context.set(Some((layout, mode)));
            self.writes.set(self.writes.get() + 1);
            true
        }
    }

    impl Fake {
        fn select(&self, modes: &Modes, layout: usize, mode: Mode) {
            modes.pause();
            self.context.set(Some((layout, mode)));
            // A notification during selection reports the new default before restoration.
            modes.remember(self);
            modes.resume(self);
        }
    }

    #[test]
    fn detach_saves_before_winit_and_attach_restores_after_it() {
        let modes = Modes::default();
        let imm = Fake::default();
        modes.set_allowed(&imm, true, || imm.context.set(Some((JP, HIRAGANA))));
        imm.context.set(Some((JP, KATAKANA)));
        modes.set_allowed(&imm, false, || {
            imm.context.set(Some((JP, DIRECT)));
            modes.remember(&imm);
            imm.context.set(None);
        });
        imm.select(&modes, US, DIRECT);
        imm.select(&modes, JP, HIRAGANA);
        assert_eq!(
            imm.read(),
            None,
            "a layout change cannot reopen a forbidden window"
        );
        assert_eq!(imm.writes.get(), 0, "no IME while normal");
        modes.set_allowed(&imm, true, || imm.context.set(Some((JP, HIRAGANA))));
        assert_eq!(imm.read(), Some((JP, KATAKANA)));
        assert_eq!(imm.writes.get(), 1, "only conversion and sentence changed");
    }

    #[test]
    fn notifications_from_an_incoming_layout_do_not_replace_its_saved_mode() {
        let modes = Modes::default();
        let imm = Fake::default();
        modes.set_allowed(&imm, true, || imm.context.set(Some((JP, HIRAGANA))));
        imm.select(&modes, US, DIRECT);
        // The layout already changed when notified, before WM_INPUTLANGCHANGE.
        imm.context.set(Some((JP, DIRECT)));
        modes.remember(&imm);
        modes.pause();
        modes.resume(&imm);
        assert_eq!(imm.read(), Some((JP, HIRAGANA)));
        imm.context.set(Some((JP, KATAKANA)));
        modes.resume(&imm);
        assert_eq!(
            imm.read(),
            Some((JP, KATAKANA)),
            "a second queued resume does nothing"
        );
    }

    #[test]
    fn a_partial_restore_survives_a_missing_context_until_the_next_activation() {
        let modes = Modes::default();
        let imm = Fake::default();
        modes.set_allowed(&imm, true, || imm.context.set(Some((JP, KATAKANA))));
        imm.reject_conversion.set(true);
        imm.select(&modes, JP, DIRECT);
        assert_eq!(imm.writes.get(), 1, "only open succeeded");
        imm.context.set(None);
        modes.resume(&imm);
        imm.context.set(Some((JP, HIRAGANA)));
        modes.remember(&imm);
        imm.reject_conversion.set(false);
        modes.resume(&imm);
        assert_eq!(imm.read(), Some((JP, KATAKANA)));
        assert_eq!(imm.writes.get(), 2, "only conversion needed retrying");
    }
}
