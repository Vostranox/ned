// SPDX-License-Identifier: Apache-2.0
// Copyright (c) the herdr contributors (https://github.com/herdrdev/herdr), commit dec3156a6f795450d1b1b634f0a0d5cefd056ee3.
// Modifications Copyright (C) 2026 Vostranox: herdr's Terminal as ned's TerminalBackend, with its effects recorded, XTVERSION and colour-scheme changes reported, OSC 133 marks found and tracked, page-wise formatter reads and row facts, tracked grid references, compression activity and modes read for lock-free publication.

//! libghostty terminal. Set grapheme clustering as a mode default so it survives RIS.

#![expect(unsafe_code, reason = "libghostty-vt terminal; every block states its SAFETY")]

use std::cell::Cell;
use std::ffi::c_void;
use std::marker::PhantomData;
use std::ops::Range;
use std::ptr::{self, NonNull};

use ned_vt_sys as ffi;

use crate::backend::{
    ColorScheme, Rgb, Screen, ScreenPoint, Scroll, Scrollbar, TERM, TermColors, TermConfig, TermSize,
    TerminalBackend, VtError,
};
use crate::effects::{
    CallbackState, Effects, OutputScanner, PromptKind, PromptMark, Repaint, ScannedMark, install,
};
use crate::ghostty::{
    self, append_with, borrowed, check, get, ghostty_rgb, ghostty_scheme, grid_ref, point, screen, set_option,
};
use crate::gridref::{GridRefId, GridRefs, Tracked};
use crate::keys::KeyEncoder;
use crate::modes::{KittyFlags, MouseFormat, MouseTracking, VtInputModes};
use crate::mouse::MouseEncoder;
use crate::reflow_map::{Extent, ReflowMap, ReflowRun};
use crate::render_state::VtRenderState;
use crate::scrollback::{Compression, CompressionActivity, PromptRow, RowFacts, SearchStatus, page_end};
use crate::search::Search;
use crate::{focus, paste};

mod dec {
    pub const CURSOR_KEYS: u16 = 1;
    pub const X10_MOUSE: u16 = 9;
    pub const KEYPAD_KEYS: u16 = 66;
    pub const BACKARROW: u16 = 67;
    pub const NORMAL_MOUSE: u16 = 1000;
    pub const BUTTON_MOUSE: u16 = 1002;
    pub const ANY_MOUSE: u16 = 1003;
    pub const FOCUS_EVENTS: u16 = 1004;
    pub const UTF8_MOUSE: u16 = 1005;
    pub const SGR_MOUSE: u16 = 1006;
    pub const ALTERNATE_SCROLL: u16 = 1007;
    pub const URXVT_MOUSE: u16 = 1015;
    pub const SGR_PIXELS_MOUSE: u16 = 1016;
    pub const KEYPAD_NUMLOCK: u16 = 1035;
    pub const ALT_ESC_PREFIX: u16 = 1036;
    pub const BRACKETED_PASTE: u16 = 2004;
    pub const SYNC_OUTPUT: u16 = 2026;
    pub const GRAPHEME_CLUSTER: u16 = 2027;
    pub const COLOR_SCHEME_REPORT: u16 = 2031;
}

struct Datum<T>(ffi::GhosttyTerminalData, PhantomData<fn() -> T>);

struct Opt<T>(ffi::GhosttyTerminalOption, PhantomData<fn(T)>);

/// Each type must match `terminal.h` for the safe accessors to be sound.
mod typed {
    use std::marker::PhantomData;

    use ned_vt_sys as ffi;

    use super::{Datum, Opt};

    pub(super) const TOTAL_ROWS: Datum<usize> = Datum(
        ffi::GhosttyTerminalData_GHOSTTY_TERMINAL_DATA_TOTAL_ROWS,
        PhantomData,
    );
    pub(super) const KITTY_FLAGS: Datum<u8> = Datum(
        ffi::GhosttyTerminalData_GHOSTTY_TERMINAL_DATA_KITTY_KEYBOARD_FLAGS,
        PhantomData,
    );
    pub(super) const MODIFY_OTHER_KEYS: Datum<bool> = Datum(
        ffi::GhosttyTerminalData_GHOSTTY_TERMINAL_DATA_MODIFY_OTHER_KEYS,
        PhantomData,
    );
    pub(super) const ACTIVE_SCREEN: Datum<ffi::GhosttyTerminalScreen> = Datum(
        ffi::GhosttyTerminalData_GHOSTTY_TERMINAL_DATA_ACTIVE_SCREEN,
        PhantomData,
    );
    pub(super) const CURSOR_AT_PROMPT: Datum<bool> = Datum(
        ffi::GhosttyTerminalData_GHOSTTY_TERMINAL_DATA_CURSOR_AT_PROMPT,
        PhantomData,
    );
    pub(super) const PWD: Datum<ffi::GhosttyString> =
        Datum(ffi::GhosttyTerminalData_GHOSTTY_TERMINAL_DATA_PWD, PhantomData);
    pub(super) const TITLE: Datum<ffi::GhosttyString> =
        Datum(ffi::GhosttyTerminalData_GHOSTTY_TERMINAL_DATA_TITLE, PhantomData);
    pub(super) const VT_GROUND: Datum<bool> = Datum(
        ffi::GhosttyTerminalData_GHOSTTY_TERMINAL_DATA_VT_GROUND,
        PhantomData,
    );
    pub(super) const CURSOR_X: Datum<u16> = Datum(
        ffi::GhosttyTerminalData_GHOSTTY_TERMINAL_DATA_CURSOR_X,
        PhantomData,
    );
    pub(super) const CURSOR_Y: Datum<u16> = Datum(
        ffi::GhosttyTerminalData_GHOSTTY_TERMINAL_DATA_CURSOR_Y,
        PhantomData,
    );
    pub(super) const SCROLLBAR: Datum<ffi::GhosttyTerminalScrollbar> = Datum(
        ffi::GhosttyTerminalData_GHOSTTY_TERMINAL_DATA_SCROLLBAR,
        PhantomData,
    );

