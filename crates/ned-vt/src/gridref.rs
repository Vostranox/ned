// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Tracked cells survive reflow and scrolling. Their handles live in libghostty's page
//! list, so resolve IDs under the owning terminal's lock.

use slotmap::{SlotMap, new_key_type};

use crate::backend::ScreenPoint;

new_key_type! {
    /// A cell a terminal tracks ([`TerminalBackend::track`](crate::backend::TerminalBackend::track)).
    /// An id is never reused after [`untrack`](crate::backend::TerminalBackend::untrack).
    pub struct GridRefId;
}

#[derive(Debug)]
pub(crate) struct GridRefs<T> {
    refs: SlotMap<GridRefId, T>,
}

impl<T> Default for GridRefs<T> {
    fn default() -> Self {
        Self {
            refs: SlotMap::with_key(),
        }
    }
}

impl<T> GridRefs<T> {
    pub(crate) fn insert(&mut self, handle: T) -> GridRefId {
        self.refs.insert(handle)
    }

    pub(crate) fn get(&self, id: GridRefId) -> Option<&T> {
        self.refs.get(id)
    }

    pub(crate) fn iter_mut(&mut self) -> impl Iterator<Item = (GridRefId, &mut T)> {
        self.refs.iter_mut()
    }

    #[cfg(feature = "ghostty")]
    pub(crate) fn set(&mut self, id: GridRefId, handle: T) {
        if let Some(held) = self.refs.get_mut(id) {
            *held = handle;
        }
    }

    pub(crate) fn remove(&mut self, id: GridRefId) -> Option<T> {
        self.refs.remove(id)
    }
}

pub(crate) type FixedRef = ScreenPoint;

#[cfg(feature = "ghostty")]
pub(crate) use tracked::Tracked;

#[cfg(feature = "ghostty")]
mod tracked {
    #![expect(
        unsafe_code,
        reason = "libghostty-vt tracked grid references; every block states its SAFETY"
    )]

    use ned_vt_sys as ffi;

    use crate::backend::{Screen, ScreenPoint, VtError};
    use crate::ghostty::{check, ghostty_screen, grid_ref, screen};

    #[derive(Debug)]
    pub(crate) struct Tracked(ffi::GhosttyTrackedGridRef);

    // SAFETY: the handle is only used under the lock of the terminal that owns it.
    unsafe impl Send for Tracked {}

    impl Tracked {
        /// # Safety
        ///
        /// `terminal` is live and not used concurrently.
        pub(crate) unsafe fn new(terminal: ffi::GhosttyTerminal, at: ScreenPoint) -> Result<Self, VtError> {
            let mut raw = std::ptr::null_mut();
            // SAFETY: the caller serializes this with the terminal's other uses; `raw` is the out slot.
            check(unsafe { ffi::ghostty_terminal_grid_ref_track(terminal, screen(at), &raw mut raw) })?;
            Ok(Self(raw))
        }

        /// Tracks `at` on screen `on` of `terminal`, whichever is active.
        ///
        /// # Safety
        ///
        /// `terminal` is live and not used concurrently.
        pub(crate) unsafe fn on(
            terminal: ffi::GhosttyTerminal,
            on: Screen,
            at: ScreenPoint,
        ) -> Result<Self, VtError> {
            let mut raw = std::ptr::null_mut();
            // SAFETY: the caller serializes this with the terminal's other uses; `raw` is the out slot.
            check(unsafe {
                ffi::ghostty_terminal_grid_ref_track_on(
                    terminal,
                    ghostty_screen(on),
                    screen(at),
                    &raw mut raw,
                )
            })?;
            Ok(Self(raw))
        }

        /// Where the cell is now in the screen coordinates of `terminal`'s active screen; `None` when
        /// it was discarded or belongs to the other screen.
        ///
        /// # Safety
        ///
        /// `terminal` is the live terminal that created the reference, not used concurrently.
        pub(crate) unsafe fn point(&self, terminal: ffi::GhosttyTerminal) -> Option<ScreenPoint> {
            let mut snapshot = grid_ref();
            // SAFETY: the handle is live; the caller serializes this with the terminal's other uses.
            check(unsafe { ffi::ghostty_tracked_grid_ref_snapshot(self.0, &raw mut snapshot) }).ok()?;
            let mut at = ffi::GhosttyPointCoordinate::default();
            // SAFETY: the snapshot is fresh, and the conversion walks the active screen's pages only, so
            // a reference into the other screen's pages has no point.
            let code = unsafe {
                ffi::ghostty_terminal_point_from_grid_ref(
                    terminal,
                    &raw const snapshot,
                    ffi::GhosttyPointTag_GHOSTTY_POINT_TAG_SCREEN,
                    &raw mut at,
                )
            };
            check(code).ok().map(|()| ScreenPoint { row: at.y, col: at.x })
        }

        /// # Safety
        ///
        /// The owning terminal is not used concurrently.
        pub(crate) unsafe fn point_on_own_screen(&self) -> Option<ScreenPoint> {
            let mut at = ffi::GhosttyPointCoordinate::default();
            // SAFETY: the handle is live; the caller serializes this with the terminal's other uses.
            let code = unsafe {
                ffi::ghostty_tracked_grid_ref_point(
                    self.0,
                    ffi::GhosttyPointTag_GHOSTTY_POINT_TAG_SCREEN,
                    &raw mut at,
                )
            };
            check(code).ok().map(|()| ScreenPoint { row: at.y, col: at.x })
        }
    }

    impl Drop for Tracked {
        fn drop(&mut self) {
            // SAFETY: the handle is ours; references are dropped by their terminal, under its lock or
            // after the terminal itself was freed, which the C API allows.
            unsafe { ffi::ghostty_tracked_grid_ref_free(self.0) };
        }
    }
}
