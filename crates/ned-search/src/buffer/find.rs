// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Resumable rope search. Windows bound match starts, but include enough following text
//! to find the same matches as a whole-buffer search. Backward windows double so the cost
//! tracks the distance to the match.
//! Buffers retain CRLF, so both engines must treat the pair as one break for `^` and `$`.

use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use ned_base::{CancelToken, CpuBudget, CpuPool, ErrorKind, Kinded, Pos, Prio};
use ned_text::Text;
use parking_lot::Mutex;
use regex_cursor::engines::meta::{Cache, Config as MetaConfig, Regex as RopeRegex};
use regex_cursor::regex_automata::util::captures::Captures;
use regex_cursor::regex_automata::util::syntax::Config;
use regex_cursor::regex_automata::{Anchored, PatternID};
use regex_cursor::{Input, RopeyCursor};

use super::fancy_lines::{FancyLines, Hay, Window, line_end};
use super::guard::{Guard, GuardedCursor, Halt, Stop};
use crate::regex::{Engine, Origin, Pattern, RegexError, utf8_width};

const WINDOW: usize = 64 << 10;
const MAX_WINDOW: usize = 16 << 20;
const FIRST_ITERATION_WINDOW: usize = 1 << 20;
const MAX_THREADS: usize = 8;

/// Segments of a parallel continuation per thread: a match found early leaves the later ones unsearched.
const SEGMENTS_PER_THREAD: usize = 4;
const MIN_SEGMENT: usize = 1 << 20;