    pub(super) const TERMINFO_NAME: Opt<ffi::GhosttyString> = Opt(
        ffi::GhosttyTerminalOption_GHOSTTY_TERMINAL_OPT_TERMINFO_NAME,
        PhantomData,
    );
    pub(super) const SCROLLBACK_MAX_BYTES: Opt<usize> = Opt(
        ffi::GhosttyTerminalOption_GHOSTTY_TERMINAL_OPT_SCROLLBACK_MAX_BYTES,
        PhantomData,
    );
    pub(super) const MODE_DEFAULT: Opt<ffi::GhosttyTerminalModeConfig> = Opt(
        ffi::GhosttyTerminalOption_GHOSTTY_TERMINAL_OPT_MODE_DEFAULT,
        PhantomData,
    );
    pub(super) const KITTY_IMAGE_STORAGE_LIMIT: Opt<u64> = Opt(
        ffi::GhosttyTerminalOption_GHOSTTY_TERMINAL_OPT_KITTY_IMAGE_STORAGE_LIMIT,
        PhantomData,
    );
    pub(super) const GLYPH_PROTOCOL: Opt<bool> = Opt(
        ffi::GhosttyTerminalOption_GHOSTTY_TERMINAL_OPT_GLYPH_PROTOCOL,
        PhantomData,
    );
    pub(super) const COLOR_FOREGROUND: Opt<ffi::GhosttyColorRgb> = Opt(
        ffi::GhosttyTerminalOption_GHOSTTY_TERMINAL_OPT_COLOR_FOREGROUND,
        PhantomData,
    );
    pub(super) const COLOR_BACKGROUND: Opt<ffi::GhosttyColorRgb> = Opt(
        ffi::GhosttyTerminalOption_GHOSTTY_TERMINAL_OPT_COLOR_BACKGROUND,
        PhantomData,
    );
    pub(super) const COLOR_CURSOR: Opt<ffi::GhosttyColorRgb> = Opt(
        ffi::GhosttyTerminalOption_GHOSTTY_TERMINAL_OPT_COLOR_CURSOR,
        PhantomData,
    );
    pub(super) const COLOR_PALETTE: Opt<[ffi::GhosttyColorRgb; 256]> = Opt(
        ffi::GhosttyTerminalOption_GHOSTTY_TERMINAL_OPT_COLOR_PALETTE,
        PhantomData,
    );
}

mod commands;

#[derive(Debug)]
pub struct VtTerminal {
    raw: ffi::GhosttyTerminal,
    /// The terminal owns this state (from `Box::leak`) and accesses it between libghostty calls.
    /// During a call, only the callbacks access it through userdata.
    state: NonNull<CallbackState>,
    size: TermSize,
    scanner: OutputScanner,
    commands: commands::History,
    /// Command numbers survive resets that discard the history.
    command_number: u64,
    marks: Vec<ScannedMark>,
    feed_marks: Vec<(PromptKind, u64, MarkAt)>,
    /// `None` for a cell that a mapped resize removed.
    refs: GridRefs<Option<Tracked>>,
    search: Option<Search>,
    updates: Cell<u64>,
    reads: Cell<u64>,
}

#[derive(Debug)]
enum MarkAt {
    /// Nothing followed the mark in the feed.
    Final(ScreenPoint),
    /// More output followed, which may prune the rows above it.
    Tracked(Tracked),
    /// On the alternate screen, or not trackable.
    Unknown,
}

// SAFETY: the terminal, its callback state and its tracked references are used by one thread at a time
// (the terminal's fair mutex); libghostty has no thread affinity.
unsafe impl Send for VtTerminal {}

impl Drop for VtTerminal {
    fn drop(&mut self) {
        // SAFETY: the handle is ours; tracked references and the search may be freed after it (the fields
        // drop next).
        unsafe { ffi::ghostty_terminal_free(self.raw) };
        // SAFETY: `state` came from `Box::leak` and no callback can run any more.
        drop(unsafe { Box::from_raw(self.state.as_ptr()) });
    }
}

impl VtTerminal {
    pub(crate) fn raw(&self) -> ffi::GhosttyTerminal {
        self.raw
    }

    pub(crate) fn search_slot(&mut self) -> &mut Option<Search> {
        &mut self.search
    }

    pub(crate) fn search_ref(&self) -> Option<&Search> {
        self.search.as_ref()
    }

    /// Counts a render-state update, returning the count before it.
    pub(crate) fn count_update(&self) -> u64 {
        let before = self.updates.get();
        self.updates.set(before.wrapping_add(1));
        before
    }

    /// Records a read that may restore compressed pages, so the pacer compresses them again.
    fn note_read(&self) {
        self.reads.set(self.reads.get().wrapping_add(1));
    }

    fn state(&mut self) -> &mut CallbackState {
        // SAFETY: no libghostty call is running (`&mut self`), so no callback holds the state.
        unsafe { self.state.as_mut() }
    }

    fn write(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        // SAFETY: the handle is live; callbacks reach the state through userdata during the call.
        unsafe { ffi::ghostty_terminal_vt_write(self.raw, bytes.as_ptr(), bytes.len()) };
    }

    fn datum<T: Default>(&self, datum: Datum<T>) -> Result<T, VtError> {
        // SAFETY: the handle is live; `Datum<T>` pairs the datum with its documented output type.
        unsafe { get(self.raw, datum.0) }
    }

    fn mode(&self, mode: u16) -> bool {
        let mut config = ffi::GhosttyTerminalModeConfig { mode, value: false };
        // SAFETY: the datum takes the mode in and writes the value back.
        let code = unsafe {
            ffi::ghostty_terminal_get(
                self.raw,
                ffi::GhosttyTerminalData_GHOSTTY_TERMINAL_DATA_MODE,
                (&raw mut config).cast(),
            )
        };
        check(code).is_ok() && config.value
    }

