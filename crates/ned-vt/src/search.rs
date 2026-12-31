// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Incremental libghostty search. Convert viewport matches to screen positions under
//! the same lock as the feed that found them. A terminal change invalidates the snapshots.
//! Running a few bounded ticks under the same lock saves a separate lock for the search.

#![expect(unsafe_code, reason = "libghostty-vt search; every block states its SAFETY")]

use std::ffi::c_void;
use std::ptr;

use ned_vt_sys as ffi;

use crate::backend::{ScreenPoint, VtError};
use crate::ghostty::{self, check, grid_ref};
use crate::scrollback::SearchStatus;
use crate::terminal::VtTerminal;

#[derive(Debug)]
pub(crate) struct Search {
    raw: ffi::GhosttySearch,
    matches: Vec<ffi::GhosttySelection>,
    page_rows: Vec<(*mut c_void, Option<u32>)>,
}

impl Drop for Search {
    fn drop(&mut self) {
        // SAFETY: the handle is ours; its terminal owns this value, so the drop is serialized with the
        // terminal's other uses (or follows the terminal's own free, which detaches it).
        unsafe { ffi::ghostty_search_free(self.raw) };
    }
}

impl Search {
    fn step(&mut self, ticks: u32) -> Result<SearchStatus, VtError> {
        // SAFETY: the terminal's owner holds its lock (`&mut VtTerminal`), which serializes the feed.
        check(unsafe { ffi::ghostty_search_feed(self.raw) })?;
        let mut status = ffi::GhosttySearchStatus_GHOSTTY_SEARCH_STATUS_COMPLETE;
        if ticks == 0 {
            // SAFETY: STATUS writes a GhosttySearchStatus into the supplied slot.
            check(unsafe {
                ffi::ghostty_search_get(
                    self.raw,
                    ffi::GhosttySearchData_GHOSTTY_SEARCH_DATA_STATUS,
                    (&raw mut status).cast(),
                )
            })?;
        }
        for _ in 0..ticks {
            // SAFETY: ticks read only the search's own copies; `status` is the out slot.
            check(unsafe { ffi::ghostty_search_tick(self.raw, &raw mut status) })?;
            if status != ffi::GhosttySearchStatus_GHOSTTY_SEARCH_STATUS_RUNNING {
                break;
            }
        }
        Ok(match status {
            ffi::GhosttySearchStatus_GHOSTTY_SEARCH_STATUS_RUNNING => SearchStatus::Running,
            ffi::GhosttySearchStatus_GHOSTTY_SEARCH_STATUS_FEED_REQUIRED => SearchStatus::FeedRequired,
            _ => SearchStatus::Complete,
        })
    }

    fn viewport_matches(
        &mut self,
        terminal: ffi::GhosttyTerminal,
        out: &mut Vec<(ScreenPoint, ScreenPoint)>,
    ) -> Result<(), VtError> {
        let data = ffi::GhosttySearchData_GHOSTTY_SEARCH_DATA_VIEWPORT_MATCHES;
        let mut query = ffi::GhosttySelectionBuffer {
            ptr: ptr::null_mut(),
            cap: 0,
            len: 0,
        };
        // SAFETY: a null buffer of capacity 0 asks for the count, written to `len`.
        let code = unsafe { ffi::ghostty_search_get(self.raw, data, (&raw mut query).cast()) };
        if code != ffi::GhosttyResult_GHOSTTY_OUT_OF_SPACE {
            check(code)?;
        }
        let empty = ghostty::selection(grid_ref(), grid_ref());
        self.matches.clear();
        self.matches.resize(query.len, empty);
        let mut buffer = ffi::GhosttySelectionBuffer {
            ptr: self.matches.as_mut_ptr(),
            cap: self.matches.len(),
            len: 0,
        };
        // SAFETY: the buffer holds `cap` selections; libghostty writes at most that many.
        check(unsafe { ffi::ghostty_search_get(self.raw, data, (&raw mut buffer).cast()) })?;
        self.matches.truncate(buffer.len);
        self.page_rows.clear();
        for index in 0..self.matches.len() {
            let found = self.matches[index];
            let start = self.screen_point(terminal, &found.start);
            let end = self.screen_point(terminal, &found.end);
            out.extend(start.zip(end));
        }
        Ok(())
    }