type SegmentResult = Mutex<Option<Result<Option<Hit>, SearchError>>>;

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SearchError {
    /// Hitting the backtrack limit leaves the search undecided. Never report a miss.
    #[error(transparent)]
    Regex(#[from] RegexError),
    #[error("search cancelled")]
    Cancelled,
}

impl Kinded for SearchError {
    fn kind(&self) -> ErrorKind {
        match self {
            SearchError::Regex(e) => e.kind(),
            SearchError::Cancelled => ErrorKind::Cancelled,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Direction {
    /// The leftmost match starting at or after the point.
    Forward,
    /// The match starting closest before the point and ending by it.
    Backward,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StepLimit {
    /// Bytes of start positions covered.
    pub bytes: usize,
    pub time: Duration,
}

/// Leave room in the 1 ms keystroke budget for scheduling and up to 0.15 ms of overrun.
const KEY_BUDGET: Duration = Duration::from_micros(700);

/// The least time a keystroke step searches, however long compiling its pattern took.
const KEY_FLOOR: Duration = Duration::from_micros(100);

impl StepLimit {
    pub const KEYSTROKE: StepLimit = StepLimit {
        bytes: 4 << 20,
        time: KEY_BUDGET,
    };

    pub fn keystroke(key: Instant) -> StepLimit {
        StepLimit {
            bytes: 4 << 20,
            time: KEY_BUDGET.saturating_sub(key.elapsed()).max(KEY_FLOOR),
        }
    }

    pub const SLICE: StepLimit = StepLimit {
        bytes: 8 << 20,
        time: Duration::from_millis(5),
    };
}

/// Captures can depend on surrounding text seen by assertions or atomic groups.
/// They cannot be recovered from the matched text alone.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Match {
    pub range: Range<Pos>,
    /// The groups by index (0 is the whole match), empty without [`Searcher::with_groups`].
    pub groups: Vec<Option<Range<Pos>>>,
}

impl Match {
    pub(crate) fn plain(range: Range<Pos>) -> Match {
        Match {
            range,
            groups: Vec::new(),
        }
    }

    fn captured(captures: &Captures) -> Option<Match> {
        Some(Match {
            range: captures.get_match()?.range(),
            groups: captures.iter().map(|g| g.map(|s| s.range())).collect(),
        })
    }

    pub(crate) fn after(mut self, base: Pos) -> Match {
        if base != 0 {
            self.range = base + self.range.start..base + self.range.end;
            for group in self.groups.iter_mut().flatten() {
                *group = base + group.start..base + group.end;
            }
        }
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Hit {
    pub range: Range<Pos>,
    pub groups: Vec<Option<Range<Pos>>>,
    pub wrapped: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Progress {
    Found(Hit),
    NotFound,
    Pending,
}

#[derive(Debug)]
pub enum Step {
    Found(Hit),
    NotFound,
    Continue(Search),
}

#[derive(Clone, Debug)]
pub struct Searcher {
    inner: Arc<Inner>,
    groups: bool,
}

#[derive(Debug)]
struct Inner {
    pattern: Pattern,
    engine: BufferEngine,
    caches: Mutex<Vec<Cache>>,
}

#[derive(Debug)]
enum BufferEngine {
    Rope(RopeRegex),
    Lines(Box<FancyLines>),
}

impl Searcher {
    pub fn new(pattern: &Pattern) -> Result<Searcher, RegexError> {
        let engine = match pattern.engine() {
            // A full DFA would double the compile time of each keystroke's pattern for little speed.
            Engine::Rust => BufferEngine::Rope(
                RopeRegex::builder()
                    .configure(MetaConfig::new().dfa(false))
                    .syntax(
                        Config::new()
                            .case_insensitive(pattern.case_insensitive())
                            .multi_line(true)
                            .crlf(true),
                    )
                    .build(pattern.as_str())
                    .map_err(|e| {
                        let message = e.to_string();
                        if e.size_limit().is_some() {
                            RegexError::TooComplex(message)
                        } else {
                            RegexError::Syntax(message)
                        }
                    })?,
            ),
            Engine::Fancy => BufferEngine::Lines(Box::new(FancyLines::new(pattern)?)),
            Engine::Pcre2 => {
                return Err(RegexError::Unsupported(
                    "PCRE2 runs only in grep and file names; compile the pattern for Context::Buffer"
                        .to_owned(),
                ));
            }
        };
        Ok(Searcher {
            inner: Arc::new(Inner {
                pattern: pattern.clone(),
                engine,
                caches: Mutex::default(),
            }),
            groups: false,
        })
    }

    /// How many lines after its own a match can depend on; `None` when unbounded.
    pub fn line_reach(&self) -> Option<usize> {
        match &self.inner.engine {
            BufferEngine::Lines(lines) if lines.needs_whole_scope() => None,
            _ => self.pattern().newline_reach(),
        }
    }

    #[must_use]
    pub fn with_groups(&self) -> Searcher {
        Searcher {
            inner: Arc::clone(&self.inner),
            groups: self.has_groups(),
        }
    }

    pub fn pattern(&self) -> &Pattern {
        &self.inner.pattern
    }

    pub fn search(&self, text: &Text, from: Pos, dir: Direction, wrap: bool) -> Search {
        self.start_search(text, from, dir, wrap, from.min(text.len()))
    }

    /// The range bounds greedy matches but assertions still see surrounding text.
    pub fn search_within(&self, text: &Text, range: Range<Pos>, dir: Direction) -> Search {
        let end = range.end.min(text.len());
        let start = range.start.min(end);
        let from = if dir == Direction::Forward { start } else { end };
        let mut search = self.search(text, from, dir, false);
        let phase = &mut search.phases[0];
        phase.starts = start..end + usize::from(dir == Direction::Forward);
        phase.end = end;
        search
    }

    /// Search backward by match start. The match may extend through or beyond point.
    pub fn previous_start(&self, text: &Text, from: Pos, wrap: bool) -> Search {
        self.start_search(text, from, Direction::Backward, wrap, text.len())
    }

    fn start_search(&self, text: &Text, from: Pos, dir: Direction, wrap: bool, backward_end: Pos) -> Search {
        let len = text.len();
        let from = from.min(len);
        let mut phases = Vec::with_capacity(2);
        match dir {
            Direction::Forward => {
                phases.push(Phase {
                    starts: from..len + 1,
                    end: len,
                    wrapped: false,
                });
                if wrap && from > 0 {
                    phases.push(Phase {
                        starts: 0..from,
                        end: len,
                        wrapped: true,
                    });
                }
            }
            Direction::Backward => {
                phases.push(Phase {
                    starts: 0..from,
                    end: backward_end,
                    wrapped: false,
                });
                if wrap && from < len {
                    phases.push(Phase {
                        starts: (if backward_end == len {
                            from
                        } else {
                            self.undecided_before(text, from)
                        })..len + 1,
                        end: len,
                        wrapped: true,
                    });
                }
            }
        }
        let cursor = phases.first().map_or(0, |p| p.entry(dir));
        Search {
            searcher: self.clone(),
            text: text.clone(),
            dir,
            phases,
            phase: 0,
            cursor,
            back_window: WINDOW,
        }
    }

    pub fn find_next(
        &self,
        text: &Text,
        from: Pos,
        wrap: bool,
        limit: StepLimit,
    ) -> Result<Step, SearchError> {
        self.decide(self.search(text, from, Direction::Forward, wrap), limit)
    }

    pub fn find_prev(
        &self,
        text: &Text,
        before: Pos,
        wrap: bool,
        limit: StepLimit,
    ) -> Result<Step, SearchError> {
        self.decide(self.search(text, before, Direction::Backward, wrap), limit)
    }

    pub fn group_names(&self) -> Vec<Option<&str>> {
        match &self.inner.engine {
            BufferEngine::Rope(regex) => regex.group_info().pattern_names(PatternID::ZERO).collect(),
            BufferEngine::Lines(lines) => lines.group_names(),
        }
    }

    pub fn has_groups(&self) -> bool {
        let groups = match &self.inner.engine {
            BufferEngine::Rope(regex) => regex.captures_len(),
            BufferEngine::Lines(lines) => lines.group_count(),
        };
        groups > 1
    }

    fn decide(&self, mut search: Search, limit: StepLimit) -> Result<Step, SearchError> {
        Ok(match search.step_interruptible(limit)? {
            Progress::Found(hit) => Step::Found(hit),
            Progress::NotFound => Step::NotFound,
            Progress::Pending => Step::Continue(search),
        })
    }

    /// Only match starts must lie in `range`. Matches do not overlap. After an empty match,
    /// advance one character.
    pub fn for_each(
        &self,
        text: &Text,
        range: Range<Pos>,
        cancel: &CancelToken,
        mut each: impl FnMut(Range<Pos>),
    ) -> Result<(), SearchError> {
        self.walk(text, range, cancel, &mut |m| each(m.range))
    }

    fn walk(
        &self,
        text: &Text,
        range: Range<Pos>,
        cancel: &CancelToken,
        each: &mut dyn FnMut(Match),
    ) -> Result<(), SearchError> {
        let guard = Guard::token(cancel);
        let stop = range.end.min(text.len() + 1);
        let mut from = range.start.min(text.len());
        let mut window = FIRST_ITERATION_WINDOW;
        while from < stop {
            guard.checkpoint().map_err(cancelled)?;
            let limit = window_end(text, from, stop, window);
            let reach = self.reach(text, limit);
            let decided = self.decided(text, limit, reach).min(stop);
            let mut next = decided;
            let scan = self.window(from..decided, reach.end);
            self.each(text, &scan, &guard, &mut |m| {
                next = if m.range.is_empty() {
                    next_char(text, m.range.end)
                } else {
                    m.range.end
                };
                each(m);
                true
            })
            .map_err(stopped)?;
            from = next.max(decided);
            window = window.saturating_mul(2).min(MAX_WINDOW);
        }
        Ok(())
    }

    /// Matches must fit inside `range`. To bound highlight work, even unbounded look-around
    /// sees only a few KiB beyond it.
    pub fn for_each_within(
        &self,
        text: &Text,
        range: Range<Pos>,
        mut each: impl FnMut(Range<Pos>),
    ) -> Result<(), SearchError> {
        self.for_each_match_within(text, range, |m| each(m.range))
    }

    pub fn for_each_match_within(
        &self,
        text: &Text,
        range: Range<Pos>,
        mut each: impl FnMut(Match),
    ) -> Result<(), SearchError> {
        let end = range.end.min(text.len());
        let from = range.start.min(end);
        let mut window = self.window(from..end + 1, end);
        window.near = true;
        self.each(text, &window, &Guard::none(), &mut |m| {
            each(m);
            true
        })
        .map_err(stopped)
    }

    /// The scope bounds even greedy matches. Assertions can still see following text.
    pub fn for_each_bounded(
        &self,
        text: &Text,
        scope: Range<Pos>,
        cancel: &CancelToken,
        mut each: impl FnMut(Range<Pos>),
    ) -> Result<(), SearchError> {
        self.for_each_match_bounded(text, scope, cancel, |m| each(m.range))
    }

    pub fn for_each_match_bounded(
        &self,
        text: &Text,
        scope: Range<Pos>,
        cancel: &CancelToken,
        mut each: impl FnMut(Match),
    ) -> Result<(), SearchError> {
        if scope.end >= text.len() {
            return self.walk(text, scope.start..text.len() + 1, cancel, &mut each);
        }
        let guard = Guard::token(cancel);
        let mut from = scope.start.min(scope.end);
        loop {
            guard.checkpoint().map_err(cancelled)?;
            let piece = self.piece_after(text, from, scope.end);
            let last = piece.end >= scope.end;
            // An empty match at a piece's end is the next piece's first.
            let window = self.window(piece.start..piece.end + usize::from(last), piece.end);
            self.each(text, &window, &guard, &mut |m| {
                each(m);
                true
            })
            .map_err(stopped)?;
            if last {
                return Ok(());
            }
            from = piece.end;
        }
    }
}

/// Target piece size in bytes between cancellation checks in [`Searcher::for_each_bounded`].
pub const BOUNDED_PIECE: usize = 16 << 10;

/// Steps with a deadline convert timeouts to `Progress::Pending` before reaching here.
fn stopped(stop: Stop) -> SearchError {
    match stop {
        Stop::Regex(e) => SearchError::Regex(e),
        Stop::Halted(halt) => cancelled(halt),
    }
}

/// Parallel search discards errors from segments outrun by an earlier match.
fn cancelled(_: Halt) -> SearchError {
    SearchError::Cancelled
}

/// `lines` is the line-based limit. `end` also accounts for the maximum match length in bytes.
#[derive(Clone, Copy, Debug)]
struct Reach {
    end: Pos,
    lines: Pos,
}

impl Searcher {
    /// Only single-line patterns can be split safely at line starts here.
    fn piece_after(&self, text: &Text, from: Pos, end: Pos) -> Range<Pos> {
        let cut = from.saturating_add(BOUNDED_PIECE);
        if self.line_reach() != Some(0) || cut >= end {
            return from..end;
        }
        from..text
            .line_range(text.line_of(cut).saturating_add(1))
            .start
            .min(end)
    }

    fn reach(&self, text: &Text, limit: Pos) -> Reach {
        let last = limit.saturating_sub(1).min(text.len());
        let lines = match self.line_reach() {
            None => text.len(),
            Some(k) => {
                let rope = text.rope();
                let target = rope.byte_to_line(last) + k + 1;
                if target >= rope.len_lines() {
                    text.len()
                } else {
                    rope.line_to_byte(target)
                }
            }
        };
        let end = match self.pattern().max_len() {
            Some(len) => lines.min(last.saturating_add(len)),
            None => lines,
        };
        Reach {
            end: end.min(text.len()),
            lines,
        }
    }

    /// After wrapping backward, revisit only starts that could match past the original endpoint.
    fn undecided_before(&self, text: &Text, from: Pos) -> Pos {
        let by_len = self.pattern().max_len().map_or(0, |len| from.saturating_sub(len));
        let by_lines = self.pattern().newline_reach().map_or(0, |k| {
            let rope = text.rope();
            rope.line_to_byte(rope.byte_to_line(from.min(text.len())).saturating_sub(k))
        });
        text.floor_char_boundary(by_len.max(by_lines))
    }

    /// Reaching the line bound decides all remaining starts on the same line, saving a rescan.
    fn decided(&self, text: &Text, limit: Pos, reach: Reach) -> Pos {
        if reach.end >= text.len() {
            text.len() + 1
        } else if reach.end >= reach.lines {
            next_line_start(text, limit.saturating_sub(1))
        } else {
            limit
        }
    }

    fn each(
        &self,
        text: &Text,
        window: &Window,
        guard: &Guard<'_>,
        each: &mut dyn FnMut(Match) -> bool,
    ) -> Result<(), Stop> {
        if window.starts.is_empty() || window.starts.start > window.end {
            return Ok(());
        }
        match &self.inner.engine {
            BufferEngine::Lines(lines) => lines.for_each(text, window, guard, each),
            BufferEngine::Rope(regex) => {
                let mut cache = self
                    .inner
                    .caches
                    .lock()
                    .pop()
                    .unwrap_or_else(|| regex.create_cache());
                let result = rope_each(regex, &mut cache, text, window, guard, each);
                self.inner.caches.lock().push(cache);
                result
            }
        }
    }

    fn window(&self, starts: Range<Pos>, end: Pos) -> Window {
        Window {
            starts,
            end,
            near: false,
            groups: self.groups,
        }
    }

    fn first(
        &self,
        text: &Text,
        from: Pos,
        limit: Pos,
        end: Pos,
        guard: &Guard<'_>,
    ) -> Result<Option<Match>, Stop> {
        let mut found = None;
        self.each(text, &self.window(from..limit, end), guard, &mut |m| {
            found = Some(m);
            false
        })?;
        Ok(found)
    }

    /// Non-overlapping iteration can skip a closer start inside the last match.
    fn last(
        &self,
        text: &Text,
        from: Pos,
        limit: Pos,
        end: Pos,
        guard: &Guard<'_>,
    ) -> Result<Option<Match>, Stop> {
        let mut found = None;
        self.each(text, &self.window(from..limit, end), guard, &mut |m| {
            found = Some(m);
            true
        })?;
        let Some(m) = found else { return Ok(None) };
        let stop = m.range.end.min(limit);
        if stop <= m.range.start {
            return Ok(Some(m));
        }
        let slice = text.rope().byte_slice(m.range.start..stop);
        let mut chars = slice.chars_at(slice.len_chars());
        let mut p = stop;
        let window = self.window(m.range.start..stop, end);
        let mut hay = Hay::default();
        while let Some(c) = chars.prev() {
            p -= c.len_utf8();
            if p <= m.range.start {
                break;
            }
            guard.checkpoint()?;
            if let Some(later) = self.anchored(text, p, &window, guard, &mut hay)? {
                return Ok(Some(later));
            }
        }
        Ok(Some(m))
    }

    fn anchored(
        &self,
        text: &Text,
        at: Pos,
        window: &Window,
        guard: &Guard<'_>,
        hay: &mut Hay,
    ) -> Result<Option<Match>, Stop> {
        match &self.inner.engine {
            BufferEngine::Lines(lines) => lines.anchored(text, at, window, guard, hay),
            BufferEngine::Rope(regex) => {
                let slice = text.rope().byte_slice(..);
                let cursor = GuardedCursor::new(RopeyCursor::at(slice, at), guard);
                let mut input = Input::new(cursor).range(at..window.end);
                input.anchored(Anchored::Yes);
                let found = if self.groups {
                    let mut captures = regex.create_captures();
                    regex.captures(input, &mut captures);
                    Match::captured(&captures)
                } else {
                    regex.find(input).map(|m| Match::plain(m.range()))
                };
                guard.status()?;
                Ok(found)
            }
        }
    }
}

/// Check the guard before accepting a match. A halted cursor can create a false end of text.
fn rope_each(
    regex: &RopeRegex,
    cache: &mut Cache,
    text: &Text,
    window: &Window,
    guard: &Guard<'_>,
    each: &mut dyn FnMut(Match) -> bool,
) -> Result<(), Stop> {
    let from = window.starts.start;
    let slice = text.rope().byte_slice(..);
    let cursor = GuardedCursor::new(RopeyCursor::at(slice, from), guard);
    let mut input = Input::new(cursor).range(from..window.end);
    let mut captures = window.groups.then(|| regex.create_captures());
    loop {
        let found = if let Some(caps) = &mut captures {
            regex.search_captures_with(cache, &mut input, caps);
            Match::captured(caps)
        } else {
            regex
                .search_with(cache, &mut input)
                .map(|m| Match::plain(m.range()))
        };
        guard.status()?;
        let Some(m) = found else { return Ok(()) };
        let (start, end) = (m.range.start, m.range.end);
        if start >= window.starts.end || !each(m) {
            return Ok(());
        }
        let next = if start == end { next_char(text, end) } else { end };
        if next > window.end {
            return Ok(());
        }
        input.set_start(next);
    }
}

#[derive(Clone, Debug)]
struct Phase {
    starts: Range<Pos>,
    end: Pos,
    wrapped: bool,
}

impl Phase {
    fn entry(&self, dir: Direction) -> Pos {
        match dir {
            Direction::Forward => self.starts.start,
            Direction::Backward => self.starts.end,
        }
    }
}

/// The snapshot can move to the CPU pool. Discard the search when the text changes.
#[derive(Clone, Debug)]
pub struct Search {
    searcher: Searcher,
    text: Text,
    dir: Direction,
    phases: Vec<Phase>,
    phase: usize,
    /// Forward: the next start position to cover; backward: the end of the next window.
    cursor: Pos,
    back_window: usize,
}

impl Search {
    /// Like [Self::step], but also respect the deadline inside a single large window.
    pub fn step_interruptible(&mut self, limit: StepLimit) -> Result<Progress, SearchError> {
        let guard = Guard::until(Instant::now().checked_add(limit.time));
        self.advance(limit, &guard)
    }

    /// Advances the search by at least one window, then by more while `limit` allows.
    pub fn step(&mut self, limit: StepLimit) -> Result<Progress, SearchError> {
        self.advance(limit, &Guard::none())
    }

    /// A window interrupted by the guard must be searched again on the next step.
    fn advance(&mut self, limit: StepLimit, guard: &Guard<'_>) -> Result<Progress, SearchError> {
        let started = Instant::now();
        let mut covered = 0;
        while let Some(phase) = self.phases.get(self.phase).cloned() {
            let remaining = match self.dir {
                Direction::Forward => phase.starts.end.saturating_sub(self.cursor),
                Direction::Backward => self.cursor.saturating_sub(phase.starts.start),
            };
            if remaining == 0 {
                self.phase += 1;
                if let Some(next) = self.phases.get(self.phase) {
                    self.cursor = next.entry(self.dir);
                }
                continue;
            }
            if covered > 0 && (covered >= limit.bytes || started.elapsed() >= limit.time) {
                return Ok(Progress::Pending);
            }
            let window = match self.dir {
                Direction::Forward => self.forward_window(&phase, guard),
                Direction::Backward => self.backward_window(&phase, guard),
            };
            match window {
                Ok((bytes, found)) => {
                    covered += bytes;
                    if let Some(Match { range, groups }) = found {
                        self.phases.clear();
                        return Ok(Progress::Found(Hit {
                            range,
                            groups,
                            wrapped: phase.wrapped,
                        }));
                    }
                }
                Err(Stop::Halted(Halt::Deadline)) => return Ok(Progress::Pending),
                Err(stop) => return Err(stopped(stop)),
            }
        }
        Ok(Progress::NotFound)
    }

    fn forward_window(&mut self, phase: &Phase, guard: &Guard<'_>) -> Result<(usize, Option<Match>), Stop> {
        let inner = &self.searcher;
        let limit = window_end(&self.text, self.cursor, phase.starts.end, WINDOW);
        let reach = inner.reach(&self.text, limit);
        let end = reach.end.min(phase.end);
        let decided = inner.decided(&self.text, limit, reach).min(phase.starts.end);
        let found = inner.first(&self.text, self.cursor, decided, end, guard)?;
        let bytes = decided - self.cursor;
        self.cursor = decided;
        Ok((bytes, found))
    }

    fn backward_window(&mut self, phase: &Phase, guard: &Guard<'_>) -> Result<(usize, Option<Match>), Stop> {
        let inner = &self.searcher;
        let hi = self.cursor;
        let lo = if hi - phase.starts.start <= self.back_window {
            phase.starts.start
        } else {
            self.text
                .floor_char_boundary(hi - self.back_window)
                .max(phase.starts.start)
        };
        let end = inner.reach(&self.text, hi).end.min(phase.end);
        let found = inner.last(&self.text, lo, hi, end, guard)?;
        self.cursor = lo;
        self.back_window = self.back_window.saturating_mul(2).min(MAX_WINDOW);
        Ok((hi - lo, found))
    }

    pub fn run(mut self, cancel: &CancelToken) -> Result<Option<Hit>, SearchError> {
        self.run_guarded(&Guard::token(cancel))
    }

    fn run_guarded(&mut self, guard: &Guard<'_>) -> Result<Option<Hit>, SearchError> {
        loop {
            guard.checkpoint().map_err(cancelled)?;
            match self.advance(StepLimit::SLICE, guard)? {
                Progress::Found(hit) => return Ok(Some(hit)),
                Progress::NotFound => return Ok(None),
                Progress::Pending => {}
            }
        }
    }

    /// The first match in search order wins even when another segment finishes earlier.
    pub fn run_in(self, budget: &CpuBudget, cancel: &CancelToken) -> Result<Option<Hit>, SearchError> {
        let threads = crate::walk::threads(Some(budget), MAX_THREADS);
        let segments = self.segments(threads.count);
        if segments.len() <= 1 {
            // One thread: the permits go back to the budget.
            drop(threads);
            return self.run(cancel);
        }
        let best = AtomicUsize::new(usize::MAX);
        let next = AtomicUsize::new(0);
        let results: Vec<SegmentResult> = segments.iter().map(|_| Mutex::new(None)).collect();
        let work = || {
            loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                if i >= segments.len() || best.load(Ordering::Relaxed) < i || cancel.is_cancelled() {
                    return;
                }
                let guard = Guard::token(cancel).outrun_by(&best, i);
                let result = segments[i].clone().run_guarded(&guard);
                if matches!(result, Ok(Some(_))) {
                    best.fetch_min(i, Ordering::Relaxed);
                }
                *results[i].lock() = Some(result);
            }
        };
        std::thread::scope(|scope| {
            for _ in 1..threads.count {
                scope.spawn(work);
            }
            work();
        });
        // Every segment before the first one with a match ran to its end.
        for result in results {
            match result.into_inner() {
                Some(Ok(None)) => {}
                Some(decided) => return decided,
                None => return Err(SearchError::Cancelled),
            }
        }
        Ok(None)
    }

    /// Unbounded reach would make every segment scan to the end. With bounded line reach but
    /// unbounded match length, split at line starts to avoid rescanning long lines.
    fn segments(&self, threads: usize) -> Vec<Search> {
        let pieces = self.remaining();
        let total: usize = pieces.iter().map(|(starts, _)| starts.len()).sum();
        let pattern = self.searcher.pattern();
        if threads <= 1 || self.searcher.line_reach().is_none() || total <= MIN_SEGMENT {
            return vec![self.clone()];
        }
        let size = (total / (threads * SEGMENTS_PER_THREAD)).max(MIN_SEGMENT);
        let at_lines = pattern.max_len().is_none();
        let mut out = Vec::new();
        for (starts, phase) in pieces {
            for segment in split(&self.text, starts, size, at_lines, self.dir) {
                let mut part = self.clone();
                part.phases = vec![Phase {
                    starts: segment,
                    ..phase.clone()
                }];
                part.phase = 0;
                part.cursor = part.phases[0].entry(self.dir);
                part.back_window = WINDOW;
                out.push(part);
            }
        }
        out
    }

    fn remaining(&self) -> Vec<(Range<Pos>, Phase)> {
        self.phases
            .iter()
            .enumerate()
            .skip(self.phase)
            .filter_map(|(i, phase)| {
                let starts = match (i == self.phase, self.dir) {
                    (false, _) => phase.starts.clone(),
                    (true, Direction::Forward) => self.cursor.min(phase.starts.end)..phase.starts.end,
                    (true, Direction::Backward) => phase.starts.start..self.cursor.max(phase.starts.start),
                };
                (!starts.is_empty()).then(|| (starts, phase.clone()))
            })
            .collect()
    }

    /// Cancellation can resolve the future before the worker notices and stops.
    pub fn continue_on(
        self,
        pool: &CpuPool,
        token: CancelToken,
    ) -> impl Future<Output = Result<Option<Hit>, SearchError>> + Send + 'static {
        let budget = pool.budget();
        let job = pool.run(Prio::Interactive, token, move |tok| self.run_in(&budget, tok));
        async move { job.await.map_err(|_| SearchError::Cancelled)? }
    }

    pub fn text(&self) -> &Text {
        &self.text
    }

    pub fn direction(&self) -> Direction {
        self.dir
    }
}

fn split(text: &Text, starts: Range<Pos>, size: usize, at_lines: bool, dir: Direction) -> Vec<Range<Pos>> {
    let mut cuts = vec![starts.start];
    let mut at = starts.start;
    while starts.end - at > size {
        let target = text.floor_char_boundary(at + size);
        let cut = if at_lines {
            next_line_start(text, target.saturating_sub(1))
        } else {
            target
        };
        if cut <= at || cut >= starts.end {
            break;
        }
        cuts.push(cut);
        at = cut;
    }
    cuts.push(starts.end);
    let mut pieces: Vec<Range<Pos>> = cuts.windows(2).map(|w| w[0]..w[1]).collect();
    if dir == Direction::Backward {
        pieces.reverse();
    }
    pieces
}

/// A literal extending a failed literal must also fail if its case rules are at least as strict.
#[derive(Clone, Debug, Default)]
pub struct FailMemo {
    failed: Option<Failed>,
}

#[derive(Clone, Debug)]
struct Failed {
    stamp: u64,
    from: Pos,
    dir: Direction,
    wrap: bool,
    typed: Arc<str>,
    lax: bool,
    case_insensitive: bool,
}

impl FailMemo {
    pub fn record(&mut self, text: &Text, pattern: &Pattern, from: Pos, dir: Direction, wrap: bool) {
        self.failed = match pattern.origin() {
            Origin::Literal { lax } => Some(Failed {
                stamp: text.stamp(),
                from,
                dir,
                wrap,
                typed: pattern.source().into(),
                lax,
                case_insensitive: pattern.case_insensitive(),
            }),
            Origin::Regexp => None,
        };
    }

    pub fn fails(&self, text: &Text, pattern: &Pattern, from: Pos, dir: Direction, wrap: bool) -> bool {
        let Some(f) = &self.failed else { return false };
        let Origin::Literal { lax } = pattern.origin() else {
            return false;
        };
        f.stamp == text.stamp()
            && f.from == from
            && f.dir == dir
            && f.wrap == wrap
            && f.lax == lax
            && pattern.source().starts_with(&*f.typed)
            && (f.case_insensitive || !pattern.case_insensitive())
    }

    pub fn clear(&mut self) {
        self.failed = None;
    }
}

/// The position after the character at `p` (`p + 1` at the end, so iteration terminates).
fn next_char(text: &Text, p: Pos) -> Pos {
    if p >= text.len() {
        return p + 1;
    }
    p + utf8_width(text.rope().byte(p))
}

/// The start of the line after the one holding `p`, or one past the end of the text on the last line.
fn next_line_start(text: &Text, p: Pos) -> Pos {
    line_end(text, p) + 1
}

fn window_end(text: &Text, from: Pos, stop: Pos, size: usize) -> Pos {
    if stop - from <= size {
        stop
    } else {
        text.floor_char_boundary(from + size).max(from + 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::regex::{CaseMode, Context, Syntax};

    fn searcher(p: &str) -> Searcher {
        Searcher::new(&Pattern::compile(p, Syntax::Ned, CaseMode::Exact, Context::Buffer).unwrap()).unwrap()
    }

    fn run(s: &Searcher, text: &Text, from: Pos, dir: Direction, wrap: bool) -> Option<Hit> {
        s.search(text, from, dir, wrap)
            .run(&CancelToken::never())
            .unwrap()
    }

    #[test]
    fn backward_takes_the_closest_start_that_ends_by_the_point() {
        let text = Text::from("aaa xaa");
        assert_eq!(
            run(&searcher("aa"), &text, 3, Direction::Backward, false).map(|h| h.range),
            Some(1..3)
        );
        assert_eq!(
            run(&searcher("aa"), &text, 2, Direction::Backward, false).map(|h| h.range),
            Some(0..2)
        );
        assert_eq!(run(&searcher("x"), &text, 4, Direction::Backward, false), None);
        assert_eq!(
            run(&searcher("x"), &text, 4, Direction::Backward, true).map(|h| h.range),
            Some(4..5)
        );
    }

    #[test]
    fn previous_start_allows_matches_that_cross_point() {
        let text = Text::from("one one");
        let s = searcher("one");
        for (from, range, wrapped) in [(2, 0..3, false), (0, 4..7, true), (4, 0..3, false)] {
            let hit = s
                .previous_start(&text, from, true)
                .run(&CancelToken::never())
                .unwrap();
            assert_eq!(hit.map(|h| (h.range, h.wrapped)), Some((range, wrapped)));
        }
    }

    #[test]
    fn windows_keep_matches_whole() {
        let mut big = "x".repeat(WINDOW - 2);
        big.push_str("needle\nnext line");
        let text = Text::from(big.as_str());
        let s = searcher(r"needle\nnext");
        let mut search = s.search(&text, 0, Direction::Forward, false);
        let mut progress = Progress::Pending;
        while progress == Progress::Pending {
            progress = search
                .step(StepLimit {
                    bytes: 1,
                    time: Duration::MAX,
                })
                .unwrap();
        }
        assert_eq!(
            progress,
            Progress::Found(Hit {
                range: WINDOW - 2..WINDOW + 9,
                groups: Vec::new(),
                wrapped: false
            })
        );
    }

    #[test]
    fn a_keystroke_step_ends_inside_its_first_window() {
        let now = StepLimit {
            bytes: 4 << 20,
            time: Duration::ZERO,
        };
        let long_line = Text::from(format!("{}\n", "ab ".repeat(1 << 20)).as_str());
        let short_lines = Text::from("abc12 xyz\n".repeat(1 << 16).as_str());
        for (pattern, text) in [
            ("zz", &long_line),
            (r"a\s+z", &long_line),
            (r"(?<![a-z])[a-z]{3}[0-9]{3}(?![a-z])", &short_lines),
            (r"(\w+)\s+\1zz", &short_lines),
        ] {
            let s = searcher(pattern);
            let from = text.len() / 2;
            let Step::Continue(forward) = s.find_next(text, from, false, now).unwrap() else {
                panic!("{pattern}: decided at once")
            };
            assert_eq!(forward.cursor, from, "{pattern}");
            let Step::Continue(backward) = s.find_prev(text, from, false, now).unwrap() else {
                panic!("{pattern}: decided at once backward")
            };
            assert_eq!(backward.cursor, from, "{pattern}");
        }
    }

    #[test]
    fn crlf_line_ends_end_lines() {
        let text = Text::from("foo\r\nbar\r\n");
        assert_eq!(
            run(&searcher("foo$"), &text, 0, Direction::Forward, false).map(|h| h.range),
            Some(0..3)
        );
        assert_eq!(
            run(&searcher("^bar"), &text, 0, Direction::Forward, false).map(|h| h.range),
            Some(5..8)
        );
    }

    #[test]
    fn the_parallel_continuation_finds_what_one_thread_finds() {
        let line = "(defun buffer-name () (let ((buf (current-buffer))) buf))\n";
        let mut s = line.repeat((12 << 20) / line.len());
        let hits = [s.len() / 7, s.len() / 3, s.len() / 2 + 5];
        for at in hits {
            s.replace_range(at..at + 6, "needle");
        }
        let text = Text::from(s.as_str());
        let budget = CpuBudget::new(4);
        for (pattern, from, dir, wrap) in [
            ("needle", 0, Direction::Forward, false),
            ("needle", hits[2] + 1, Direction::Forward, true),
            ("needle", hits[1], Direction::Backward, false),
            ("needle", hits[0], Direction::Backward, true),
            (r"need(?:le)\b", hits[0] + 1, Direction::Forward, false),
            ("nothing", text.len() / 2, Direction::Forward, true),
        ] {
            let s = searcher(pattern);
            let one = s.search(&text, from, dir, wrap).run(&CancelToken::never());
            let many = s
                .search(&text, from, dir, wrap)
                .run_in(&budget, &CancelToken::never());
            assert_eq!(one, many, "{pattern} from {from} {dir:?}");
        }
    }

    #[test]
    fn for_each_follows_the_emacs_iteration_rule() {
        let text = Text::from("axx\naxx");
        let mut spans = Vec::new();
        searcher("x*")
            .for_each(&text, 0..text.len() + 1, &CancelToken::never(), |m| spans.push(m))
            .unwrap();
        assert_eq!(spans, vec![0..0, 1..3, 3..3, 4..4, 5..7, 7..7]);
    }

    #[test]
    fn a_match_keeps_the_groups_its_search_found() {
        let found = |pattern: &str, text: &str, end: Pos, dir: Direction| {
            let text = Text::from(text);
            let s = searcher(pattern).with_groups();
            let hit = s
                .search_within(&text, 0..end, dir)
                .run(&CancelToken::never())
                .unwrap()
                .unwrap();
            let mut walked = Vec::new();
            s.for_each_match_bounded(&text, 0..end, &CancelToken::never(), |m| walked.push(m.groups))
                .unwrap();
            assert_eq!(walked, std::slice::from_ref(&hit.groups), "{pattern}");
            let mut near = Vec::new();
            s.for_each_match_within(&text, 0..end, |m| near.push(m.groups))
                .unwrap();
            assert_eq!(near, walked, "{pattern}");
            hit.groups
        };
        for dir in [Direction::Forward, Direction::Backward] {
            // The atomic groups see the `c`, so the first alternative fails.
            for pattern in ["(?>abc|a)b|(ab)", "a(?:bc)?+b|(ab)"] {
                for end in [2, 3] {
                    assert_eq!(
                        found(pattern, "abc", end, dir),
                        [Some(0..2), Some(0..2)],
                        "{pattern} up to {end}"
                    );
                }
            }
            assert_eq!(
                found("(foo$)|(foo)", "foo\r\n", 5, dir),
                [Some(0..3), Some(0..3), None]
            );
            assert_eq!(
                found("^(?=a)(a+)", "aaa", 2, dir),
                [Some(0..2), Some(0..2)],
                "cut at the bound"
            );
            assert_eq!(
                found(r"^(?:(a+)(\b)|(a+))", "aaa", 2, dir),
                [Some(0..2), None, None, Some(0..2)],
                "the end of the range is inside a word"
            );
        }
        let text = Text::from("ab");
        let hit = run(&searcher("(a)b"), &text, 0, Direction::Forward, false).unwrap();
        assert!(hit.groups.is_empty(), "nobody asked for them");
    }

    /// Count bytes copied from the rope so the comparison is independent of timing.
    #[test]
    fn groups_cost_in_proportion_to_the_text() {
        use super::super::fancy_lines::COPIED;
        let copied = |pattern: &str, lines: usize, cut: usize| {
            let text = Text::from("a\n".repeat(lines).as_str());
            let s = searcher(pattern).with_groups();
            let before = COPIED.get();
            let mut found = 0;
            s.for_each_match_bounded(&text, 0..text.len() - cut, &CancelToken::never(), |m| {
                assert_eq!(m.groups[1], Some(m.range));
                found += 1;
            })
            .unwrap();
            assert_eq!(found, lines, "{pattern}");
            COPIED.get() - before
        };
        for pattern in [
            r"(?<!z\s+)(a)",
            r"(a)(?!\s+z)",
            r"(?<!z\s+)(a)(?!\s+z)",
            r"(a)(?=\s)",
            r"(a)(?!\Z.)",
        ] {
            for cut in [0, 1] {
                let lines = 1 << 12;
                let small = copied(pattern, lines, cut);
                let large = copied(pattern, lines * 8, cut);
                assert!(small <= 2 * lines, "{pattern}: {small} bytes");
                assert!(large <= 8 * (small + cut), "{pattern}: {small} -> {large}");
            }
        }
    }

    #[test]
    fn a_backward_search_shares_the_text_of_overlapping_starts() {
        use super::super::fancy_lines::COPIED;
        let s = searcher("^(?=a)(a+)").with_groups();
        for size in [4096, 32768] {
            let text = Text::from("a".repeat(size).as_str());
            let before = COPIED.get();
            let hit = run(&s, &text, size, Direction::Backward, false).unwrap();
            assert_eq!(hit.groups[1], Some(0..size));
            // Once to find the match and once to check every later start inside it.
            assert!(COPIED.get() - before <= 2 * size);
        }
    }
}