    fn option<T>(&mut self, option: Opt<T>, value: Option<&T>) -> Result<(), VtError> {
        let value = value.map_or(ptr::null(), |v| (v as *const T).cast());
        // SAFETY: the handle is live; `Opt<T>` pairs the option with its documented input type, and a
        // null value is the documented way to clear the options this binding clears.
        unsafe { set_option(self.raw, option.0, value) }
    }

    fn configure(&mut self, config: &TermConfig) -> Result<(), VtError> {
        let terminfo = ffi::GhosttyString {
            ptr: TERM.as_ptr(),
            len: TERM.len(),
        };
        self.option(typed::TERMINFO_NAME, Some(&terminfo))?;
        self.set_scrollback_bytes(config.scrollback_bytes)?;
        let graphemes = ffi::GhosttyTerminalModeConfig {
            mode: dec::GRAPHEME_CLUSTER,
            value: true,
        };
        self.option(typed::MODE_DEFAULT, Some(&graphemes))?;
        self.option(typed::KITTY_IMAGE_STORAGE_LIMIT, Some(&0))?;
        self.option(typed::GLYPH_PROTOCOL, Some(&false))?;
        // SAFETY: the state lives as long as the terminal and is reached only by its callbacks while
        // libghostty runs.
        unsafe { install(self.raw, self.state) }?;
        self.set_colors(&config.colors)
    }

    /// A screen point as libghostty's grid reference (valid until the terminal changes).
    fn grid_ref_at(&self, at: ScreenPoint) -> Result<ffi::GhosttyGridRef, VtError> {
        let mut found = grid_ref();
        // SAFETY: the handle is live; `found` is the sized out struct.
        check(unsafe { ffi::ghostty_terminal_grid_ref(self.raw, screen(at), &raw mut found) })?;
        Ok(found)
    }

    fn screen_point_of(&self, at: &ffi::GhosttyGridRef) -> Result<ScreenPoint, VtError> {
        let mut out = ffi::GhosttyPointCoordinate::default();
        // SAFETY: the reference was taken from this terminal since its last change.
        check(unsafe {
            ffi::ghostty_terminal_point_from_grid_ref(
                self.raw,
                at,
                ffi::GhosttyPointTag_GHOSTTY_POINT_TAG_SCREEN,
                &raw mut out,
            )
        })?;
        Ok(ScreenPoint {
            row: out.y,
            col: out.x,
        })
    }

    fn total_rows(&self) -> u32 {
        let rows: usize = self.datum(typed::TOTAL_ROWS).unwrap_or_default();
        u32::try_from(rows).unwrap_or(u32::MAX)
    }

    fn extent(&self) -> Extent {
        Extent {
            rows: self.total_rows(),
            cols: self.size.cols,
        }
    }

    fn page_rows(&self, rows: Range<u32>) -> Option<Range<u32>> {
        let end = page_end(&rows, self.total_rows());
        (rows.start < end).then_some(rows.start..end)
    }

    /// Stop at the first storage page boundary so one lock hold restores at most one page.
    fn page_run(&self, rows: Range<u32>) -> Result<(Range<u32>, ffi::GhosttyGridRef), VtError> {
        let at = |row| self.grid_ref_at(ScreenPoint { row, col: 0 });
        let first = at(rows.start)?;
        if at(rows.end - 1)?.node == first.node {
            return Ok((rows, first));
        }
        // A page's rows are consecutive: bisect for the first row on the next one.
        let (mut on, mut past) = (rows.start, rows.end - 1);
        while past - on > 1 {
            let mid = on + (past - on) / 2;
            if at(mid)?.node == first.node {
                on = mid;
            } else {
                past = mid;
            }
        }
        Ok((rows.start..past, first))
    }

    /// Return the exclusive end row, line count and whether the only line continues.
    /// Count an initial continuation. Defer a partial last line unless it is the only line.
    fn whole_lines(
        &self,
        first: &ffi::GhosttyGridRef,
        rows: Range<u32>,
    ) -> Result<(u32, u32, bool), VtError> {
        let mut starts = 0;
        let mut last_start = rows.start;
        let mut wrapped = false;
        for offset in 0..rows.end - rows.start {
            let facts = facts_of(&row_below(first, offset)?, self.size.cols)?;
            if offset == 0 || !facts.wrap_continuation {
                starts += 1;
                last_start = rows.start + offset;
            }
            wrapped = facts.soft_wrapped;
        }
        Ok(if !wrapped {
            (rows.end, starts, false)
        } else if last_start > rows.start {
            (last_start, starts - 1, false)
        } else {
            (rows.end, 1, true)
        })
    }

    fn apply_size(&mut self, size: TermSize, effects: &mut Effects) -> Result<(), VtError> {
        // SAFETY: the handle is live; sizes are plain values.
        self.apply_size_with(size, effects, |raw| unsafe {
            ffi::ghostty_terminal_resize(raw, size.cols, size.rows, size.cell_width, size.cell_height)
        })
    }

    fn apply_size_with(
        &mut self,
        size: TermSize,
        effects: &mut Effects,
        call: impl FnOnce(ffi::GhosttyTerminal) -> ffi::GhosttyResult,
    ) -> Result<(), VtError> {
        // The size callback uses this for queries and the initial report when mode 2048 is enabled.
        // During the resize libghostty builds the report directly from the new size.
        self.state().size = size;
        let code = call(self.raw);
        effects.append(&mut self.state().effects);
        match check(code) {
            Ok(()) => {
                self.size = size;
                Ok(())
            }
            Err(e) => {
                let kept = self.size;
                self.state().size = kept;
                Err(e)
            }
        }
    }

