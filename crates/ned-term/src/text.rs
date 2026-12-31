// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Lazy terminal text has one line per screen row. Unread rows appear as empty lines.
//! Virtual rows include rows pruned since the epoch began, so pruning leaves page numbers
//! unchanged. Each engine lock hold reads at most one storage page.

use std::collections::VecDeque;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ned_base::cpu_pool::Prio;
use ned_base::{BufferId, CancelToken, ColumnUnit, Pos, SubId, Version};
use ned_core::buffer::external;
use ned_core::buffer::{Buffer, BufferFlags, ExternalText};
use ned_core::event::bus::{BufferKinds, Scope, SubOptions, Subscription, subscribe_with};
use ned_core::event::kinds::EventKind;
use ned_core::option::OptScope;
use ned_core::option::provenance::Source as Provenance;
use ned_core::option::store::{self, SetRequest};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::TaskScope;
use ned_core::value::{Callback, Handle, Value};
use ned_core::view::view::TRUNCATE_LINES;
use ned_core::{AsyncCx, CmdError, Cx, Editor};
use ned_text::{ChangeSet, PreparedChange, Text};
use ned_vt::{
    Backend, Effects, GridRefId, PAGE_ROWS, ReflowMap, RowFacts, Screen, ScreenPoint, TermSize,
    TerminalBackend, VtError,
};
use parking_lot::{Condvar, Mutex};

use crate::carry::{self, Anchored, Carried, Carry, Named, TRANSITIONS, Transition};
use crate::manager::{self, TermListener};
use crate::pty_handler;
use crate::record::{TermEvent, TerminalShared};
use crate::state::TERM_MODE;

const PAGE: u64 = PAGE_ROWS as u64;

/// Evicting a layout forces a full rebuild if a concurrent reader returns it as a base.
const LAYOUTS: usize = 16;

/// Storage page boundaries can split a single virtual page read.
const PAGE_HOLDS: usize = 4;

/// The rows one step of a read on the CPU pool covers, so each change the core applies stays small.
const BATCH: u64 = 16 * PAGE;

/// The core's page read budget for one refresh, checked before starting each page.
pub(crate) const CHUNK: Duration = Duration::from_millis(1);

/// Core build limit in bytes removed plus bytes inserted.
const BUILD_ON_CORE: usize = 256 << 10;

const ATTEMPTS: usize = 3;

/// Carried rows must be compared with the pages read before a plan can be skipped.
const UNCOMPARED: u64 = u64::MAX;

/// No live `content_seq` matches this value, so the next read refreshes the page.
const UNSEEN: u64 = u64::MAX;

pub(crate) const TAB: u32 = 8;

/// The formatter expands tabs to spaces.
pub(crate) const COLUMNS: ColumnUnit = ColumnUnit::Display { tab: TAB };

pub(crate) const WRAPPED: u8 = 1;

/// The row contains an OSC 8 hyperlink.
pub(crate) const LINKED: u8 = 1 << 1;

/// The unused cell before a wide character wraps is padding.
pub(crate) const WIDE_WRAPPED: u8 = 1 << 2;

/// `materialize` takes line numbers in the caller's base text, which may predate pruning or reflow.
pub struct TermText {
    shared: Arc<TerminalShared>,
    cache: Mutex<Cache>,
    pending: Mutex<Pending>,
    held: Mutex<bool>,
    released: Condvar,
}

#[derive(Default)]
struct Pending {
    /// Unfinished refreshes take priority.
    urgent: VecDeque<Span>,
    /// Rows a search asked for.
    later: VecDeque<Span>,
    running: bool,
    building: bool,
    /// The furthest end requested during the build in the current epoch.
    rebuild: Option<(u64, u64)>,
}

impl Pending {
    fn begin_build(&mut self, epoch: u64, end: u64) -> bool {
        if self.building {
            let farther = self
                .rebuild
                .filter(|(pending, _)| *pending == epoch)
                .map_or(end, |(_, after)| end.max(after));
            self.rebuild = Some((epoch, farther));
            return false;
        }
        self.building = true;
        true
    }