    /// Conversion walks the page list, so cache the first row of each storage page.
    fn screen_point(
        &mut self,
        terminal: ffi::GhosttyTerminal,
        at: &ffi::GhosttyGridRef,
    ) -> Option<ScreenPoint> {
        let first_row = match self.page_rows.iter().find(|(page, _)| *page == at.node) {
            Some(&(_, first_row)) => first_row,
            None => {
                let first_row = point_of(terminal, at).and_then(|p| p.row.checked_sub(u32::from(at.y)));
                self.page_rows.push((at.node, first_row));
                first_row
            }
        };
        Some(ScreenPoint {
            row: first_row? + u32::from(at.y),
            col: at.x,
        })
    }
}

fn point_of(terminal: ffi::GhosttyTerminal, at: &ffi::GhosttyGridRef) -> Option<ScreenPoint> {
    let mut out = ffi::GhosttyPointCoordinate::default();
    // SAFETY: the reference is a snapshot of the last feed, which the caller's lock hold keeps valid.
    let code = unsafe {
        ffi::ghostty_terminal_point_from_grid_ref(
            terminal,
            at,
            ffi::GhosttyPointTag_GHOSTTY_POINT_TAG_SCREEN,
            &raw mut out,
        )
    };
    check(code).ok().map(|()| ScreenPoint {
        row: out.y,
        col: out.x,
    })
}

impl VtTerminal {
    pub(crate) fn set_search(&mut self, needle: &str) -> Result<(), VtError> {
        if needle.is_empty() {
            *self.search_slot() = None;
            return Ok(());
        }
        if self.search_slot().is_none() {
            let mut raw = ptr::null_mut();
            // SAFETY: the terminal is live; `raw` is the out slot of a fresh search bound to it.
            check(unsafe { ffi::ghostty_search_new(ptr::null(), &raw mut raw, self.raw()) })?;
            *self.search_slot() = Some(Search {
                raw,
                matches: Vec::new(),
                page_rows: Vec::new(),
            });
        }
        let value = ffi::GhosttyString {
            ptr: needle.as_ptr(),
            len: needle.len(),
        };
        let search = self
            .search_slot()
            .as_ref()
            .map(|s| s.raw)
            .ok_or(VtError::NoValue)?;
        // SAFETY: `&mut self` serializes the call with the terminal's other uses; the needle is copied.
        check(unsafe {
            ffi::ghostty_search_set(
                search,
                ffi::GhosttySearchOption_GHOSTTY_SEARCH_OPT_NEEDLE,
                (&raw const value).cast(),
            )
        })
    }

    pub(crate) fn step_search(
        &mut self,
        ticks: u32,
        viewport: &mut Vec<(ScreenPoint, ScreenPoint)>,
    ) -> Result<SearchStatus, VtError> {
        let terminal = self.raw();
        let Some(search) = self.search_slot().as_mut() else {
            return Ok(SearchStatus::Complete);
        };
        let status = search.step(ticks)?;
        search.viewport_matches(terminal, viewport)?;
        Ok(status)
    }

    pub(crate) fn search_matches(&self) -> usize {
        let Some(search) = self.search_ref() else {
            return 0;
        };
        let mut total = 0usize;
        // SAFETY: reading search data never touches the terminal; `total` is the size_t out slot.
        let code = unsafe {
            ffi::ghostty_search_get(
                search.raw,
                ffi::GhosttySearchData_GHOSTTY_SEARCH_DATA_TOTAL_MATCHES,
                (&raw mut total).cast(),
            )
        };
        check(code).map_or(0, |()| total)
    }
}