    /// Stops tracking the cells of both screens, and returns where each is. Their ids stay taken.
    fn release_cells(&mut self) -> Vec<(GridRefId, Screen, ScreenPoint)> {
        let (raw, active) = (self.raw, self.screen());
        self.refs
            .iter_mut()
            .filter_map(|(id, held)| {
                let cell = held.as_ref()?;
                // SAFETY: the reference belongs to this terminal, which `&mut self` serializes.
                let (at, shown) = unsafe { (cell.point_on_own_screen()?, cell.point(raw).is_some()) };
                *held = None;
                let screen = if shown { active } else { active.other() };
                Some((id, screen, at))
            })
            .collect()
    }

    /// If tracking fails after resize, the ID stays allocated but no longer resolves.
    fn track_cells(&mut self, cells: impl Iterator<Item = (GridRefId, Screen, Option<ScreenPoint>)>) {
        for (id, screen, at) in cells {
            // SAFETY: the handle is live and `&mut self` serializes the call.
            let tracked = at.and_then(|at| unsafe { Tracked::on(self.raw, screen, at) }.ok());
            self.refs.set(id, tracked);
        }
    }

    fn mark_at(&mut self, followed: bool) -> MarkAt {
        if self.screen() == Screen::Alternate {
            return MarkAt::Unknown;
        }
        let at = self.cursor();
        if !followed {
            return MarkAt::Final(at);
        }
        // SAFETY: the handle is live and `&mut self` serializes the call.
        match unsafe { Tracked::new(self.raw, at) } {
            Ok(tracked) => MarkAt::Tracked(tracked),
            Err(_) => MarkAt::Unknown,
        }
    }

    fn report_marks(&mut self) {
        let mut marks = std::mem::take(&mut self.feed_marks);
        for (kind, command, at) in marks.drain(..) {
            let at = match at {
                MarkAt::Final(at) => Some(at),
                // SAFETY: the reference belongs to this terminal, which `&mut self` serializes.
                MarkAt::Tracked(tracked) => unsafe { tracked.point_on_own_screen() },
                MarkAt::Unknown => None,
            };
            self.state()
                .effects
                .prompts
                .push(PromptMark { kind, command, at });
        }
        self.feed_marks = marks;
    }

    fn format(
        &self,
        selection: &ffi::GhosttySelection,
        unwrap: bool,
        trim: bool,
        out: &mut String,
    ) -> Result<(), VtError> {
        let options = ffi::GhosttyFormatterTerminalOptions {
            size: size_of::<ffi::GhosttyFormatterTerminalOptions>(),
            emit: ffi::GhosttyFormatterFormat_GHOSTTY_FORMATTER_FORMAT_PLAIN,
            unwrap,
            trim,
            extra: ffi::GhosttyFormatterTerminalExtra {
                size: size_of::<ffi::GhosttyFormatterTerminalExtra>(),
                screen: ffi::GhosttyFormatterScreenExtra {
                    size: size_of::<ffi::GhosttyFormatterScreenExtra>(),
                    ..ffi::GhosttyFormatterScreenExtra::default()
                },
                ..ffi::GhosttyFormatterTerminalExtra::default()
            },
            selection,
        };
        let mut formatter = ptr::null_mut();
        // SAFETY: the terminal outlives the formatter, which is freed below; `selection` lives meanwhile.
        check(unsafe {
            ffi::ghostty_formatter_terminal_new(ptr::null(), &raw mut formatter, self.raw, options)
        })?;
        let start = out.len();
        // SAFETY: the bytes appended are checked to be UTF-8 below, before `out` is used as a string.
        let bytes = unsafe { out.as_mut_vec() };
        let writer = ffi::GhosttyWriter {
            write: Some(append_to_vec),
            userdata: (&raw mut *bytes).cast(),
        };
        // SAFETY: the formatter is live; the writer appends to `bytes`, which outlives the call.
        let code = unsafe { ffi::ghostty_formatter_format(formatter, writer) };
        // SAFETY: the formatter is ours and freed once.
        unsafe { ffi::ghostty_formatter_free(formatter) };
        if std::str::from_utf8(&bytes[start..]).is_err() {
            let fixed = String::from_utf8_lossy(&bytes[start..]).into_owned();
            bytes.truncate(start);
            bytes.extend_from_slice(fixed.as_bytes());
        }
        check(code)
    }
}

unsafe extern "C" fn push_run(userdata: *mut c_void, row: u32, col: u16, to_row: u32, to_col: u16) {
    // SAFETY: `userdata` is the vector `resize_mapped` passed, alive and unaliased for the call.
    if let Some(runs) = unsafe { userdata.cast::<Vec<ReflowRun>>().as_mut() } {
        runs.push(ReflowRun {
            row,
            col,
            to: ScreenPoint {
                row: to_row,
                col: to_col,
            },
        });
    }
}

unsafe extern "C" fn append_to_vec(userdata: *mut c_void, data: *const u8, len: usize) -> bool {
    // SAFETY: `userdata` is the vector `format` passed, alive and unaliased for the call.
    let Some(out) = (unsafe { userdata.cast::<Vec<u8>>().as_mut() }) else {
        return false;
    };
    // SAFETY: libghostty passes `len` readable bytes for the call.
    match unsafe { borrowed(data, len) } {
        Some(bytes) => {
            out.extend_from_slice(bytes);
            true
        }
        None => false,
    }
}

impl TerminalBackend for VtTerminal {
    type Render = VtRenderState;
    type Keys = KeyEncoder;
    type Mouse = MouseEncoder;

    const NAME: &'static str = "libghostty-vt";

    fn new(config: &TermConfig) -> Result<Self, VtError> {
        let size = config.size;
        let mut raw = ptr::null_mut();
        // SAFETY: `raw` is the out slot; a null allocator selects libghostty's default.
        check(unsafe { ffi::ghostty_terminal_new(ptr::null(), &raw mut raw, size.cols, size.rows) })?;
        let state = Box::new(CallbackState {
            effects: Effects::default(),
            size,
            color_scheme: config.color_scheme,
            xtversion: config.xtversion.clone(),
        });
        // Built before the options so that a failure frees the terminal and the state.
        let mut terminal = Self {
            raw,
            state: NonNull::from(Box::leak(state)),
            size,
            scanner: OutputScanner::default(),
            commands: commands::History::default(),
            command_number: 0,
            marks: Vec::new(),
            feed_marks: Vec::new(),
            refs: GridRefs::default(),
            search: None,
            updates: Cell::new(0),
            reads: Cell::new(0),
        };
        terminal.configure(config)?;
        // libghostty starts without the cell's pixel size.
        terminal.apply_size(size, &mut Effects::default())?;
        Ok(terminal)
    }