    fn next(&mut self) -> Option<(Span, bool)> {
        match self.urgent.pop_front() {
            Some(span) => Some((span, true)),
            None => self.later.pop_front().map(|span| (span, false)),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Span {
    rows: Range<u64>,
    forward: bool,
}

impl Span {
    fn take_batch(&mut self) -> Option<Range<u64>> {
        if self.rows.is_empty() {
            return None;
        }
        let batch = if self.forward {
            self.rows.start..self.rows.end.min(self.rows.start + BATCH)
        } else {
            self.rows.end.saturating_sub(BATCH).max(self.rows.start)..self.rows.end
        };
        if self.forward {
            self.rows.start = batch.end;
        } else {
            self.rows.end = batch.start;
        }
        Some(batch)
    }
}

#[derive(Default)]
struct Cache {
    /// Changes whenever the virtual rows start over; 0 before the first look.
    epoch: u64,
    screen: Option<Screen>,
    cols: u16,
    rows: u16,
    /// First virtual row after history.
    history_end: u64,
    /// [`TerminalShared::pulled_back`] at the last look.
    pulled: u64,
    anchor: Option<Anchor>,
    /// Virtual row minus row: the rows pruned since the epoch started.
    shift: u64,
    first_page: u64,
    pages: VecDeque<Option<Page>>,
    /// Newest first.
    layouts: VecDeque<Layout>,
    /// Record reflows in copy mode so selections follow the text across resizes.
    copy: bool,
    /// Reflows in order, ending at the current epoch.
    transitions: Vec<Arc<Transition>>,
    /// Layouts still reachable through recorded reflows.
    retired: VecDeque<Layout>,
    /// Newest layout number seen as the buffer's base.
    current: u64,
    made: u64,
    generation: u64,
    /// Moves whenever the text of the rows would change: a page read, the pruning, a restart.
    changes: u64,
    /// After a whole-text plan, the buffer may lack rows whose page text was already released.
    unheld: bool,
}

#[derive(Clone, Copy, Debug)]
struct Anchor {
    id: GridRefId,
    vrow: u64,
}

/// Keep row facts after the buffer takes over the page text.
struct Page {
    generation: u64,
    start: u64,
    facts: Vec<u8>,
    text: Option<PageText>,
    /// All these rows were history when read and none have been pulled back onto the screen since.
    stable: bool,
    /// Keep the first read's sequence so a later chunk cannot make stale rows look fresh.
    seq: u64,
}

impl Page {
    fn end(&self) -> u64 {
        self.start + self.facts.len() as u64
    }

    fn fresh(&self, seq: u64) -> bool {
        self.stable || self.seq == seq
    }
}

/// Every row, including the last, ends in `\n`.
struct PageText {
    from: u64,
    text: Arc<str>,
    /// Byte offset just past each row's line in `text`.
    ends: Vec<u32>,
}

impl PageText {
    fn of(from: u64, text: &str, count: u32) -> Self {
        let mut ends: Vec<u32> = text
            .match_indices('\n')
            .map(|(i, _)| u32::try_from(i + 1).unwrap_or(u32::MAX))
            .collect();
        ends.resize(count as usize, u32::try_from(text.len()).unwrap_or(u32::MAX));
        Self {
            from,
            text: Arc::from(text),
            ends,
        }
    }

    fn end(&self) -> u64 {
        self.from + self.ends.len() as u64
    }

    fn bytes(&self, rows: Range<u64>) -> Range<usize> {
        let at = |v: u64| -> usize {
            v.checked_sub(self.from + 1)
                .and_then(|i| usize::try_from(i).ok())
                .and_then(|i| self.ends.get(i))
                .map_or(0, |e| *e as usize)
        };
        at(rows.start)..at(rows.end)
    }

    fn joined(&self, next: &PageText) -> PageText {
        let base = u32::try_from(self.text.len()).unwrap_or(u32::MAX);
        let mut text = String::with_capacity(self.text.len() + next.text.len());
        text.push_str(&self.text);
        text.push_str(&next.text);
        let mut ends = self.ends.clone();
        ends.extend(next.ends.iter().map(|e| e + base));
        PageText {
            from: self.from,
            text: Arc::from(text),
            ends,
        }
    }

    fn trimmed(self, from: u64) -> Option<PageText> {
        let cut = usize::try_from(from.checked_sub(self.from)?).ok()?;
        if cut == 0 {
            return Some(self);
        }
        let bytes = *self.ends.get(cut.checked_sub(1)?)?;
        if cut >= self.ends.len() {
            return None;
        }
        Some(PageText {
            from,
            text: Arc::from(self.text.get(bytes as usize..).unwrap_or("")),
            ends: self.ends[cut..].iter().map(|e| e - bytes).collect(),
        })
    }
}

#[derive(Clone, Debug)]
struct Layout {
    stamp: u64,
    epoch: u64,
    made: u64,
    changes: u64,
    /// The `content_seq` the layout reflects ([`Target::seq`]), or `None` for unread rows.
    seq: Option<u64>,
    first: u64,
    /// Runs cover consecutive virtual rows from `first`, including blanks for unread rows.
    runs: Vec<Run>,
}

impl Layout {
    fn end(&self) -> u64 {
        self.runs.last().map_or(self.first, |r| r.rows.end)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Run {
    pub(crate) rows: Range<u64>,
    pub(crate) source: Source,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Source {
    /// Not read, or not in full: empty lines, except next to a carried part of a row.
    Blank,
    Carried,
    Page {
        page: u64,
        generation: u64,
    },
}

struct Target {
    runs: Vec<Run>,
    /// The current sequence lowered to the oldest read of an unstable page. A page marked
    /// `UNSEEN` counts as zero. Any gap in coverage gives `None`.
    seq: Option<u64>,
}

enum Piece {
    Blank(u64),
    Lines(Arc<str>, Range<usize>),
}

impl Piece {
    fn len(&self) -> usize {
        match self {
            Piece::Blank(lines) => usize::try_from(*lines).unwrap_or(usize::MAX),
            Piece::Lines(_, range) => range.len(),
        }
    }
}

/// Plan under the cache lock, then build from the retained pieces with the lock released.
pub(crate) struct Plan {
    epoch: u64,
    changes: u64,
    first: u64,
    target: Target,
    edits: Vec<(Range<usize>, Vec<Piece>)>,
    /// Bytes removed plus bytes inserted; the whole text's for a carried one.
    size: usize,
    /// The base is of an ended epoch: the change carries it into this one and nothing else.
    carry: Option<Carry>,
}

impl Plan {
    fn build(&mut self, base: &Text, at: Version) -> PreparedChange {
        if let Some(carry) = &self.carry {
            let (changes, runs) = carry.changes(base);
            self.target.runs = runs;
            if changes.is_empty() {
                return TermText::unchanged(base, at);
            }
            return PreparedChange::from_edits(base, at, changes);
        }
        let mut builder = ChangeSet::builder(base.len());
        let mut content = String::new();
        for (bytes, pieces) in &self.edits {
            content.clear();
            for piece in pieces {
                match piece {
                    Piece::Blank(lines) => content.extend(std::iter::repeat_n('\n', *lines as usize)),
                    Piece::Lines(text, range) => content.push_str(text.get(range.clone()).unwrap_or("")),
                }
            }
            builder.replace(bytes.clone(), &content);
        }
        PreparedChange::from_edits(base, at, builder.build())
    }

    fn large(&self) -> bool {
        self.size > BUILD_ON_CORE
    }
}

/// What can invalidate an absolute screen row while a lookup runs. Appending
/// output changes the row count but leaves the existing coordinates intact.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RowLayout {
    epoch: u64,
    shift: u64,
    pulled: u64,
}

pub(crate) type CellNow<'a> = dyn Fn(ScreenPoint, RowLayout) -> Option<Named> + 'a;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Look {
    pub(crate) epoch: u64,
    pub(crate) shift: u64,
    /// The rows of the active screen, history included.
    pub(crate) total: u64,
    pub(crate) history: u64,
    pulled: u64,
    seq: u64,
}

impl Look {
    #[cfg(test)]
    pub(crate) fn at_top(total: u64) -> Look {
        Look {
            epoch: 1,
            shift: 0,
            total,
            history: 0,
            pulled: 0,
            seq: 0,
        }
    }

    pub(crate) fn row_layout(&self) -> RowLayout {
        RowLayout {
            epoch: self.epoch,
            shift: self.shift,
            pulled: self.pulled,
        }
    }

    fn rows(&self) -> Range<u64> {
        self.shift..self.shift + self.total
    }

    pub(crate) fn virtual_rows(&self, rows: Range<u32>) -> Range<u64> {
        u64::from(rows.start) + self.shift..u64::from(rows.end) + self.shift
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Place {
    /// The virtual row of the text's first line.
    first: u64,
    lines: u64,
    pub(crate) look: Look,
}

impl Place {
    pub(crate) fn of(first: u64, lines: u64, look: Look) -> Place {
        Place { first, lines, look }
    }

    /// The row of the text's first line now (negative once pruned).
    fn first_row(&self) -> i64 {
        signed(self.first) - signed(self.look.shift)
    }

    pub(crate) fn row(&self, line: u32) -> Option<u32> {
        if u64::from(line) >= self.lines {
            return None;
        }
        let row = self.first_row() + i64::from(line);
        u32::try_from(row)
            .ok()
            .filter(|r| u64::from(*r) < self.look.total)
    }

    pub(crate) fn line(&self, row: u32) -> Option<u32> {
        let line = i64::from(row) - self.first_row();
        u32::try_from(line).ok().filter(|l| u64::from(*l) < self.lines)
    }

    pub(crate) fn lines_showing(&self, rows: Range<u32>) -> Option<Range<u32>> {
        let lines = signed(self.lines);
        let first = (i64::from(rows.start) - self.first_row()).max(0);
        let end = (i64::from(rows.end) - self.first_row()).min(lines);
        (first < end).then(|| clamp_row(first.unsigned_abs())..clamp_row(end.unsigned_abs()))
    }

    pub(crate) fn line_of_vrow(&self, vrow: u64) -> Option<u32> {
        let line = vrow.checked_sub(self.first).filter(|l| *l < self.lines)?;
        u32::try_from(line).ok()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Want {
    Rows(Range<u32>),
    Lines(Range<u32>),
    All,
}

#[derive(Clone, Copy, Debug)]
struct Reading {
    read: bool,
    /// Every requested page was covered within the budget.
    complete: bool,
}

impl Cache {
    /// A missing anchor or a different screen or width invalidates virtual row numbers.
    fn look(&mut self, vt: &mut Backend, seq: u64, pulled: u64) -> Look {
        let screen = vt.screen();
        let size = vt.size();
        let total = vt.scrollbar().total;
        let history = total.saturating_sub(u64::from(size.rows));
        let same = self.screen == Some(screen) && self.cols == size.cols;
        let shift = self
            .anchor
            .filter(|_| same)
            .and_then(|a| Some((a, vt.resolve(a.id)?)))
            .and_then(|(a, at)| a.vrow.checked_sub(u64::from(at.row)));
        match shift {
            Some(shift) => {
                if shift != self.shift {
                    self.shift = shift;
                    self.changes += 1;
                }
                self.pulled_back(size.rows, shift + history, pulled.saturating_sub(self.pulled));
            }
            None => self.restart(vt, screen, size.cols),
        }
        self.pulled = pulled;
        self.rows = size.rows;
        self.history_end = self.shift + history;
        self.reanchor(vt, total, history);
        self.prune();
        Look {
            epoch: self.epoch,
            shift: self.shift,
            total,
            history,
            pulled,
            seq,
        }
    }

    /// With the cursor on the last row, a taller grid can make history writable again.
    /// Use grid growth as a lower bound because `since` may miss a concurrent resize.
    fn pulled_back(&mut self, rows: u16, history_end: u64, since: u64) {
        let grown = u64::from(rows.saturating_sub(self.rows)).max(since);
        let low = history_end.min(self.history_end.saturating_sub(grown));
        if low >= self.history_end {
            return;
        }
        for page in self.pages.iter_mut().flatten() {
            if page.stable && page.end() > low {
                page.stable = false;
                page.seq = UNSEEN;
            }
        }
    }

    fn restart(&mut self, vt: &mut Backend, screen: Screen, cols: u16) {
        if let Some(anchor) = self.anchor.take() {
            vt.untrack(anchor.id);
        }
        self.epoch += 1;
        self.screen = Some(screen);
        self.cols = cols;
        self.shift = 0;
        self.first_page = 0;
        self.pages.clear();
        self.layouts.clear();
        self.forget_transitions();
        self.changes += 1;
    }

    fn forget_transitions(&mut self) {
        self.transitions.clear();
        self.retired.clear();
    }

    /// Save layouts before `look` can reset them. A reflow map keeps old layouts usable.
    fn look_after_resize(
        &mut self,
        vt: &mut Backend,
        before: &Look,
        map: Option<ReflowMap>,
        (seq, pulled): (u64, u64),
    ) {
        let layouts = std::mem::take(&mut self.layouts);
        let transitions = std::mem::take(&mut self.transitions);
        let retired = std::mem::take(&mut self.retired);
        let after = self.look(vt, seq, pulled);
        if after.epoch == before.epoch {
            (self.layouts, self.transitions, self.retired) = (layouts, transitions, retired);
            return;
        }
        let Some(map) = map else {
            return;
        };
        self.transitions = transitions;
        self.transitions.push(Arc::new(Transition {
            from: before.epoch,
            shift: before.shift,
            map,
        }));
        self.retired = layouts;
        self.retired.extend(retired);
        if self.transitions.len() > TRANSITIONS {
            self.transitions.remove(0);
        }
        if let Some(oldest) = self.transitions.first().map(|t| t.from) {
            self.retired.retain(|l| l.epoch >= oldest);
        }
    }

    fn anchor(&self, text: &Text, look: Look) -> Option<Anchored<'_>> {
        let (layout, chain): (&Layout, &[Arc<Transition>]) = match self.layout(text) {
            Some(layout) => (layout, &[]),
            None => self.retired_layout(text)?,
        };
        Some(Anchored {
            first: layout.first,
            runs: &layout.runs,
            chain,
            cols: self.cols,
            look,
        })
    }

    fn retired_layout(&self, text: &Text) -> Option<(&Layout, &[Arc<Transition>])> {
        let layout = self.retired.iter().find(|l| l.stamp == text.stamp())?;
        Some((layout, carry::chain(&self.transitions, layout.epoch)?))
    }

    /// Track the bottom of history to survive pruning as long as possible.
    fn reanchor(&mut self, vt: &mut Backend, total: u64, history: u64) {
        if total == 0 {
            return;
        }
        let row = history.saturating_sub(1);
        let vrow = row + self.shift;
        if self.anchor.is_some_and(|a| a.vrow == vrow) {
            return;
        }
        let Ok(at) = u32::try_from(row) else {
            return;
        };
        if let Some(old) = self.anchor.take() {
            vt.untrack(old.id);
        }
        self.anchor = vt
            .track(ScreenPoint { row: at, col: 0 })
            .ok()
            .map(|id| Anchor { id, vrow });
    }

    fn prune(&mut self) {
        let first = self.shift / PAGE;
        while self.first_page < first && !self.pages.is_empty() {
            self.pages.pop_front();
            self.first_page += 1;
        }
        if self.pages.is_empty() {
            self.first_page = first;
        }
        let shift = self.shift;
        let Some(slot) = self.pages.front_mut() else {
            return;
        };
        let Some(page) = slot.as_mut().filter(|p| p.start < shift) else {
            return;
        };
        let cut = usize::try_from(shift - page.start).unwrap_or(usize::MAX);
        if cut >= page.facts.len() {
            *slot = None;
            return;
        }
        page.facts.drain(..cut);
        page.start = shift;
        page.text = page.text.take().and_then(|t| t.trimmed(shift));
    }

    fn slot(&mut self, p: u64) -> Option<&mut Option<Page>> {
        let at = usize::try_from(p.checked_sub(self.first_page)?).ok()?;
        if at >= self.pages.len() {
            self.pages.resize_with(at + 1, || None);
        }
        self.pages.get_mut(at)
    }

    fn page(&self, p: u64) -> Option<&Page> {
        let at = usize::try_from(p.checked_sub(self.first_page)?).ok()?;
        self.pages.get(at)?.as_ref()
    }

    fn needs(&self, p: u64, look: &Look) -> bool {
        let range = page_rows(p, look);
        if range.is_empty() {
            return false;
        }
        self.page(p)
            .is_none_or(|page| !page.fresh(look.seq) || page.start > range.start || page.end() < range.end)
    }

    /// For an unknown base, interpret line numbers as current screen rows.
    fn wanted(&self, base: &Text, want: &Want, look: &Look) -> Range<u64> {
        let range = match want {
            Want::All => look.rows(),
            Want::Rows(rows) => look.virtual_rows(rows.clone()),
            Want::Lines(lines) if self.layout(base).is_none() && self.retired_layout(base).is_some() => {
                self.carried_rows(base, lines, look)
            }
            Want::Lines(lines) => {
                let first = self.layout(base).map_or(look.shift, |l| l.first);
                first + u64::from(lines.start)..first + u64::from(lines.end)
            }
        };
        clip(&range, &look.rows())
    }

    fn carried_rows(&self, base: &Text, lines: &Range<u32>, look: &Look) -> Range<u64> {
        let Some((layout, chain)) = self.retired_layout(base).filter(|_| !lines.is_empty()) else {
            return look.shift..look.shift;
        };
        let rows = look.rows();
        let row = |line: u32, col: u16| match carry::forward(chain, layout.first + u64::from(line), col).0 {
            Carried::Above => rows.start,
            Carried::At(vrow, _) => vrow,
            Carried::Below => rows.end,
        };
        row(lines.start, 0)..row(lines.end - 1, u16::MAX) + 1
    }

    fn stale(&self, rows: &Range<u64>, look: &Look) -> Vec<u64> {
        let rows = clip(rows, &look.rows());
        let Some(last) = rows.end.checked_sub(1).filter(|_| !rows.is_empty()) else {
            return Vec::new();
        };
        (rows.start / PAGE..=last / PAGE)
            .filter(|p| self.needs(*p, look))
            .collect()
    }

    /// A split read must keep advancing even if output makes its first part stale.
    fn read_page(&mut self, vt: &Backend, look: &Look, p: u64, resume: bool) -> Result<bool, VtError> {
        let range = page_rows(p, look);
        let resumed = self
            .page(p)
            .filter(|page| (resume || page.fresh(look.seq)) && page.start <= range.start)
            .map(Page::end);
        let from = resumed.unwrap_or(range.start);
        if from >= range.end {
            return Ok(false);
        }
        let rows = row_of(from, look)..row_of(range.end, look);
        let mut text = String::new();
        let count = vt.read_plain_rows(rows.clone(), false, &mut text)?;
        if count == 0 || count > rows.end - rows.start {
            return Err(VtError::NoValue);
        }
        pad_to_cursor(&mut text, rows.start..rows.start + count, vt.cursor());
        let mut facts = Vec::with_capacity(count as usize);
        let fact_count = vt.read_row_facts(rows.start..rows.start + count, &mut facts)?;
        if fact_count != count || count as usize != facts.len() {
            return Err(VtError::NoValue);
        }
        let stable = u64::from(rows.start + count) <= look.history;
        let read = PageText::of(from, &text, count);
        let generation = self.generation;
        self.changes += 1;
        let Some(slot) = self.slot(p) else {
            return Ok(false);
        };
        match (slot.as_mut(), resumed) {
            (Some(page), Some(_)) => {
                page.facts.extend(facts.iter().map(fact_bits));
                page.stable &= stable;
                page.text = Some(match page.text.take() {
                    Some(held) if held.end() == from => held.joined(&read),
                    _ => read,
                });
            }
            _ => {
                *slot = Some(Page {
                    generation,
                    start: from,
                    facts: facts.iter().map(fact_bits).collect(),
                    text: Some(read),
                    stable,
                    seq: look.seq,
                });
                self.generation += 1;
            }
        }
        Ok(true)
    }

    fn layout(&self, text: &Text) -> Option<&Layout> {
        self.layouts
            .iter()
            .find(|l| l.stamp == text.stamp() && l.epoch == self.epoch)
    }

    /// A page can supply rows from the same generation in `base` or from retained page text.
    /// Fill gaps with rows carried across reflow, then blank lines.
    fn target(&self, rows: &Range<u64>, base: &[Run], look: &Look) -> Target {
        let mut runs: Vec<Run> = Vec::new();
        let mut seq = Some(look.seq);
        let mut held = 0;
        let mut usable: Vec<Range<u64>> = Vec::new();
        let Some(last) = rows.end.checked_sub(1).filter(|_| !rows.is_empty()) else {
            return Target { runs, seq };
        };
        for p in rows.start / PAGE..=last / PAGE {
            let segment = clip(&(p * PAGE..(p + 1) * PAGE), rows);
            while base.get(held).is_some_and(|r| r.rows.end <= segment.start) {
                held += 1;
            }
            usable.clear();
            let mut source = Source::Blank;
            if let Some(page) = self.page(p) {
                source = Source::Page {
                    page: p,
                    generation: page.generation,
                };
                let read = page.start..page.end();
                usable.extend(
                    base[held..]
                        .iter()
                        .take_while(|r| r.rows.start < segment.end)
                        .filter(|r| r.source == source)
                        .map(|r| clip(&r.rows, &read)),
                );
                if let Some(text) = &page.text {
                    usable.push(clip(&(text.from..text.end()), &read));
                }
                if !page.stable {
                    let read_at = if page.seq == UNSEEN { 0 } else { page.seq };
                    seq = seq.map(|s| s.min(read_at));
                }
            }
            merge_within(&mut usable, &segment);
            let covered: u64 = usable.iter().map(|r| r.end - r.start).sum();
            if covered < segment.end - segment.start {
                seq = None;
            }
            push_segment(&mut runs, &segment, &usable, source, &base[held..]);
        }
        Target { runs, seq }
    }

    fn pieces(&self, runs: &[Run], rows: &Range<u64>) -> Vec<Piece> {
        let from = runs.partition_point(|r| r.rows.end <= rows.start);
        runs[from..]
            .iter()
            .take_while(|r| r.rows.start < rows.end)
            .filter_map(|run| {
                let part = clip(&run.rows, rows);
                if part.is_empty() {
                    return None;
                }
                let held = match run.source {
                    Source::Page { page, .. } => self
                        .page(page)
                        .and_then(|p| p.text.as_ref())
                        .filter(|t| t.from <= part.start && part.end <= t.end()),
                    Source::Blank | Source::Carried => None,
                };
                Some(match held {
                    Some(text) => Piece::Lines(Arc::clone(&text.text), text.bytes(part)),
                    None => Piece::Blank(part.end - part.start),
                })
            })
            .collect()
    }

    /// The buffer's rope already holds these lines.
    fn release(&mut self, base: &[Run]) {
        for run in base {
            let Source::Page { page, generation } = run.source else {
                continue;
            };
            let Some(Some(held)) = self.slot(page) else {
                continue;
            };
            if held.generation == generation
                && held
                    .text
                    .as_ref()
                    .is_some_and(|t| run.rows.start <= t.from && t.end() <= run.rows.end)
            {
                held.text = None;
            }
        }
    }

    /// Drops pages whose text was released but is missing from the buffer's `base`. A whole-text
    /// plan left empty lines in their place, so those pages need to be read again.
    fn forget_unheld(&mut self, base: &[Run]) {
        let mut held = 0;
        let mut forgotten = 0;
        for (i, slot) in self.pages.iter_mut().enumerate() {
            let p = self.first_page + i as u64;
            let Some(generation) = slot
                .as_ref()
                .filter(|page| page.text.is_none())
                .map(|page| page.generation)
            else {
                continue;
            };
            let source = Source::Page { page: p, generation };
            while base.get(held).is_some_and(|r| r.rows.end <= p * PAGE) {
                held += 1;
            }
            let holds = base[held..]
                .iter()
                .take_while(|r| r.rows.start < (p + 1) * PAGE)
                .any(|r| r.source == source);
            if !holds {
                *slot = None;
                forgotten += 1;
            }
        }
        self.changes += forgotten;
    }

    /// `shown` distinguishes the buffer's actual base from an intermediate step of a change.
    fn plan(&mut self, base: &Text, look: &Look, end: u64, shown: bool) -> Option<Plan> {
        let Some(at) = self
            .layouts
            .iter()
            .position(|l| l.stamp == base.stamp() && l.epoch == self.epoch)
        else {
            return self
                .plan_carry(base, look)
                .or_else(|| self.plan_whole(base, look, end));
        };
        let current = shown && self.layouts[at].made >= self.current;
        if current {
            // The buffer can no longer return to an older layout.
            self.current = self.layouts[at].made;
            self.layouts.truncate(at + 1);
            self.retired.clear();
            if std::mem::take(&mut self.unheld) {
                let runs = std::mem::take(&mut self.layouts[at].runs);
                self.forget_unheld(&runs);
                self.layouts[at].runs = runs;
            }
        }
        let layout = &self.layouts[at];
        let end = end.max(layout.end());
        let rows = look.shift..end.clamp(look.shift, look.shift + look.total);
        if layout.changes == self.changes && rows == (layout.first..layout.end()) {
            return None;
        }
        let layout = layout.clone();
        let target = self.target(&rows, &layout.runs, look);
        let byte = |v: u64| line_start(base, layout.first, v.min(layout.end()));
        let mut edits = Vec::new();
        if layout.first < rows.start {
            edits.push((0..byte(rows.start), Vec::new()));
        }
        for (range, old, new) in differences(&layout.runs, &target.runs) {
            match (old, new) {
                // Replacing only changed lines preserves positions on the others.
                (Some(Source::Page { page: a, .. }), Source::Page { page: b, .. }) if a == b => {
                    self.changed_lines(base, layout.first, &range, b, &mut edits);
                }
                // A carried row holds its text already, unless the program changed it since.
                (Some(Source::Carried), Source::Page { page, .. }) => {
                    self.changed_lines(base, layout.first, &range, page, &mut edits);
                }
                _ => edits.push((
                    byte(range.start)..byte(range.end),
                    self.pieces(&target.runs, &range),
                )),
            }
        }
        if layout.end() > rows.end {
            edits.push((byte(rows.end.max(layout.first))..base.len(), Vec::new()));
        }
        if current {
            self.release(&layout.runs);
        }
        edits.retain(|(bytes, pieces)| !bytes.is_empty() || !pieces.is_empty());
        if edits.is_empty() {
            // The base already matches the rows. Updating its runs lets the next unchanged plan
            // skip the page walk.
            let changes = self.changes;
            if let Some(held) = self.layouts.get_mut(at) {
                held.first = rows.start;
                held.runs = target.runs;
                held.changes = changes;
                held.seq = target.seq;
            }
            return None;
        }
        Some(self.finish(edits, rows.start, target))
    }

    fn plan_carry(&mut self, base: &Text, look: &Look) -> Option<Plan> {
        let (layout, chain) = self.retired_layout(base)?;
        let carry = Carry {
            first: layout.first,
            runs: layout.runs.clone(),
            chain: chain.to_vec(),
            rows: look.rows(),
        };
        // Pages read for another reader's text may have been released: they are read again.
        self.unheld = true;
        Some(Plan {
            epoch: self.epoch,
            changes: UNCOMPARED,
            first: look.shift,
            target: Target {
                runs: Vec::new(),
                seq: None,
            },
            edits: Vec::new(),
            size: base.len(),
            carry: Some(carry),
        })
    }

    fn plan_whole(&mut self, base: &Text, look: &Look, end: u64) -> Option<Plan> {
        let rows = look.shift..end.clamp(look.shift, look.shift + look.total);
        let target = self.target(&rows, &[], look);
        let mut edits = vec![(0..base.len(), self.pieces(&target.runs, &rows))];
        edits.retain(|(bytes, pieces)| !bytes.is_empty() || !pieces.is_empty());
        if edits.is_empty() {
            return None;
        }
        self.unheld = true;
        Some(self.finish(edits, rows.start, target))
    }

    fn finish(&self, edits: Vec<(Range<usize>, Vec<Piece>)>, first: u64, target: Target) -> Plan {
        let size = edits
            .iter()
            .map(|(bytes, pieces)| bytes.len() + pieces.iter().map(Piece::len).sum::<usize>())
            .sum();
        Plan {
            epoch: self.epoch,
            changes: self.changes,
            first,
            target,
            edits,
            size,
            carry: None,
        }
    }

    fn changed_lines(
        &self,
        base: &Text,
        first: u64,
        rows: &Range<u64>,
        p: u64,
        edits: &mut Vec<(Range<usize>, Vec<Piece>)>,
    ) {
        let Some(text) = self.page(p).and_then(|page| page.text.as_ref()) else {
            return;
        };
        let mut run: Option<Range<u64>> = None;
        let flush = |run: Range<u64>, edits: &mut Vec<(Range<usize>, Vec<Piece>)>| {
            let bytes = line_start(base, first, run.start)..line_start(base, first, run.end);
            edits.push((bytes, vec![Piece::Lines(Arc::clone(&text.text), text.bytes(run))]));
        };
        for v in rows.clone() {
            let old = line_start(base, first, v)..line_start(base, first, v + 1);
            let new = text.text.get(text.bytes(v..v + 1)).unwrap_or("");
            if same_bytes(base, old, new) {
                if let Some(done) = run.take() {
                    flush(done, edits);
                }
            } else {
                run = Some(run.map_or(v..v + 1, |r| r.start..v + 1));
            }
        }
        if let Some(done) = run {
            flush(done, edits);
        }
    }

    /// A resize can end the plan's epoch while the change is being built.
    fn remember(&mut self, stamp: u64, plan: Plan) {
        let made = self.made;
        self.made += 1;
        let layout = Layout {
            stamp,
            epoch: plan.epoch,
            made,
            changes: plan.changes,
            seq: plan.target.seq,
            first: plan.first,
            runs: plan.target.runs,
        };
        if plan.epoch == self.epoch {
            self.layouts.push_front(layout);
            self.layouts.truncate(LAYOUTS);
        } else if carry::chain(&self.transitions, plan.epoch).is_some() {
            self.retired.push_front(layout);
            self.retired.truncate(LAYOUTS * TRANSITIONS);
        }
    }

    /// Row facts must come from the same page generation as the text.
    fn facts_read(&self, layout: &Layout, rows: &Range<u64>) -> Option<Vec<u8>> {
        let mut facts = Vec::new();
        let from = layout.runs.partition_point(|r| r.rows.end <= rows.start);
        for run in layout.runs[from..].iter().take_while(|r| r.rows.start < rows.end) {
            let Source::Page { page, generation } = run.source else {
                return None;
            };
            let page = self.page(page).filter(|p| p.generation == generation)?;
            let part = clip(&run.rows, rows);
            let at = |vrow: u64| usize::try_from(vrow.checked_sub(page.start)?).ok();
            facts.extend_from_slice(page.facts.get(at(part.start)?..at(part.end)?)?);
        }
        Some(facts)
    }
}

pub(crate) fn row_text(vt: &Backend, row: u32) -> Option<Text> {
    let mut line = String::new();
    let rows = row..row.checked_add(1)?;
    vt.read_plain_rows(rows.clone(), false, &mut line)
        .ok()
        .filter(|read| *read == 1)?;
    pad_to_cursor(&mut line, rows, vt.cursor());
    Some(Text::from(line.trim_end_matches('\n')))
}

/// The formatter trims trailing spaces. Restore them up to the cursor so copy mode
/// starts on the right cell even after a prompt ending in a space.
fn pad_to_cursor(text: &mut String, rows: Range<u32>, cursor: ScreenPoint) {
    if !rows.contains(&cursor.row) {
        return;
    }
    let start = match cursor.row - rows.start {
        0 => 0,
        n => text
            .match_indices('\n')
            .nth(n as usize - 1)
            .map_or(text.len(), |(i, _)| i + 1),
    };
    let end = text[start..].find('\n').map_or(text.len(), |i| start + i);
    let line = Text::from(&text[start..end]);
    let blanks = u32::from(cursor.col).saturating_sub(width_of(&line, 0..line.len())) as usize;
    text.insert_str(end, &" ".repeat(blanks));
}

fn fact_bits(facts: &RowFacts) -> u8 {
    (u8::from(facts.soft_wrapped) * WRAPPED)
        | (u8::from(facts.hyperlink) * LINKED)
        | (u8::from(facts.wide_wrapped) * WIDE_WRAPPED)
}

pub(crate) fn width_of(text: &Text, bytes: Range<Pos>) -> u32 {
    let col = |pos| text.to_line_col(pos, COLUMNS).1;
    col(bytes.end) - col(bytes.start)
}

/// Recover trailing blanks the formatter trimmed from a soft wrap.
pub(crate) fn wrapped_blanks(text: &Text, row: Range<Pos>, facts: u8, cols: u32) -> Option<u32> {
    let cells = cols.saturating_sub(u32::from(facts & WIDE_WRAPPED != 0));
    (facts & WRAPPED != 0).then(|| cells.saturating_sub(width_of(text, row)))
}

#[derive(Clone, Debug)]
pub(crate) struct RowsRead {
    pub(crate) cols: u32,
    first: u32,
    pub(crate) facts: Vec<u8>,
}

impl RowsRead {
    pub(crate) fn blanks(&self, text: &Text, line: u32) -> Option<u32> {
        let facts = self.facts.get(line.checked_sub(self.first)? as usize)?;
        wrapped_blanks(text, text.line_range(line), *facts, self.cols)
    }
}

fn page_rows(p: u64, look: &Look) -> Range<u64> {
    clip(&(p * PAGE..(p + 1) * PAGE), &look.rows())
}

fn row_of(vrow: u64, look: &Look) -> u32 {
    clamp_row(vrow.saturating_sub(look.shift))
}

pub(crate) fn clamp_row(v: u64) -> u32 {
    u32::try_from(v).unwrap_or(u32::MAX)
}

fn clip(a: &Range<u64>, b: &Range<u64>) -> Range<u64> {
    let start = a.start.max(b.start);
    start..a.end.min(b.end).max(start)
}

fn merge_within(ranges: &mut Vec<Range<u64>>, within: &Range<u64>) {
    for range in ranges.iter_mut() {
        *range = clip(range, within);
    }
    ranges.retain(|r| !r.is_empty());
    ranges.sort_unstable_by_key(|r| r.start);
    ranges.dedup_by(|next, kept| {
        let joins = kept.end >= next.start;
        if joins {
            kept.end = kept.end.max(next.end);
        }
        joins
    });
}

pub(crate) fn runs_push(runs: &mut Vec<Run>, run: Run) {
    if run.rows.is_empty() {
        return;
    }
    match runs.last_mut() {
        Some(last) if last.source == run.source && last.rows.end == run.rows.start => {
            last.rows.end = run.rows.end
        }
        _ => runs.push(run),
    }
}

/// `held` must be sorted, disjoint and inside `segment`.
fn push_segment(
    runs: &mut Vec<Run>,
    segment: &Range<u64>,
    held: &[Range<u64>],
    source: Source,
    base: &[Run],
) {
    let mut at = segment.start;
    for range in held {
        push_unread(runs, &(at..range.start), base);
        runs_push(
            runs,
            Run {
                rows: range.clone(),
                source,
            },
        );
        at = range.end;
    }
    push_unread(runs, &(at..segment.end), base);
}

fn push_unread(runs: &mut Vec<Run>, rows: &Range<u64>, base: &[Run]) {
    let mut at = rows.start;
    let carried = base
        .iter()
        .take_while(|r| r.rows.start < rows.end)
        .filter(|r| r.source == Source::Carried)
        .map(|r| clip(&r.rows, rows))
        .filter(|r| !r.is_empty());
    for range in carried {
        let blank = Run {
            rows: at..range.start,
            source: Source::Blank,
        };
        at = range.end;
        runs_push(runs, blank);
        runs_push(
            runs,
            Run {
                rows: range,
                source: Source::Carried,
            },
        );
    }
    let blank = Run {
        rows: at..rows.end,
        source: Source::Blank,
    };
    runs_push(runs, blank);
}

fn differences(base: &[Run], target: &[Run]) -> Vec<(Range<u64>, Option<Source>, Source)> {
    let mut out: Vec<(Range<u64>, Option<Source>, Source)> = Vec::new();
    let mut b = base.iter().peekable();
    for run in target {
        let mut at = run.rows.start;
        while at < run.rows.end {
            while b.peek().is_some_and(|r| r.rows.end <= at) {
                b.next();
            }
            let (old, until) = match b.peek() {
                Some(r) if r.rows.start <= at => (Some(r.source), r.rows.end.min(run.rows.end)),
                Some(r) => (None, r.rows.start.min(run.rows.end)),
                None => (None, run.rows.end),
            };
            if old != Some(run.source) {
                match out.last_mut() {
                    Some((last, was, now)) if last.end == at && *was == old && *now == run.source => {
                        last.end = until
                    }
                    _ => out.push((at..until, old, run.source)),
                }
            }
            at = until;
        }
    }
    out
}

fn same_bytes(text: &Text, range: Range<usize>, new: &str) -> bool {
    if range.len() != new.len() {
        return false;
    }
    let mut rest = new.as_bytes();
    for chunk in text.chunks(range) {
        let Some((head, tail)) = rest.split_at_checked(chunk.len()) else {
            return false;
        };
        if head != chunk.as_bytes() {
            return false;
        }
        rest = tail;
    }
    rest.is_empty()
}

fn line_start(text: &Text, first: u64, vrow: u64) -> usize {
    match u32::try_from(vrow.saturating_sub(first)) {
        Ok(line) => text.line_range(line).start,
        Err(_) => text.len(),
    }
}

impl TermText {
    pub fn new(shared: Arc<TerminalShared>) -> Arc<TermText> {
        Arc::new(TermText {
            shared,
            cache: Mutex::new(Cache::default()),
            pending: Mutex::new(Pending::default()),
            held: Mutex::new(false),
            released: Condvar::new(),
        })
    }

    pub fn shared(&self) -> &Arc<TerminalShared> {
        &self.shared
    }

    /// Lower bound on row freshness, or `None` for gaps or an unknown layout.
    pub fn materialized_seq(&self, text: &Text) -> Option<u64> {
        self.cache.lock().layout(text)?.seq
    }

    /// The place is available only for layouts in the current epoch.
    pub(crate) fn with_engine<R>(&self, text: &Text, f: impl FnOnce(&mut Backend, Option<Place>) -> R) -> R {
        self.with_look(text, |vt, _, place| f(vt, place))
    }

    pub(crate) fn with_look<R>(
        &self,
        text: &Text,
        f: impl FnOnce(&mut Backend, &Look, Option<Place>) -> R,
    ) -> R {
        let mut cache = self.cache.lock();
        let (seq, pulled) = (self.shared.content_seq(), self.shared.pulled_back());
        self.shared.with_backend(|vt| {
            let look = cache.look(vt, seq, pulled);
            let place = cache.layout(text).map(|layout| Place {
                first: layout.first,
                lines: layout.end() - layout.first,
                look,
            });
            f(vt, &look, place)
        })
    }

    /// Unlike a place, an anchor follows recorded reflows.
    pub(crate) fn with_anchor<R>(
        &self,
        text: &Text,
        f: impl FnOnce(&mut Backend, &Look, Option<Anchored<'_>>) -> R,
    ) -> R {
        let mut cache = self.cache.lock();
        let (seq, pulled) = (self.shared.content_seq(), self.shared.pulled_back());
        self.shared.with_backend(|vt| {
            let look = cache.look(vt, seq, pulled);
            f(vt, &look, cache.anchor(text, look))
        })
    }

    /// Map cells through pruning and recorded reflows while the engine is locked.
    pub(crate) fn with_cells<R>(&self, f: impl FnOnce(&mut Backend, &CellNow<'_>) -> R) -> R {
        let mut cache = self.cache.lock();
        let (seq, pulled) = (self.shared.content_seq(), self.shared.pulled_back());
        self.shared.with_backend(|vt| {
            let look = cache.look(vt, seq, pulled);
            let now = |at: ScreenPoint, layout: RowLayout| {
                let chain: &[Arc<Transition>] = if layout.epoch == look.epoch {
                    &[]
                } else {
                    carry::chain(&cache.transitions, layout.epoch)?
                };
                let cols = chain.first().map_or(cache.cols, |t| t.map.old_cols());
                let last = cols.saturating_sub(1);
                let vrow = u64::from(at.row) + layout.shift;
                let (Carried::At(vrow, col), clamped) = carry::forward(chain, vrow, at.col.min(last)) else {
                    return None;
                };
                let row = vrow.checked_sub(look.shift).filter(|row| *row < look.total)?;
                Some(Named {
                    past: at.col > last || clamped,
                    ..Named::at(ScreenPoint {
                        row: clamp_row(row),
                        col,
                    })
                })
            };
            f(vt, &now)
        })
    }

    pub(crate) fn set_copy(&self, active: bool) {
        let mut cache = self.cache.lock();
        cache.copy = active;
        if !active {
            cache.forget_transitions();
        }
    }

    /// Record the reflow under the same lock that moves the rows, before readers see them.
    /// A failed resize invalidates all layouts.
    pub(crate) fn resize(&self, size: TermSize, effects: &mut Effects) -> Result<(Duration, u64), VtError> {
        let mut cache = self.cache.lock();
        self.shared.with_backend(|vt| {
            let before = cache.look(vt, self.shared.content_seq(), self.shared.pulled_back());
            let started = Instant::now();
            let resized = if cache.copy {
                vt.resize_mapped(size, effects).map(Some)
            } else {
                vt.resize(size, effects).map(|()| None)
            };
            let took = started.elapsed();
            let map = resized.inspect_err(|_| {
                let (screen, cols) = (vt.screen(), vt.size().cols);
                cache.restart(vt, screen, cols);
            })?;
            let history = vt.scrollbar().total.saturating_sub(u64::from(vt.size().rows));
            let pulled = before.history.saturating_sub(history);
            self.shared.note_pulled_back(pulled);
            let seen = (self.shared.content_seq(), self.shared.pulled_back());
            cache.look_after_resize(vt, &before, map, seen);
            Ok((took, pulled))
        })
    }

    fn wait_until_released(&self) {
        let mut held = self.held.lock();
        self.released.wait_while(&mut held, |held| *held);
    }

    pub(crate) fn rows_read(&self, text: &Text, lines: Range<u32>) -> Option<RowsRead> {
        let cache = self.cache.lock();
        let layout = cache.layout(text)?;
        let rows = layout.first + u64::from(lines.start)..layout.first + u64::from(lines.end);
        let facts = cache.facts_read(layout, &clip(&rows, &(layout.first..layout.end())))?;
        Some(RowsRead {
            cols: u32::from(cache.cols),
            first: lines.start,
            facts,
        })
    }

    fn look(&self, cache: &mut Cache) -> Look {
        let (seq, pulled) = (self.shared.content_seq(), self.shared.pulled_back());
        self.shared.with_backend(|vt| cache.look(vt, seq, pulled))
    }

    pub(crate) fn row_layout(&self) -> RowLayout {
        self.look(&mut self.cache.lock()).row_layout()
    }

    pub(crate) fn wanted(&self, base: &Text, want: &Want) -> Range<u64> {
        let mut cache = self.cache.lock();
        let look = self.look(&mut cache);
        cache.wanted(base, want, &look)
    }

    fn wanted_pages(&self, base: &Text, want: &Want) -> (Range<u64>, Vec<u64>) {
        let mut cache = self.cache.lock();
        let look = self.look(&mut cache);
        let rows = cache.wanted(base, want, &look);
        let pages = cache.stale(&rows, &look);
        (rows, pages)
    }

    fn stale_pages(&self, rows: &Range<u64>) -> Vec<u64> {
        let mut cache = self.cache.lock();
        let look = self.look(&mut cache);
        cache.stale(rows, &look)
    }

    fn unread(&self, rows: &Range<u64>) -> Option<Range<u64>> {
        let pages = self.stale_pages(rows);
        let (first, last) = (pages.first()?, pages.last()?);
        Some(clip(&(first * PAGE..(last + 1) * PAGE), rows))
    }

    /// Give each page one turn so continuous output cannot prolong the read indefinitely.
    fn read(&self, rows: &Range<u64>, deadline: Option<Instant>, cancel: Option<&CancelToken>) -> Reading {
        self.read_pages(self.stale_pages(rows), deadline, cancel)
    }

    fn read_pages(
        &self,
        pages: Vec<u64>,
        deadline: Option<Instant>,
        cancel: Option<&CancelToken>,
    ) -> Reading {
        let mut reading = Reading {
            read: false,
            complete: true,
        };
        for p in pages {
            if deadline.is_some_and(|d| Instant::now() >= d) || cancel.is_some_and(CancelToken::is_cancelled)
            {
                reading.complete = false;
                break;
            }
            let page = self.read_one(p, deadline);
            reading.read |= page.read;
            reading.complete &= page.complete;
            if !page.complete {
                break;
            }
        }
        if reading.read {
            // The pacer compresses the pages these reads restored once reads stop.
            pty_handler::after_reads(&self.shared);
        }
        reading
    }

    /// Each successful hold adds at least one row. The core leaves long reads to the pool.
    fn read_one(&self, p: u64, deadline: Option<Instant>) -> Reading {
        let mut result = Reading {
            read: false,
            complete: false,
        };
        let holds = if deadline.is_some() {
            PAGE_HOLDS
        } else {
            PAGE_ROWS as usize
        };
        for _ in 0..holds {
            if deadline.is_some_and(|d| Instant::now() >= d) {
                break;
            }
            let mut cache = self.cache.lock();
            let (seq, pulled) = (self.shared.content_seq(), self.shared.pulled_back());
            let progress = self.shared.with_backend(|vt| {
                let look = cache.look(vt, seq, pulled);
                if !cache.needs(p, &look) {
                    result.complete = true;
                    return Ok(false);
                }
                let read = cache.read_page(vt, &look, p, result.read)?;
                let range = page_rows(p, &look);
                result.complete = cache
                    .page(p)
                    .is_some_and(|page| page.start <= range.start && page.end() >= range.end);
                Ok::<_, VtError>(read)
            });
            if !matches!(progress, Ok(true)) {
                break;
            }
            result.read = true;
            if result.complete {
                break;
            }
        }
        result
    }

    fn plan(&self, base: &Text, end: u64, shown: bool) -> Option<Plan> {
        let mut cache = self.cache.lock();
        let look = self.look(&mut cache);
        cache.plan(base, &look, end, shown)
    }

    fn prepare(&self, mut plan: Plan, base: &Text, at: Version) -> PreparedChange {
        let prepared = plan.build(base, at);
        self.cache.lock().remember(prepared.result.stamp(), plan);
        prepared
    }

    fn change(&self, base: &Text, at: Version, end: u64) -> Option<PreparedChange> {
        let plan = self.plan(base, end, true)?;
        Some(self.prepare_all(plan, base, at, end))
    }

    /// After carrying the text across a reflow, plan again for any rows still missing.
    fn prepare_all(&self, plan: Plan, base: &Text, at: Version, end: u64) -> PreparedChange {
        let mut carried = plan.carry.is_some();
        let mut made = self.prepare(plan, base, at);
        for _ in 0..=TRANSITIONS {
            let Some(plan) = carried.then(|| self.plan(&made.result, end, false)).flatten() else {
                break;
            };
            carried = plan.carry.is_some();
            let next = self.prepare(plan, &made.result, at);
            made = PreparedChange {
                base: at,
                changes: made.changes.compose(&next.changes),
                inverse: next.inverse.compose(&made.inverse),
                result: next.result,
            };
        }
        made
    }

    #[cfg(test)]
    #[cfg(feature = "ghostty")]
    pub(crate) fn carried(&self, base: &Text) -> Option<PreparedChange> {
        let plan = self.plan(base, 0, true).filter(|plan| plan.carry.is_some())?;
        Some(self.prepare(plan, base, Version::default()))
    }

    fn unchanged(base: &Text, at: Version) -> PreparedChange {
        PreparedChange {
            base: at,
            changes: ChangeSet::empty(base.len()),
            inverse: ChangeSet::empty(base.len()),
            result: base.clone(),
        }
    }
}

impl ExternalText for TermText {
    fn content_seq(&self) -> u64 {
        self.shared.content_seq()
    }

    fn materialize(
        &self,
        base: &Text,
        at: Version,
        rows: Option<Range<u32>>,
        cancel: &CancelToken,
    ) -> PreparedChange {
        self.wait_until_released();
        let want = rows.map_or(Want::All, Want::Lines);
        let wanted = self.wanted(base, &want);
        let reading = self.read(&wanted, None, Some(cancel));
        let end = if want == Want::All && reading.complete {
            // The rows that came during the reads: one more pass, so the text ends where the terminal did.
            let since = self.wanted(base, &Want::All);
            self.read(&since, None, Some(cancel));
            since.end
        } else {
            wanted.end
        };
        self.change(base, at, end)
            .unwrap_or_else(|| TermText::unchanged(base, at))
    }
}

impl Drop for TermText {
    fn drop(&mut self) {
        if let Some(anchor) = self.cache.get_mut().anchor.take() {
            self.shared.with_backend(|vt| vt.untrack(anchor.id));
        }
    }
}

fn signed(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

/// Pause CPU pool builds for tests while core refreshes continue.
#[doc(hidden)]
pub fn hold_builds(text: &Arc<TermText>) -> HeldBuilds {
    *text.held.lock() = true;
    HeldBuilds(Arc::clone(text))
}

#[doc(hidden)]
pub struct HeldBuilds(Arc<TermText>);

impl Drop for HeldBuilds {
    fn drop(&mut self) {
        *self.0.held.lock() = false;
        self.0.released.notify_all();
    }
}

/// A restarted program has a new record and needs a new materializer.
pub(crate) fn current(ed: &mut Editor, b: BufferId) -> Option<Arc<TermText>> {
    let shared = manager::terminal(ed, b)?;
    let buffer = ed.buffers.get_mut(b)?;
    if let Some(text) = buffer.ext.get::<Arc<TermText>>()
        && Arc::ptr_eq(&text.shared, &shared)
    {
        return Some(Arc::clone(text));
    }
    let text = TermText::new(shared);
    text.shared.set_text(&text);
    buffer.ext.insert(Arc::clone(&text));
    buffer.ext.insert(Arc::clone(&text) as Arc<dyn ExternalText>);
    Some(text)
}

pub(crate) fn of(ed: &Editor, b: BufferId) -> Option<Arc<TermText>> {
    ed.buffers.get(b)?.ext.get::<Arc<TermText>>().cloned()
}

pub(crate) fn flushed_buffer(ed: &mut Editor, b: BufferId) -> Option<&Buffer> {
    ed.flush(b);
    ed.buffers.get(b)
}

fn source(ed: &mut Editor, b: BufferId, text: &Arc<TermText>) -> Option<(Text, Version)> {
    if of(ed, b).is_none_or(|t| !Arc::ptr_eq(&t, text)) {
        return None;
    }
    flushed_buffer(ed, b).map(|buf| (buf.text().clone(), buf.version()))
}

/// Returns true only if the core finished the refresh itself. The CPU pool handles
/// unfinished reads and large changes.
pub(crate) fn refresh(cx: &mut Cx<'_>, b: BufferId, want: &Want, budget: Duration) -> bool {
    let Some(text) = current(cx.editor(), b) else {
        return false;
    };
    let Some((mut base, mut at)) = source(cx.editor(), b, &text) else {
        return false;
    };
    let (rows, pages) = text.wanted_pages(&base, want);
    let reading = text.read_pages(pages, Some(Instant::now() + budget), None);
    let mut complete = reading.complete;
    // A text of an ended epoch is carried into the current one, then brought up to the rows read.
    for _ in 0..=TRANSITIONS {
        let Some(plan) = text.plan(&base, rows.end, true) else {
            break;
        };
        if plan.large() {
            build_off_core(cx, b, &text, plan, (base, at), rows.end);
            complete = false;
            break;
        }
        let carried = plan.carry.is_some();
        if !apply(cx, b, text.prepare(plan, &base, at)) {
            complete = false;
            break;
        }
        let Some(next) = source(cx.editor(), b, &text).filter(|_| carried) else {
            break;
        };
        (base, at) = next;
    }
    if !reading.complete {
        continue_off_core(cx, b, &text, [(Span { rows, forward: false }, true)]);
    }
    complete
}

/// Fill in the search direction first, then cover the other side.
pub(crate) fn fill(cx: &mut Cx<'_>, b: BufferId, from: Option<u32>, forward: bool) {
    let ed = cx.editor();
    let Some(text) = current(ed, b) else {
        return;
    };
    let Some(base) = ed.buffers.get(b).map(|buf| buf.text().clone()) else {
        return;
    };
    let all = text.wanted(&base, &Want::All);
    let Some(rows) = text.unread(&all) else {
        return;
    };
    let at = from
        .map_or(rows.end, |row| {
            text.wanted(&base, &Want::Rows(row..row + 1)).start
        })
        .clamp(rows.start, rows.end);
    let before = Span {
        rows: rows.start..at,
        forward: false,
    };
    let after = Span {
        rows: at..rows.end,
        forward: true,
    };
    let spans = if forward { [after, before] } else { [before, after] };
    continue_off_core(cx, b, &text, spans.map(|span| (span, false)));
}

/// Typed keys wait for these batches. Check the budget between batches and leave the rest to [`fill`].
pub(crate) async fn read_towards(
    core: &AsyncCx,
    b: BufferId,
    from: u32,
    forward: bool,
    budget: Duration,
) -> Result<(), CmdError> {
    let (text, mut span) = core
        .update(|cx| {
            let ed = cx.editor();
            let text = current(ed, b)?;
            let (base, _) = source(ed, b, &text)?;
            let all = text.wanted(&base, &Want::All);
            let at = text
                .wanted(&base, &Want::Rows(from..from + 1))
                .start
                .clamp(all.start, all.end);
            let rows = if forward { at..all.end } else { all.start..at };
            Some((text, Span { rows, forward }))
        })?
        .ok_or_else(manager::not_terminal)?;
    let deadline = Instant::now() + budget;
    while Instant::now() < deadline
        && let Some(batch) = span.take_batch()
    {
        let job = Job {
            end: batch.end,
            read: vec![batch],
            held: None,
        };
        off_core(core, b, &text, job, Prio::Interactive, &CancelToken::detached()).await?;
    }
    core.update(|cx| fill(cx, b, Some(from), forward))?;
    Ok(())
}

/// `rows` are virtual. Failure to apply the change aborts the read.
pub(crate) async fn read_off_core(
    core: &AsyncCx,
    b: BufferId,
    text: &Arc<TermText>,
    rows: Vec<Range<u64>>,
) -> Result<(), CmdError> {
    read_cancellable(core, b, text, rows, &CancelToken::detached()).await
}

pub(crate) async fn read_cancellable(
    core: &AsyncCx,
    b: BufferId,
    text: &Arc<TermText>,
    rows: Vec<Range<u64>>,
    cancel: &CancelToken,
) -> Result<(), CmdError> {
    let end = rows.iter().map(|r| r.end).max().unwrap_or(0);
    let job = Job {
        read: rows,
        end,
        held: None,
    };
    off_core(core, b, text, job, Prio::Background, cancel).await
}

fn continue_off_core(
    cx: &mut Cx<'_>,
    b: BufferId,
    text: &Arc<TermText>,
    spans: impl IntoIterator<Item = (Span, bool)>,
) {
    {
        let mut pending = text.pending.lock();
        for (span, urgent) in spans {
            if span.rows.is_empty() {
                continue;
            }
            if urgent {
                pending.urgent.push_back(span);
            } else {
                pending.later.push_back(span);
            }
        }
        if pending.running || (pending.urgent.is_empty() && pending.later.is_empty()) {
            return;
        }
        pending.running = true;
    }
    let text = Arc::clone(text);
    cx.spawn(TaskScope::Detached, "terminal.materialize", move |core| {
        Box::pin(async move { continuation(&core, b, &text).await })
    });
}

async fn continuation(core: &AsyncCx, b: BufferId, text: &Arc<TermText>) {
    loop {
        let next = {
            let mut pending = text.pending.lock();
            let next = pending.next();
            pending.running = next.is_some();
            next
        };
        let Some((mut span, urgent)) = next else {
            return;
        };
        while let Some(batch) = span.take_batch() {
            let job = Job {
                end: batch.end,
                read: vec![batch],
                held: None,
            };
            if off_core(core, b, text, job, Prio::Interactive, &CancelToken::detached())
                .await
                .is_err()
            {
                let mut pending = text.pending.lock();
                pending.urgent.clear();
                pending.later.clear();
                pending.running = false;
                return;
            }
            let mut pending = text.pending.lock();
            if !pending.urgent.is_empty() && !span.rows.is_empty() {
                // A refresh left rows meanwhile: they go first, the rest of this span after them.
                if urgent {
                    pending.urgent.push_back(span);
                } else {
                    pending.later.push_front(span);
                }
                break;
            }
        }
    }
}

fn build_off_core(
    cx: &mut Cx<'_>,
    b: BufferId,
    text: &Arc<TermText>,
    plan: Plan,
    base: (Text, Version),
    end: u64,
) {
    let end = plan.target.runs.last().map_or(end, |r| r.rows.end);
    {
        let mut pending = text.pending.lock();
        if !pending.begin_build(plan.epoch, end) {
            return;
        }
    }
    let job = Job {
        read: Vec::new(),
        end,
        held: Some((plan, base)),
    };
    let text = Arc::clone(text);
    cx.spawn(TaskScope::Detached, "terminal.materialize", move |core| {
        Box::pin(async move {
            let mut next = job;
            loop {
                let _built =
                    off_core(&core, b, &text, next, Prio::Interactive, &CancelToken::detached()).await;
                let mut pending = text.pending.lock();
                let Some((_, end)) = pending
                    .rebuild
                    .take()
                    .filter(|(epoch, _)| *epoch == text.cache.lock().epoch)
                else {
                    pending.building = false;
                    break;
                };
                next = Job {
                    read: Vec::new(),
                    end,
                    held: None,
                };
            }
        })
    });
}

struct Job {
    /// The virtual rows to read first (a retry reads nothing).
    read: Vec<Range<u64>>,
    end: u64,
    held: Option<(Plan, (Text, Version))>,
}

/// A stale change needs a new plan against the latest buffer, but the read rows are cached.
/// A read succeeds only when the current buffer already has the text or accepts the change.
async fn off_core(
    core: &AsyncCx,
    b: BufferId,
    text: &Arc<TermText>,
    mut job: Job,
    prio: Prio,
    cancel: &CancelToken,
) -> Result<(), CmdError> {
    for _ in 0..ATTEMPTS {
        cancel.check()?;
        let (base, at, plan) = match job.held.take() {
            Some((plan, (base, at))) => (base, at, Some(plan)),
            None => match core.update(|cx| source(cx.editor(), b, text)) {
                Ok(Some((base, at))) => (base, at, None),
                _ => return Err(manager::not_terminal()),
            },
        };
        let reader = Arc::clone(text);
        let (read, end) = (std::mem::take(&mut job.read), job.end);
        let made = core
            .services()
            .cpu
            .run(prio, cancel.clone(), move |tok| {
                reader.wait_until_released();
                for rows in &read {
                    if !reader.read(rows, None, Some(tok)).complete {
                        tok.check()?;
                        return Err(CmdError::user("The terminal could not be read"));
                    }
                }
                tok.check()?;
                Ok(match plan {
                    Some(plan) => Some(reader.prepare_all(plan, &base, at, end)),
                    None => reader.change(&base, at, end),
                })
            })
            .await??;
        cancel.check()?;
        let done = core.update(|cx| match made {
            Some(prepared) => applied(cx, b, text, prepared),
            None => source(cx.editor(), b, text).map(|(_, version)| version == at),
        })?;
        if done.ok_or_else(manager::not_terminal)? {
            return Ok(());
        }
    }
    Err(CmdError::user("Terminal text changed during the read"))
}

fn applied(cx: &mut Cx<'_>, b: BufferId, text: &Arc<TermText>, prepared: PreparedChange) -> Option<bool> {
    of(cx.editor(), b).filter(|t| Arc::ptr_eq(t, text))?;
    Some(apply(cx, b, prepared))
}

/// The `external::apply` hook keeps copy mode selections on their cells.
fn apply(cx: &mut Cx<'_>, b: BufferId, prepared: PreparedChange) -> bool {
    matches!(external::apply(cx, b, prepared), Ok(Some(_)))
}

/// On restart, attach the new record when its first event arrives.
fn became_terminal(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let Some(Value::Handle(Handle::Buffer(b))) = args.first() else {
        return Ok(Value::Nil);
    };
    let ed = cx.editor();
    let fresh = ed
        .buffers
        .get(*b)
        .is_some_and(|buf| buf.ext.get::<SetUp>().is_none());
    if fresh && current(ed, *b).is_some() {
        if let Some(buffer) = cx.editor().buffers.get_mut(*b) {
            buffer.ext.insert(SetUp);
        }
        unwrapped(cx, *b);
        let listener: TermListener = Rc::new(|cx: &mut Cx<'_>, b: BufferId, event: &TermEvent| {
            if matches!(event, TermEvent::Output { .. } | TermEvent::Exited(_)) {
                current(cx.editor(), b);
            }
        });
        // Attaching the materializer above established that this is a terminal buffer.
        let _subscribed: Result<SubId, CmdError> = manager::subscribe(cx, *b, listener);
    }
    Ok(Value::Nil)
}

struct SetUp;

/// Copy mode moves by terminal row, so each row must occupy one visual line.
fn unwrapped(cx: &mut Cx<'_>, b: BufferId) {
    let ed = cx.editor();
    if let Some(buffer) = ed.buffers.get_mut(b) {
        buffer.flags.insert(BufferFlags::NO_LINE_NUMBERS);
    }
    let Some(option) = ed.reg.options.id(TRUNCATE_LINES.name) else {
        return;
    };
    let request = SetRequest {
        option,
        scope: OptScope::Buffer(b),
        value: Some(Value::Bool(true)),
        source: Provenance::Session,
    };
    // The core defines this as a boolean option that accepts buffer-local values.
    let _set = store::set_now(cx, request);
}

pub(crate) type EventFn = fn(&mut Cx<'_>, &[Value]) -> Result<Value, CmdError>;

/// Use `every` for events outside mode scope, such as `buffer.killed`.
pub(crate) fn on_terminals(reg: &mut Registrar<'_>, kind: EventKind, every: bool, run: EventFn) {
    let owner = reg.unit();
    let (scope, opts) = if every {
        let opts = SubOptions {
            kinds: Some(BufferKinds::TERMINAL),
            about: None,
        };
        (Scope::Global, opts)
    } else {
        (Scope::ModeNamed(Arc::from(TERM_MODE)), SubOptions::default())
    };
    subscribe_with(
        reg,
        Subscription {
            id: SubId::default(),
            kind,
            priority: 0,
            scope,
            once: false,
            is_async: false,
            callback: Callback::Rust(Rc::new(run)),
            owner,
        },
        opts,
    );
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    on_terminals(reg, EventKind::BufferModeChanged, false, became_terminal);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(rows: Range<u64>, page: u64, generation: u64) -> Run {
        Run {
            rows,
            source: Source::Page { page, generation },
        }
    }

    fn page(generation: u64, start: u64, rows: u32, text: bool) -> Option<Page> {
        let lines: String = (0..rows).map(|i| format!("{}\n", start + u64::from(i))).collect();
        Some(Page {
            generation,
            start,
            facts: vec![0; rows as usize],
            text: text.then(|| PageText::of(start, &lines, rows)),
            stable: true,
            seq: 0,
        })
    }

    fn look(total: u64) -> Look {
        Look {
            epoch: 0,
            shift: 0,
            total,
            history: total,
            pulled: 0,
            seq: 1,
        }
    }

    #[test]
    fn a_read_rejected_at_every_version_reports_failure() {
        use futures_util::FutureExt;
        use ned_app::headless::{Harness, HarnessOpts};
        let mut h = Harness::new(HarnessOpts::default()).expect("editor");
        let core = h.core().clone();
        let shared = crate::record::tests::terminal(
            h.services_runtime().handle().clone(),
            ned_core::term::TermWaker::inert(),
        );
        let text = TermText::new(shared);
        let b = h.update(|cx| {
            let ed = cx.editor();
            let b = ed.buffers.by_name("scratch").expect("scratch");
            ed.buffers.get_mut(b).unwrap().ext.insert(Arc::clone(&text));
            b
        });
        let budget = core.services().cpu.budget();
        let mut read = Box::pin(read_off_core(&core, b, &text, std::iter::once(0..1).collect()));
        for _ in 0..ATTEMPTS {
            // Pause each worker after it snapshots the version. Edit before accepting its result.
            {
                let _permits: Vec<_> = std::iter::from_fn(|| budget.try_acquire(Prio::Background)).collect();
                let _entered = h.services_runtime().enter();
                assert!(read.as_mut().now_or_never().is_none());
            }
            h.update(|cx| cx.edit(b).unwrap().insert(0, "x").unwrap());
            h.settle();
        }
        assert!(read.now_or_never().expect("last worker finished").is_err());
        assert_eq!(h.buffer("scratch"), "x".repeat(ATTEMPTS));
    }

    #[test]
    fn planning_a_long_history_stays_linear() {
        let mut cache = Cache::default();
        let pages = 2000u64;
        let rows = u32::try_from(PAGE).expect("a page");
        let mut runs = Vec::new();
        for p in 0..pages {
            cache.pages.push_back(page(p, p * PAGE, rows, false));
            runs.push(run(p * PAGE..(p + 1) * PAGE, p, p));
        }
        let lines: String = (0..pages * PAGE).map(|_| "\n").collect();
        let base = Text::from(lines.as_str());
        cache.layouts.push_front(Layout {
            stamp: base.stamp(),
            epoch: 0,
            made: 0,
            changes: 0,
            seq: Some(1),
            first: 0,
            runs: runs.clone(),
        });
        let look = look(pages * PAGE);
        let started = Instant::now();
        assert!(
            cache.plan(&base, &look, pages * PAGE, true).is_none(),
            "nothing changed"
        );
        cache.changes += 1;
        assert!(
            cache.plan(&base, &look, pages * PAGE, true).is_none(),
            "nothing to edit"
        );
        assert_eq!(cache.target(&(0..pages * PAGE), &runs, &look).runs, runs);
        assert!(
            started.elapsed() < Duration::from_millis(250),
            "a quadratic plan of {pages} pages takes seconds"
        );
    }

    #[test]
    fn rows_pulled_back_onto_the_screen_are_read_again() {
        let mut cache = Cache::default();
        let rows = u32::try_from(PAGE).expect("a page");
        cache.pages.push_back(page(1, 0, rows, true));
        cache.pages.push_back(page(2, PAGE, rows, true));
        (cache.rows, cache.history_end) = (24, 2 * PAGE);
        let seq = 7;
        cache.pulled_back(24, 2 * PAGE, 0);
        assert!(
            cache.pages.iter().flatten().all(|p| p.fresh(seq)),
            "nothing moved"
        );
        cache.pulled_back(40, 2 * PAGE - 16, 0);
        let fresh: Vec<bool> = cache.pages.iter().flatten().map(|p| p.fresh(seq)).collect();
        assert_eq!(
            fresh,
            vec![true, false],
            "the page the taller grid reaches is stale"
        );
        cache.pages[1] = page(3, PAGE, rows, true);
        (cache.rows, cache.history_end) = (24, 2 * PAGE + 4);
        cache.pulled_back(30, 2 * PAGE + 4, 0);
        assert!(
            !cache.pages[1].as_ref().is_some_and(|p| p.fresh(seq)),
            "a grid that grew counts even when output made up for it"
        );
        cache.pages[1] = page(4, PAGE, rows, true);
        (cache.rows, cache.history_end) = (24, 2 * PAGE + 4);
        cache.pulled_back(24, 2 * PAGE + 10, 0);
        assert!(
            cache.pages.iter().flatten().all(|p| p.fresh(seq)),
            "the same grid with more history: nothing came back"
        );
        cache.pulled_back(24, 2 * PAGE + 10, 16);
        let fresh: Vec<bool> = cache.pages.iter().flatten().map(|p| p.fresh(seq)).collect();
        assert_eq!(
            fresh,
            vec![true, false],
            "a grid that grew and shrank again between two looks: the rows its resizes pulled back"
        );
    }

    #[test]
    fn places_map_lines_to_rows_through_pruning() {
        let look = Look {
            epoch: 1,
            shift: 10,
            total: 50,
            history: 26,
            pulled: 0,
            seq: 0,
        };
        let place = Place {
            first: 6,
            lines: 60,
            look,
        };
        assert_eq!(place.row(3), None, "a pruned line has no row");
        assert_eq!(place.row(4), Some(0));
        assert_eq!(place.line(0), Some(4));
        assert_eq!(place.row(54), None, "the text reaches past the rows that exist");
        assert_eq!(place.lines_showing(0..10), Some(4..14));
        assert_eq!(place.lines_showing(70..80), None);
    }
}