    fn feed(&mut self, bytes: &[u8], effects: &mut Effects) -> crate::RedrawHint {
        let mut marks = std::mem::take(&mut self.marks);
        self.scanner.scan(bytes, &mut marks);
        let mut start = 0;
        for mark in marks.drain(..) {
            self.write(&bytes[start..mark.end]);
            start = mark.end;
            if self.secondary_mark(&mark) {
                continue;
            }
            self.shell_mark(mark.kind, mark.command, mark.bash);
            let at = self.mark_at(start < bytes.len());
            self.feed_marks.push((mark.kind, self.command_number, at));
        }
        self.marks = marks;
        self.write(&bytes[start..]);
        self.report_marks();
        effects.append(&mut self.state().effects);
        let last = if self.scanner.check_utf8 && self.datum(typed::VT_GROUND) == Ok(true) {
            Repaint::Drawn
        } else {
            self.scanner.repaint
        };
        let repaint = match last {
            Repaint::Unchanged => None,
            Repaint::Drawn => Some(false),
            Repaint::Always => Some(true),
            Repaint::AtLeftMargin => Some(self.datum(typed::CURSOR_X) == Ok(0)),
            Repaint::AtHome => {
                Some(self.datum(typed::CURSOR_X) == Ok(0) && self.datum(typed::CURSOR_Y) == Ok(0))
            }
        };
        crate::RedrawHint {
            repaint,
            sync_begin: self.scanner.sync_begin,
        }
    }

    fn resize(&mut self, size: TermSize, effects: &mut Effects) -> Result<(), VtError> {
        if size == self.size {
            return Ok(());
        }
        let open = self.update_open();
        self.apply_size(size, effects)?;
        self.scanner.interrupted_update = open;
        Ok(())
    }

    fn resize_mapped(&mut self, size: TermSize, effects: &mut Effects) -> Result<ReflowMap, VtError> {
        let old = self.extent();
        if size == self.size {
            return Ok(ReflowMap::new(old, old, 0, None));
        }
        // Release tracked cells on both screens before resizing. Tracking can keep an
        // otherwise discarded blank row alive and move the program's cursor.
        let cells = self.release_cells();
        let shown = self.screen();
        let mut runs: [Vec<ReflowRun>; 2] = Default::default();
        runs[shown as usize].reserve(old.rows as usize);
        let [mut primary, mut alternate] = runs.each_mut().map(|runs| ffi::GhosttyReflowMap {
            userdata: ptr::from_mut(runs).cast(),
            run: Some(push_run),
            old_rows: 0,
            new_rows: 0,
            removed: 0,
            reflowed: false,
        });
        // Only tracked cells need the inactive screen's map, which can span the whole scrollback.
        let wanted = |screen| screen == shown || cells.iter().any(|(_, on, _)| *on == screen);
        let pass = |screen, map| if wanted(screen) { map } else { ptr::null_mut() };
        let maps = (
            pass(Screen::Primary, &raw mut primary),
            pass(Screen::Alternate, &raw mut alternate),
        );
        // SAFETY: the handle is live, and the maps and the vectors they name outlive the call, which alone
        // reaches them.
        let resized = self.apply_size_with(size, effects, |raw| unsafe {
            ffi::ghostty_terminal_resize_mapped(
                raw,
                size.cols,
                size.rows,
                size.cell_width,
                size.cell_height,
                maps.0,
                maps.1,
            )
        });
        if let Err(err) = resized {
            self.track_cells(cells.into_iter().map(|(id, screen, at)| (id, screen, Some(at))));
            return Err(err);
        }
        let mapped = |map: ffi::GhosttyReflowMap, runs| {
            let extent = |rows, cols| Extent { rows, cols };
            ReflowMap::new(
                extent(map.old_rows, old.cols),
                extent(map.new_rows, size.cols),
                map.removed,
                map.reflowed.then_some(runs),
            )
        };
        let [primary_runs, alternate_runs] = runs;
        let maps = [mapped(primary, primary_runs), mapped(alternate, alternate_runs)];
        let now = |(id, screen, at): (_, Screen, _)| (id, screen, maps[screen as usize].nearest(at));
        self.track_cells(cells.into_iter().map(now));
        let [primary, alternate] = maps;
        Ok(match shown {
            Screen::Primary => primary,
            Screen::Alternate => alternate,
        })
    }

    fn size(&self) -> TermSize {
        self.size
    }

    fn input_modes(&self) -> VtInputModes {
        let mode = |m| self.mode(m);
        let mouse = if mode(dec::ANY_MOUSE) {
            MouseTracking::Any
        } else if mode(dec::BUTTON_MOUSE) {
            MouseTracking::Button
        } else if mode(dec::NORMAL_MOUSE) {
            MouseTracking::Normal
        } else if mode(dec::X10_MOUSE) {
            MouseTracking::X10
        } else {
            MouseTracking::Off
        };
        let mouse_format = if mode(dec::SGR_PIXELS_MOUSE) {
            MouseFormat::SgrPixels
        } else if mode(dec::SGR_MOUSE) {
            MouseFormat::Sgr
        } else if mode(dec::URXVT_MOUSE) {
            MouseFormat::Urxvt
        } else if mode(dec::UTF8_MOUSE) {
            MouseFormat::Utf8
        } else {
            MouseFormat::X10
        };
        let kitty: u8 = self.datum(typed::KITTY_FLAGS).unwrap_or_default();
        VtInputModes {
            app_cursor: mode(dec::CURSOR_KEYS),
            app_keypad: mode(dec::KEYPAD_KEYS),
            ignore_keypad_numlock: mode(dec::KEYPAD_NUMLOCK),
            alt_esc_prefix: mode(dec::ALT_ESC_PREFIX),
            backarrow_bs: mode(dec::BACKARROW),
            modify_other_keys_2: self.datum(typed::MODIFY_OTHER_KEYS).unwrap_or_default(),
            kitty: KittyFlags::from_bits_truncate(kitty),
            bracketed_paste: mode(dec::BRACKETED_PASTE),
            focus_events: mode(dec::FOCUS_EVENTS),
            mouse,
            mouse_format,
            alternate_scroll: mode(dec::ALTERNATE_SCROLL),
            alt_screen: self.screen() == Screen::Alternate,
            sync_output: mode(dec::SYNC_OUTPUT),
        }
    }

    fn update_open(&self) -> bool {
        self.scanner.interrupted_update || self.mode(dec::SYNC_OUTPUT)
    }

    fn set_colors(&mut self, colors: &TermColors) -> Result<(), VtError> {
        let rgb = |c: Option<Rgb>| c.map(ghostty_rgb);
        self.option(typed::COLOR_FOREGROUND, rgb(colors.foreground).as_ref())?;
        self.option(typed::COLOR_BACKGROUND, rgb(colors.background).as_ref())?;
        self.option(typed::COLOR_CURSOR, rgb(colors.cursor).as_ref())?;
        let palette = colors.palette.as_ref().map(|p| p.map(ghostty_rgb));
        self.option(typed::COLOR_PALETTE, palette.as_ref())
    }

    fn set_color_scheme(&mut self, scheme: Option<ColorScheme>, effects: &mut Effects) {
        let previous = std::mem::replace(&mut self.state().color_scheme, scheme);
        let Some(scheme) = scheme.filter(|s| previous != Some(*s)) else {
            return;
        };
        if !self.mode(dec::COLOR_SCHEME_REPORT) {
            return;
        }
        let value = ghostty_scheme(scheme);
        // If the report fails, the next query still returns the new scheme.
        let _ = append_with(&mut effects.replies, 16, |buf, len, written| {
            // SAFETY: libghostty writes at most `len` bytes to `buf`.
            unsafe { ffi::ghostty_color_scheme_report_encode(value, buf.cast(), len, written) }
        });
    }

    fn set_scrollback_bytes(&mut self, bytes: usize) -> Result<(), VtError> {
        self.option(typed::SCROLLBACK_MAX_BYTES, Some(&bytes))
    }

    fn reset(&mut self) {
        // SAFETY: the handle is live. What the reset reports (a cleared title) reaches the caller with the
        // next feed's effects.
        unsafe { ffi::ghostty_terminal_reset(self.raw) };
        self.scanner = OutputScanner::default();
        self.commands = commands::History::default();
    }

    fn screen(&self) -> Screen {
        let screen: ffi::GhosttyTerminalScreen = self.datum(typed::ACTIVE_SCREEN).unwrap_or_default();
        if screen == ffi::GhosttyTerminalScreen_GHOSTTY_TERMINAL_SCREEN_ALTERNATE {
            Screen::Alternate
        } else {
            Screen::Primary
        }
    }

    fn cursor_at_prompt(&self) -> bool {
        // Ghostty counts the whole prompt row, even after OSC 133 C starts a command on that row.
        !self.commands.running() && self.datum(typed::CURSOR_AT_PROMPT).unwrap_or_default()
    }

    fn shell_input(&self) -> Option<ScreenPoint> {
        self.commands.input.point(self)
    }

    fn shell_prompt_rows(&self) -> Option<Range<u32>> {
        self.prompt_rows()
    }

    fn observe_shell_input(&mut self) {
        self.mark_missing_input();
    }

    fn command_block(&self, at: Option<ScreenPoint>) -> Option<crate::CommandBlock> {
        self.commands.block(self, at)
    }

    fn numbered_command(&self, number: u64) -> Option<crate::CommandBlock> {
        self.commands.numbered(self, number)
    }

    fn command_blocks(&self, rows: Range<u32>) -> Vec<crate::CommandBlock> {
        self.commands.in_rows(self, rows)
    }

    fn last_shell_command(&self) -> Option<crate::ShellCommand> {
        self.commands.last()
    }

    fn title(&self) -> String {
        let value: ffi::GhosttyString = self.datum(typed::TITLE).unwrap_or_default();
        // SAFETY: the title is borrowed from the live terminal until it changes; it is copied now.
        let bytes = unsafe { borrowed(value.ptr, value.len) }.unwrap_or_default();
        String::from_utf8_lossy(bytes).into_owned()
    }

    fn cursor(&self) -> ScreenPoint {
        let x: u16 = self.datum(typed::CURSOR_X).unwrap_or_default();
        let y: u16 = self.datum(typed::CURSOR_Y).unwrap_or_default();
        let active = point(ffi::GhosttyPointTag_GHOSTTY_POINT_TAG_ACTIVE, x, u32::from(y));
        let mut at = grid_ref();
        // SAFETY: the handle is live; `at` is the sized out struct.
        let found = check(unsafe { ffi::ghostty_terminal_grid_ref(self.raw, active, &raw mut at) });
        found
            .and_then(|()| self.screen_point_of(&at))
            .unwrap_or(ScreenPoint {
                row: u32::from(y),
                col: x,
            })
    }

    fn scroll_viewport(&mut self, scroll: Scroll) {
        use ffi::{
            GhosttyTerminalScrollViewportTag_GHOSTTY_SCROLL_VIEWPORT_BOTTOM as BOTTOM,
            GhosttyTerminalScrollViewportTag_GHOSTTY_SCROLL_VIEWPORT_DELTA as DELTA,
            GhosttyTerminalScrollViewportTag_GHOSTTY_SCROLL_VIEWPORT_ROW as ROW,
            GhosttyTerminalScrollViewportTag_GHOSTTY_SCROLL_VIEWPORT_TOP as TOP,
        };
        let (tag, value) = match scroll {
            Scroll::Top => (TOP, ffi::GhosttyTerminalScrollViewportValue::default()),
            Scroll::Bottom => (BOTTOM, ffi::GhosttyTerminalScrollViewportValue::default()),
            Scroll::Delta(delta) => (DELTA, ffi::GhosttyTerminalScrollViewportValue { delta }),
            Scroll::Row(row) => (
                ROW,
                ffi::GhosttyTerminalScrollViewportValue {
                    row: usize::try_from(row).unwrap_or(usize::MAX),
                },
            ),
        };
        let behavior = ffi::GhosttyTerminalScrollViewport { tag, value };
        // SAFETY: the handle is live; the value matches the tag.
        unsafe { ffi::ghostty_terminal_scroll_viewport(self.raw, behavior) };
    }

    fn scrollbar(&self) -> Scrollbar {
        let bar: ffi::GhosttyTerminalScrollbar = self.datum(typed::SCROLLBAR).unwrap_or_default();
        Scrollbar {
            total: bar.total,
            offset: bar.offset,
            len: bar.len,
        }
    }

    fn read_plain_rows(&self, rows: Range<u32>, unwrap: bool, out: &mut String) -> Result<u32, VtError> {
        let Some(rows) = self.page_rows(rows) else {
            return Ok(0);
        };
        let (mut rows, first) = self.page_run(rows)?;
        self.note_read();
        let (lines, unended) = if unwrap {
            let (end, lines, unended) = self.whole_lines(&first, rows.clone())?;
            rows.end = end;
            (lines, unended)
        } else {
            (rows.end - rows.start, false)
        };
        let count = rows.end - rows.start;
        let last = row_below(&first, count - 1)?;
        let selection = ghostty::selection(
            ffi::GhosttyGridRef { x: 0, ..first },
            ffi::GhosttyGridRef {
                x: self.size.cols.saturating_sub(1),
                ..last
            },
        );
        let start = out.len();
        // Trailing spaces become interior spaces when the next read continues this line.
        self.format(&selection, unwrap, !unended, out)?;
        if !unended {
            terminate_lines(out, start, lines);
        }
        Ok(count)
    }

    fn read_cells(&self, start: ScreenPoint, end_col: u16, out: &mut String) -> Result<(), VtError> {
        if end_col <= start.col {
            return Ok(());
        }
        let selection = ghostty::selection(
            self.grid_ref_at(start)?,
            self.grid_ref_at(ScreenPoint {
                row: start.row,
                col: end_col - 1,
            })?,
        );
        self.note_read();
        self.format(&selection, false, true, out)
    }

    fn row_facts(&self, row: u32) -> Result<RowFacts, VtError> {
        let at = self.grid_ref_at(ScreenPoint { row, col: 0 })?;
        self.note_read();
        facts_of(&at, self.size.cols)
    }

    fn read_row_facts(&self, rows: Range<u32>, out: &mut Vec<RowFacts>) -> Result<u32, VtError> {
        let Some(rows) = self.page_rows(rows) else {
            return Ok(0);
        };
        let (rows, first) = self.page_run(rows)?;
        self.note_read();
        let count = rows.end - rows.start;
        out.reserve(count as usize);
        for offset in 0..count {
            out.push(facts_of(&row_below(&first, offset)?, self.size.cols)?);
        }
        Ok(count)
    }

    fn hyperlink_at(&self, at: ScreenPoint, out: &mut String) -> Result<bool, VtError> {
        let cell = self.grid_ref_at(at)?;
        self.note_read();
        let mut uri = Vec::new();
        let read = ghostty::append_with(&mut uri, 128, |buf, len, written| {
            // SAFETY: the reference is fresh; libghostty writes at most `len` bytes to `buf`.
            unsafe { ffi::ghostty_grid_ref_hyperlink_uri(&raw const cell, buf, len, written) }
        });
        match read {
            Ok(0) | Err(VtError::NoValue) => Ok(false),
            Ok(_) => {
                out.push_str(&String::from_utf8_lossy(&uri));
                Ok(true)
            }
            Err(e) => Err(e),
        }
    }

    fn select_output(&self, at: ScreenPoint) -> Option<(ScreenPoint, ScreenPoint)> {
        let cell = self.grid_ref_at(at).ok()?;
        self.note_read();
        let mut selection = ghostty::selection(grid_ref(), grid_ref());
        // SAFETY: the reference is fresh; `selection` is the sized out struct.
        check(unsafe { ffi::ghostty_terminal_select_output(self.raw, cell, &raw mut selection) }).ok()?;
        Some((
            self.screen_point_of(&selection.start).ok()?,
            self.screen_point_of(&selection.end).ok()?,
        ))
    }

    fn track(&mut self, at: ScreenPoint) -> Result<GridRefId, VtError> {
        // SAFETY: the handle is live and `&mut self` serializes the call.
        let tracked = unsafe { Tracked::new(self.raw, at) }?;
        Ok(self.refs.insert(Some(tracked)))
    }

    fn resolve(&self, id: GridRefId) -> Option<ScreenPoint> {
        // SAFETY: the reference belongs to this terminal, which `&self` keeps from changing.
        self.refs
            .get(id)?
            .as_ref()
            .and_then(|tracked| unsafe { tracked.point(self.raw) })
    }

    fn untrack(&mut self, id: GridRefId) {
        self.refs.remove(id);
    }

    fn compression_activity(&self) -> CompressionActivity {
        let mut output = 0;
        // SAFETY: the handle is live; `output` is the out slot.
        let code = unsafe { ffi::ghostty_terminal_compression_activity(self.raw, &raw mut output) };
        CompressionActivity {
            output: check(code).map_or(0, |()| output),
            // Reading a compressed page leaves it resident without changing libghostty's activity counter.
            reads: self.reads.get(),
        }
    }

    fn compress_step(&mut self) -> Compression {
        let mut result =
            ffi::GhosttyTerminalCompressionResult_GHOSTTY_TERMINAL_COMPRESSION_RESULT_UNSUPPORTED;
        // SAFETY: the handle is live and `&mut self` serializes the call; `result` is the out slot.
        let code = unsafe {
            ffi::ghostty_terminal_compress(
                self.raw,
                ffi::GhosttyTerminalCompressionMode_GHOSTTY_TERMINAL_COMPRESSION_MODE_INCREMENTAL,
                &raw mut result,
            )
        };
        match (check(code), result) {
            (Ok(()), ffi::GhosttyTerminalCompressionResult_GHOSTTY_TERMINAL_COMPRESSION_RESULT_PENDING) => {
                Compression::Pending
            }
            (Ok(()), ffi::GhosttyTerminalCompressionResult_GHOSTTY_TERMINAL_COMPRESSION_RESULT_COMPLETE) => {
                Compression::Complete
            }
            _ => Compression::Unsupported,
        }
    }

    fn search(&mut self, needle: &str) -> Result<(), VtError> {
        self.set_search(needle)
    }

    fn search_step(
        &mut self,
        ticks: u32,
        viewport: &mut Vec<(ScreenPoint, ScreenPoint)>,
    ) -> Result<SearchStatus, VtError> {
        self.step_search(ticks, viewport)
    }

    fn search_total(&self) -> usize {
        self.search_matches()
    }

    fn encode_paste(modes: &VtInputModes, text: &str, out: &mut Vec<u8>) {
        paste::encode_paste(modes, text, out);
    }

    fn encode_focus(modes: &VtInputModes, focused: bool, out: &mut Vec<u8>) {
        focus::encode_focus(modes, focused, out);
    }
}

/// The grid reference of the row `offset` rows below `first`, which must be on its storage page.
fn row_below(first: &ffi::GhosttyGridRef, offset: u32) -> Result<ffi::GhosttyGridRef, VtError> {
    let y = u16::try_from(offset)
        .ok()
        .and_then(|offset| first.y.checked_add(offset))
        .ok_or(VtError::InvalidValue)?;
    Ok(ffi::GhosttyGridRef { y, ..*first })
}

fn facts_of(at: &ffi::GhosttyGridRef, cols: u16) -> Result<RowFacts, VtError> {
    use ffi::{
        GhosttyRowData_GHOSTTY_ROW_DATA_HYPERLINK as HYPERLINK,
        GhosttyRowData_GHOSTTY_ROW_DATA_SEMANTIC_PROMPT as SEMANTIC_PROMPT,
        GhosttyRowData_GHOSTTY_ROW_DATA_WRAP as WRAP,
        GhosttyRowData_GHOSTTY_ROW_DATA_WRAP_CONTINUATION as WRAP_CONTINUATION,
    };
    let mut row: ffi::GhosttyRow = 0;
    // SAFETY: the reference is on a row of the terminal as it is now; `row` is the out slot.
    check(unsafe { ffi::ghostty_grid_ref_row(at, &raw mut row) })?;
    let (mut wrapped, mut continued, mut linked) = (false, false, false);
    let mut prompt: ffi::GhosttyRowSemanticPrompt = 0;
    let keys = [WRAP, WRAP_CONTINUATION, HYPERLINK, SEMANTIC_PROMPT];
    let mut values: [*mut c_void; 4] = [
        (&raw mut wrapped).cast(),
        (&raw mut continued).cast(),
        (&raw mut linked).cast(),
        (&raw mut prompt).cast(),
    ];
    // SAFETY: each value points at storage of its key's documented type: three bools and a
    // GhosttyRowSemanticPrompt.
    check(unsafe {
        ffi::ghostty_row_get_multi(
            row,
            keys.len(),
            keys.as_ptr(),
            values.as_mut_ptr(),
            ptr::null_mut(),
        )
    })?;
    Ok(RowFacts {
        soft_wrapped: wrapped,
        wide_wrapped: wrapped && ends_in_spacer(at, cols)?,
        wrap_continuation: continued,
        prompt: match prompt {
            ffi::GhosttyRowSemanticPrompt_GHOSTTY_ROW_SEMANTIC_PROMPT => PromptRow::Prompt,
            ffi::GhosttyRowSemanticPrompt_GHOSTTY_ROW_SEMANTIC_PROMPT_CONTINUATION => PromptRow::Continuation,
            _ => PromptRow::None,
        },
        hyperlink: linked,
    })
}

fn ends_in_spacer(at: &ffi::GhosttyGridRef, cols: u16) -> Result<bool, VtError> {
    let last = ffi::GhosttyGridRef {
        x: cols.saturating_sub(1),
        ..*at
    };
    let mut cell: ffi::GhosttyCell = 0;
    // SAFETY: the reference is on a cell of the terminal as it is now; `cell` is the out slot.
    check(unsafe { ffi::ghostty_grid_ref_cell(&raw const last, &raw mut cell) })?;
    let mut wide: ffi::GhosttyCellWide = 0;
    // SAFETY: the datum's documented output type is GhosttyCellWide.
    check(unsafe {
        ffi::ghostty_cell_get(
            cell,
            ffi::GhosttyCellData_GHOSTTY_CELL_DATA_WIDE,
            (&raw mut wide).cast(),
        )
    })?;
    Ok(wide == ffi::GhosttyCellWide_GHOSTTY_CELL_WIDE_SPACER_HEAD)
}

/// Restore trailing blank rows trimmed by the formatter.
fn terminate_lines(out: &mut String, start: usize, lines: u32) {
    if out.len() > start && !out.ends_with('\n') {
        out.push('\n');
    }
    let present = out[start..].bytes().filter(|b| *b == b'\n').count();
    let missing = usize::try_from(lines)
        .unwrap_or(usize::MAX)
        .saturating_sub(present);
    out.extend(std::iter::repeat_n('\n', missing));
}
