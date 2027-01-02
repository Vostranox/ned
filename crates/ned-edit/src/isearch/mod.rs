// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Incremental search pushes a frame per edit or repeat. Deleting restores the previous frame
//! and restarts any cancelled search. Work beyond the key's budget continues on the CPU pool.
//! Keys that depend on the match must wait for it.

use std::borrow::Cow;
use std::collections::{BTreeMap, VecDeque};
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::FutureExt;
use futures_util::future::{self, BoxFuture, Either, LocalBoxFuture, Shared};
use ned_base::{
    BufferId, CancelToken, CpuBudget, FaceId, FrameId, Pos, Prio, PromptId, SubId, UnitId, Version, ViewId,
};
use ned_core::buffer::external::{self, ExternalText};
use ned_core::command::dispatch::run_nested;
use ned_core::command::kbd_macro;
use ned_core::command::lazy::load_lazy;
use ned_core::command::{
    ArgSpec, ArgValue, Args, CmdError, CmdFlags, CmdResult, CommandDef, Handler, Initial, Invocation,
    InvokeOrigin, SourceSpec,
};
use ned_core::cx::{AsyncCx, Cx};
use ned_core::decor::{HighlightSink, ViewCtx, ViewportDecorator};
use ned_core::edit::commit::commit_buffer;
use ned_core::editor::Editor;
use ned_core::event::bus::{BufferKinds, Scope, SubOptions, Subscription, subscribe_with};
use ned_core::event::kinds::EventKind;
use ned_core::face::{FaceSpec, ensure_face, palette_face};
use ned_core::keymap::resolve::{Lookup, LookupOpts, Outcome as Looked, Via, lookup};
use ned_core::keymap::transient::allow_ime;
use ned_core::keymap::{Binding, Keep, KeySeq, Transient, TransientId, map, pop_transient, push_transient};
use ned_core::option::{OptType, opt};
use ned_core::prompt::echo::EchoLine;
use ned_core::prompt::keys::char_of;
use ned_core::prompt::{self, Asker};
use ned_core::redisplay::modeline::{LighterDef, Placement, SegmentCx, define_lighter};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::task::TaskScope;
use ned_core::select::each::MANY_SELECTIONS;
use ned_core::select::{confirm_many, ops};
use ned_core::value::{Callback, Handle, Value};
use ned_core::view::jumps;
use ned_display::Key;
use ned_search::buffer::{
    Count, Direction, FailMemo, Hit, Progress, Search, SearchError, Searcher, Step, StepLimit,
};
use ned_search::regex::casing::is_word;
use ned_search::regex::syntax::CaseRule;
use ned_search::regex::{CaseMode, Context, Engine, Pattern, RegexError, Syntax};
use ned_text::{
    Assoc, ChangeSet, CursorRel, DecorKind, DecorScope, Decoration, Gravity, PreparedChange, RegionState,
    SelSnapshot, Selection, Side, StyledText, Text,
};

use crate::vregex::{self, Live};

mod bounded;
mod commands;
mod count;
mod cursors;
mod echo;
mod highlight;
mod list;
#[cfg(test)]
mod tests;

use self::bounded::direction;
pub use self::bounded::step;
use self::bounded::still_matches;
pub(crate) use self::bounded::{bounded_step, edited_later, matches_at};
pub use self::commands::match_at;
use self::commands::*;
pub(crate) use self::commands::{next_char, replay};
use self::count::*;
pub use self::cursors::CursorsPass;
use self::cursors::*;
pub(crate) use self::echo::char_descriptions;
use self::echo::*;
use self::highlight::*;
pub(crate) use self::highlight::{MatchHighlight, highlight_epoch, set_highlight};
use self::list::*;

ned_core::declare_options! {
    /// Wrap as you type and select the accepted match from start to end. Next and previous wrap immediately.
    pub SELECT_MATCH: bool = "search.select_match", default false, scopes GLOBAL;
    /// Replace throughout the buffer, even with a selection. When off, direct replacements use the
    /// primary selection or, if it is empty, the first nonempty selection in buffer order. With no
    /// selection, they start at point. Replacing from a region search always stays within that region.
    pub REPLACE_WHOLE_BUFFER: bool = "search.replace_whole_buffer", default false, scopes GLOBAL;
    /// Whether a space typed in a literal search matches any run of characters on its line, lazily;
    /// query-replace started from a search inherits it.
    pub LAX_WHITESPACE: bool = "search.lax_whitespace", default true, scopes GLOBAL | MODE | BUFFER;
    /// Whether searches ignore case while their string has no uppercase letter: isearch, the lists of lines
    /// and query-replace.
    pub CASE_FOLD: bool = "search.case_fold", default true, scopes GLOBAL | MODE | BUFFER;
    /// Show the current match number and total after the search label, for example `Search  1/4`.
    pub LAZY_COUNT: bool = "search.lazy_count", default true, scopes GLOBAL;
    /// The syntax for typed regexps.
    /// Choose `python` (Python's `re`, with its templates `\1`, `\g<1>` and `\g<name>`), `ned` (Rust regex
    /// syntax) or `emacs`. This applies to isearch's `\<search>\[isearch.toggle_regexp]` and the regexp
    /// search (`search.forward` with its argument), query-replace, `replace.regexp`, the search cursors
    /// and the lists of lines.
    pub REGEX_SYNTAX: Arc<str> = "regex.syntax", default Arc::from("python"), scopes GLOBAL | MODE | BUFFER,
        type OptType::Enum(Arc::from([Arc::from("python"), Arc::from("ned"), Arc::from("emacs")]));
}

pub const MAP: &str = "search";

/// The `[t]` binding can wait for a match or reject a failed replay before running an exit key.
const PENDING_MAP: &str = "search:pending";

pub const CURRENT_FACE: &str = "isearch";

pub const LAZY_FACE: &str = "lazy-highlight";

const PLACEHOLDER_FACE: &str = "prompt-placeholder";

const DIMMED_FACE: &str = "shadow";

const FAILING_FACE: &str = "warning";

const TAG_FACE: &str = "prompt-tag";

const FAILING_TAG_FACE: &str = "isearch-fail-tag";

const HIGHLIGHT_NAMESPACE: &str = "search";

const RING_MAX: usize = 16;

const NOTE_TIME: Duration = Duration::from_secs(1);

/// Count small ranges immediately to avoid flicker. Even a short backtracking search
/// can take milliseconds with a back-reference, so always run it on the pool.
const COUNT_ON_CORE: usize = 64 << 10;

/// Retain match starts up to this limit to update the index without recounting.
const COUNT_STARTS: usize = 256 << 10;

/// Both match faces must outrank syntax and the scope background.
const LAZY_PRIORITY: i32 = 200;
const CURRENT_PRIORITY: i32 = 210;

const SCOPE_PRIORITY: i32 = 100;

pub const SCOPE_FACE: &str = "isearch-scope";

const SCOPE_NAMESPACE: &str = "isearch-scope";

pub const LIST_MAP: &str = "prompt:search-matches";

/// `ned_complete::pickers::lines` consumes updates from `list::publish` and `list::list_closed`.
pub const LIST_EVENT: &str = "isearch.list";

const LIST_NOTE_NAMESPACE: &str = "isearch-list";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Case {
    /// Case-insensitive unless the string has an uppercase letter.
    Smart,
    Fold,
    Exact,
}

impl Case {
    pub fn mode(self) -> CaseMode {
        match self {
            Case::Smart => CaseMode::Smart,
            Case::Fold => CaseMode::Fold,
            Case::Exact => CaseMode::Exact,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Case::Smart => "smart",
            Case::Fold => "fold",
            Case::Exact => "exact",
        }
    }
}

pub fn syntax_name(syntax: Syntax) -> &'static str {
    match syntax {
        Syntax::Python => "python",
        Syntax::Emacs => "emacs",
        Syntax::Ned => "ned",
        Syntax::Pcre => "pcre",
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Query {
    pub text: String,
    pub regexp: bool,
    pub case: Case,
    /// Whether a literal's runs of spaces match any text on their line.
    pub lax: bool,
    pub syntax: Syntax,
}

impl Query {
    fn case_sensitive(&self) -> bool {
        let rule = if self.regexp {
            self.syntax.case_rule(Context::Buffer)
        } else {
            CaseRule::Literal
        };
        !self.case.mode().ignores_case(&self.text, rule)
    }

    pub fn pattern(&self) -> Result<Pattern, RegexError> {
        if self.regexp {
            Pattern::compile(&self.text, self.syntax, self.case.mode(), Context::Buffer)
        } else {
            Ok(Pattern::isearch(&self.text, self.lax, self.case.mode()))
        }
    }

    pub fn searcher(&self) -> Result<Searcher, RegexError> {
        Searcher::new(&self.pattern()?)
    }
}

#[derive(Debug)]
pub enum Outcome {
    Found(Hit),
    NotFound,
    Pending(Search),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Found {
    Yes,
    No,
    /// It runs on the CPU pool, or a key cancelled it.
    Unknown,
}

#[derive(Clone, Debug)]
struct Frame {
    query: Query,
    forward: bool,
    /// Where point is: the end of a forward match, the start of a backward one.
    point: Pos,
    other_end: Option<Pos>,
    found: Found,
    wrapped: bool,
    error: Option<Arc<str>>,
    /// Where the frame's search started: an `Unknown` frame searches again from there.
    origin: Pos,
    /// Where to retry a setting change, even if the failed search wrapped to an edge.
    toggle_origin: Option<Pos>,
    /// Limits how far a backward match can grow at point, except on a yank.
    barrier: Pos,
    /// Restore this direction after searching from an edge with `isearch.first` or `isearch.last`.
    turn_to: Option<bool>,
    /// Retry a miss from the opposite edge of the buffer or bound.
    then_wrap: bool,
    others: OtherCursors,
}

#[derive(Clone, Debug, Default)]
struct OtherCursors {
    /// The cursors in selection order, excluding the primary.
    cursors: Vec<OtherCursor>,
    /// Hits in this pass. A missed repeat can still display the cursor's previous match.
    hits: usize,
    query: Option<Query>,
    step: Option<bool>,
    /// Returning to this frame restarts any cancelled searches.
    undecided: Option<Undecided>,
}

impl OtherCursors {
    fn matches(&self) -> Vec<Range<Pos>> {
        self.cursors.iter().filter_map(|c| c.matched.clone()).collect()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Undecided {
    /// Cursor indices and origins in search order.
    order: Vec<(usize, Pos)>,
    forward: bool,
    /// Whether the query changed. A cursor without a new match then drops the one it had.
    retyped: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct OtherCursor {
    point: Pos,
    mark: Option<Pos>,
    /// The last backward search started here. Extending a partial hit
    /// can use the remaining text up to this point, never past it.
    backward_limit: Pos,
    matched: Option<Range<Pos>>,
    retry_origin: Option<Pos>,
}

impl OtherCursor {
    /// An incomplete regexp or a change of settings can hide a match that the
    /// next key needs to search again, starting at its other end.
    fn retry_match(&mut self, forward: bool) {
        if let Some(m) = self.matched.take() {
            self.retry_origin = Some(if forward { m.start } else { self.backward_limit });
        }
    }

    fn map(&mut self, changes: &ChangeSet) {
        self.point = changes.map(self.point, Assoc::Before);
        self.mark = self.mark.map(|m| changes.map(m, Assoc::Before));
        self.backward_limit = changes.map(self.backward_limit, Assoc::Before);
        self.matched = self
            .matched
            .as_ref()
            .filter(|m| untouched(m, changes))
            .map(|m| map_match(m, changes));
        self.retry_origin = self.retry_origin.map(|p| changes.map(p, Assoc::Before));
    }

    fn clamp(&mut self, text: &Text) {
        let inside = |p: Pos| inside(text, p);
        self.point = inside(self.point);
        self.mark = self.mark.map(inside);
        self.backward_limit = inside(self.backward_limit);
        self.matched = None;
        self.retry_origin = self.retry_origin.map(inside);
    }
}

/// An edit inside a saved match invalidates it. In particular, accepting
/// the search must never select new text that has not been searched.
/// Inserts at either edge stay outside the mapped match.
fn untouched(m: &Range<Pos>, changes: &ChangeSet) -> bool {
    let edits = changes.edits();
    let next = edits.partition_point(|e| e.at.end <= m.start);
    edits.get(next).is_none_or(|e| e.at.start >= m.end)
}

/// Maps the match through `changes`, excluding text inserted at either edge.
pub(crate) fn map_match(m: &Range<Pos>, changes: &ChangeSet) -> Range<Pos> {
    let start = changes.map(m.start, Assoc::After);
    start..changes.map(m.end, Assoc::Before).max(start)
}

/// Follow the same boundaries for the live preview and the edit, even across several reloads.
pub(crate) fn map_match_since(b: &ned_core::Buffer, from: Version, range: &Range<Pos>) -> Option<Range<Pos>> {
    let mut range = range.clone();
    if from != b.version() {
        for change in b.changes().steps_since(from)? {
            range = map_match(&range, change);
        }
    }
    Some(range)
}

fn inside(text: &Text, p: Pos) -> Pos {
    text.floor_char_boundary(p.min(text.len()))
}

fn move_selections(snapshot: &mut SelSnapshot, to: impl Fn(Pos) -> Pos) {
    snapshot.sels = snapshot
        .sels
        .iter()
        .map(|s| Selection {
            head: to(s.head),
            mark: s.mark.map(&to),
            goal: None,
        })
        .collect();
}

impl Frame {
    fn clear_toggle_origins(&mut self) {
        self.toggle_origin = None;
        if !self.query.regexp || self.others.step.is_some() {
            for cursor in &mut self.others.cursors {
                cursor.retry_origin = None;
            }
        }
    }

    /// Pending searches count as successful here.
    fn success(&self) -> bool {
        self.found != Found::No
    }

    fn matched(&self) -> Option<Range<Pos>> {
        let other = self.other_end.filter(|_| self.found == Found::Yes)?;
        Some(other.min(self.point)..other.max(self.point))
    }

    fn replay_failed(&self) -> bool {
        self.error.is_some()
            || self.wrapped
            || self.found != Found::Yes
            || (!self.query.text.is_empty()
                && (self.other_end.is_none() || self.others.hits != self.others.cursors.len()))
    }

    /// A failing frame stays at its last match.
    fn last_match_start(&self) -> Option<Pos> {
        self.other_end.map(|other| other.min(self.point))
    }

    fn map(&mut self, changes: &ChangeSet) {
        match self.other_end {
            Some(other) => {
                let old = other.min(self.point)..other.max(self.point);
                let m = map_match(&old, changes);
                let (point, other) = if other <= self.point {
                    (m.end, m.start)
                } else {
                    (m.start, m.end)
                };
                self.point = point;
                self.other_end = untouched(&old, changes).then_some(other);
            }
            None => self.point = changes.map(self.point, Assoc::Before),
        }
        self.origin = changes.map(self.origin, Assoc::Before);
        self.toggle_origin = self.toggle_origin.map(|p| changes.map(p, Assoc::Before));
        self.barrier = changes.map(self.barrier, Assoc::Before);
        if let Some(pending) = &mut self.others.undecided {
            for (_, p) in &mut pending.order {
                *p = changes.map(*p, Assoc::Before);
            }
        }
        for cursor in &mut self.others.cursors {
            let matched = cursor.matched.is_some();
            cursor.map(changes);
            if matched && cursor.matched.is_none() {
                self.others.hits = self.others.hits.saturating_sub(1);
            }
        }
    }

    fn clamp(&mut self, text: &Text) {
        let inside = |p: Pos| inside(text, p);
        self.point = inside(self.point);
        // The change log expired. Keep positions, but no saved spans are safe.
        self.other_end = None;
        self.others.hits = 0;
        self.origin = inside(self.origin);
        self.toggle_origin = self.toggle_origin.map(inside);
        self.barrier = inside(self.barrier);
        if let Some(pending) = &mut self.others.undecided {
            for (_, p) in &mut pending.order {
                *p = inside(*p);
            }
        }
        for cursor in &mut self.others.cursors {
            cursor.clamp(text);
        }
    }
}

struct Pending {
    generation: u64,
    text: Text,
    version: Version,
    cancel: CancelToken,
    result: SharedResult,
}

#[derive(Clone, Debug)]
struct Counted {
    query: Query,
    version: Version,
    total: usize,
    starts: Option<Arc<[Pos]>>,
}

impl Counted {
    fn at(&self, current: Option<Pos>) -> Option<Count> {
        let starts = self.starts.as_ref()?;
        Some(Count {
            total: self.total,
            index: current.map(|c| starts.partition_point(|&start| start <= c)),
        })
    }
}

/// A continuation's result, awaited by its task and by the commands that leave the search.
type SharedResult = Shared<BoxFuture<'static, Result<Pooled, SearchError>>>;

#[derive(Clone, Debug)]
enum Pooled {
    Searched {
        /// A hit uses offsets in the text after applying `read`.
        hit: Option<Range<Pos>>,
        read: Option<PreparedChange>,
    },
    /// The exact hit under validation no longer matches. Resume at the frame's origin.
    Changed,
}

struct Session {
    select_match: bool,
    /// API searches leave jump history alone.
    navigation: bool,
    view: ViewId,
    buffer: BufferId,
    frame: FrameId,
    transient: TransientId,
    pending_map: Option<TransientId>,
    opoint: Pos,
    current: Frame,
    history: Vec<Frame>,
    compiled: Option<(Query, Result<Searcher, Arc<str>>)>,
    memo: FailMemo,
    pending: Option<Pending>,
    /// All frames, including those in history, use positions from this buffer version.
    version: Version,
    /// Invalidates pending searches and counts.
    generation: u64,
    count: Option<(u64, Shown)>,
    counted: Option<Counted>,
    counting: Option<Counting>,
    note: Option<&'static str>,
    ring_at: Option<usize>,
    /// Commands that take over the search inherit this bound.
    bound: Option<Range<Pos>>,
    /// The initial region and its seed string, quoted for regexp searches.
    seeded: Option<(Range<Pos>, String)>,
    finish: Finish,
    expanded: Option<Expanded>,
    restore: Option<SelSnapshot>,
    others_pending: Option<OthersPending>,
    others_epoch: u64,
    others_memo: FailMemo,
    show_moved: bool,
    /// Other cursors share the rest of this key's time budget.
    key: Option<Instant>,
    /// Whether a prompt reads the keys (the `search` transient is down).
    suspended: bool,
    /// `isearch.yank_pop` replaces the frame only if the last yank pushed it.
    yanked: bool,
    picking_kill: bool,
    /// The outer option tracks the edit prompt. The inner one gives the requested direction.
    editing: Option<Option<bool>>,
}

struct Expanded {
    prompt: PromptId,
    input: BufferId,
    subs: [SubId; 2],
}

type OthersFound = Vec<(usize, Option<Range<Pos>>)>;

struct OthersPending {
    epoch: u64,
    version: Version,
    retyped: bool,
    cancel: CancelToken,
    result: Shared<BoxFuture<'static, Passed>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Finish {
    AtMatch,
    /// Place a cursor on every non-empty match (`cursors.regexp_mark`).
    Cursors,
}

/// A callback may outlive both its session and a later search of the same text.
fn next_generation() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

impl Session {
    fn top(&self) -> &Frame {
        &self.current
    }

    fn top_mut(&mut self) -> &mut Frame {
        &mut self.current
    }

    fn below(&self) -> Option<&Frame> {
        self.history.last()
    }

    fn push(&mut self, frame: Frame) {
        self.history.push(std::mem::replace(&mut self.current, frame));
    }

    fn pop(&mut self) -> bool {
        let Some(frame) = self.history.pop() else {
            return false;
        };
        self.current = frame;
        if let Some(running) = self.others_pending.take() {
            running.cancel.cancel();
        }
        self.show_moved = false;
        true
    }

    fn searcher(&mut self) -> Result<Searcher, Arc<str>> {
        let query = &self.top().query;
        if let Some((compiled, searcher)) = &self.compiled
            && compiled == query
        {
            return searcher.clone();
        }
        let searcher = query.searcher().map_err(|e| regex_message(&e));
        self.compiled = Some((query.clone(), searcher.clone()));
        searcher
    }

    fn admits(&self, m: &Range<Pos>) -> bool {
        self.bound
            .as_ref()
            .is_none_or(|b| b.start <= m.start && m.end <= b.end)
    }

    fn within(&self, p: Pos) -> Pos {
        self.bound.as_ref().map_or(p, |b| p.clamp(b.start, b.end))
    }

    fn bump(&mut self) -> u64 {
        self.generation = next_generation();
        self.generation
    }

    fn map(&mut self, changes: &ChangeSet) {
        self.current.map(changes);
        for frame in &mut self.history {
            frame.map(changes);
        }
        self.opoint = changes.map(self.opoint, Assoc::Before);
        for b in self
            .bound
            .iter_mut()
            .chain(self.seeded.iter_mut().map(|(region, _)| region))
        {
            *b = map_match(b, changes);
        }
        if let Some(restore) = &mut self.restore {
            move_selections(restore, |p| changes.map(p, Assoc::Before));
        }
    }

    fn clamp(&mut self, text: &Text) {
        self.current.clamp(text);
        for frame in &mut self.history {
            frame.clamp(text);
        }
        self.opoint = inside(text, self.opoint);
        for b in self
            .bound
            .iter_mut()
            .chain(self.seeded.iter_mut().map(|(region, _)| region))
        {
            let end = inside(text, b.end);
            *b = text.floor_char_boundary(b.start.min(end))..end;
        }
        if let Some(restore) = &mut self.restore {
            move_selections(restore, |p| inside(text, p));
        }
    }
}

const LITERAL_HISTORY: &str = "search";
const REGEXP_HISTORY: &str = "regexp-search";

#[derive(Default)]
struct Rings {
    loaded: bool,
    literal: VecDeque<Arc<str>>,
    regexp: VecDeque<Arc<str>>,
}

impl Rings {
    fn of(&self, regexp: bool) -> &VecDeque<Arc<str>> {
        if regexp { &self.regexp } else { &self.literal }
    }

    fn from_history(entries: Vec<Arc<str>>) -> VecDeque<Arc<str>> {
        let mut ring: VecDeque<Arc<str>> = VecDeque::with_capacity(RING_MAX);
        for entry in entries {
            if ring.len() == RING_MAX {
                break;
            }
            if !entry.is_empty() && !ring.contains(&entry) {
                ring.push_back(entry);
            }
        }
        ring
    }

    fn add(&mut self, s: &str, regexp: bool) {
        if s.is_empty() {
            return;
        }
        let ring = if regexp {
            &mut self.regexp
        } else {
            &mut self.literal
        };
        ring.retain(|old| &**old != s);
        ring.push_front(Arc::from(s));
        ring.truncate(RING_MAX);
    }
}

/// Repeating in reverse preserves the accepted direction.
struct AcceptedSearch {
    query: Query,
    forward: bool,
    buffer: BufferId,
    version: Version,
    matches: BTreeMap<Pos, Range<Pos>>,
}

impl AcceptedSearch {
    fn at_end(session: &Session, forward: bool) -> Self {
        let top = session.top();
        let mut matches = BTreeMap::new();
        // Repeats skip the selected hit at its displayed caret, even after a backward search.
        let head = |point, range: &Range<Pos>| if session.select_match { range.end } else { point };
        if let Some(range) = top.matched() {
            matches.insert(head(top.point, &range), range);
        }
        for cursor in &top.others.cursors {
            if let Some(range) = &cursor.matched {
                matches.insert(head(cursor.point, range), range.clone());
            }
        }
        Self {
            query: top.query.clone(),
            forward,
            buffer: session.buffer,
            version: session.version,
            matches,
        }
    }

    /// Skips the last occurrence only at a saved endpoint in the same revision of the buffer.
    fn repeat_from(&self, frame: &mut Frame, buffer: BufferId, version: Version, text: &Text) -> Pos {
        frame.then_wrap = true;
        if self.buffer != buffer || self.version != version {
            return frame.point;
        }
        for cursor in &mut frame.others.cursors {
            cursor.matched = self.matches.get(&cursor.point).cloned();
        }
        frame.others.query = Some(frame.query.clone());
        frame.others.step = Some(frame.forward);
        let Some(m) = self.matches.get(&frame.point) else {
            return frame.point;
        };
        if !m.is_empty() {
            return if frame.forward { m.end } else { m.start };
        }
        past_empty(text, frame.point, frame.forward).unwrap_or_else(|| {
            frame.wrapped = true;
            if frame.forward { 0 } else { text.len() }
        })
    }
}

#[derive(Default)]
struct Searches {
    session: Option<Session>,
    rings: Rings,
    accepted: Option<Rc<AcceptedSearch>>,
    unit: Option<UnitId>,
}

fn searches(ed: &mut Editor) -> &mut Searches {
    ed.ext.get_or_default::<Searches>()
}

fn rings<'a>(cx: &'a mut Cx<'_>) -> &'a mut Rings {
    let loaded = cx.editor().ext.get::<Searches>().is_some_and(|s| s.rings.loaded);
    if !loaded {
        let literal = Rings::from_history(prompt::history::entries(cx, LITERAL_HISTORY));
        let regexp = Rings::from_history(prompt::history::entries(cx, REGEXP_HISTORY));
        let rings = &mut searches(cx.editor()).rings;
        *rings = Rings {
            loaded: true,
            literal,
            regexp,
        };
    }
    &mut searches(cx.editor()).rings
}

fn remember(cx: &mut Cx<'_>, s: &str, regexp: bool) {
    if s.is_empty() {
        return;
    }
    rings(cx).add(s, regexp);
    let history = if regexp { REGEXP_HISTORY } else { LITERAL_HISTORY };
    prompt::history::add(cx, history, s);
}

fn session(ed: &mut Editor) -> Option<&mut Session> {
    ed.ext.get_mut::<Searches>()?.session.as_mut()
}

pub(crate) fn active_in(ed: &Editor, view: Option<ViewId>) -> bool {
    ed.ext
        .get::<Searches>()
        .and_then(|state| state.session.as_ref())
        .is_some_and(|session| {
            Some(session.view) == view
                || session.expanded.as_ref().is_some_and(|expanded| {
                    ed.prompts
                        .get(expanded.prompt)
                        .is_some_and(|p| Some(p.view) == view)
                })
        })
}

fn searching(cx: &SegmentCx<'_>) -> Option<Cow<'static, str>> {
    let session = cx.editor.ext.get::<Searches>()?.session.as_ref()?;
    (session.view == cx.view.id).then_some(Cow::Borrowed(" Isearch"))
}

/// The press that opened the menu may already have ended the search ([`before_command`]).
fn stop_searching(cx: &mut Cx<'_>, view: ViewId) -> CmdResult {
    let here = cx
        .editor()
        .ext
        .get::<Searches>()
        .and_then(|searches| searches.session.as_ref())
        .is_some_and(|session| session.view == view);
    if here {
        end(cx, End::Done);
    }
    Ok(())
}

/// Mouse commands bypass the search keymap. End the search before it can intercept
/// keys meant for a prompt opened by the command.
fn before_command(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    let by_mouse = cx
        .core()
        .invocation()
        .is_some_and(|inv| inv.origin == InvokeOrigin::Mouse);
    if by_mouse && session(cx.editor()).is_some() {
        end(cx, End::Done);
    }
    Ok(Value::Nil)
}

const LIGHTER: LighterDef = LighterDef {
    name: "isearch",
    doc: "An incremental search runs in the window: the keys typed edit the \
          search string, `\\<search>\\[isearch.exit]` ends it at the match and `\\[isearch.abort]` goes back where it started.",
    show: searching,
    off: Some(stop_searching),
    placement: Placement::End,
};

fn not_searching() -> CmdError {
    CmdError::user("Not in isearch")
}

fn regex_message(e: &RegexError) -> Arc<str> {
    match e {
        RegexError::Syntax(_) => Arc::from("incomplete input"),
        other => Arc::from(other.to_string()),
    }
}

fn search_message(e: &SearchError) -> Arc<str> {
    match e {
        SearchError::Regex(e) => regex_message(e),
        SearchError::Cancelled => Arc::from("cancelled"),
    }
}

pub(crate) fn regex_syntax(ed: &Editor, buffer: BufferId, view: ViewId) -> Syntax {
    Syntax::from_option_name(&opt(ed, REGEX_SYNTAX, buffer, view)).unwrap_or(Syntax::TYPED_DEFAULT)
}

pub(crate) fn case_rule(ed: &Editor, buffer: BufferId, view: ViewId) -> Case {
    if opt(ed, CASE_FOLD, buffer, view) {
        Case::Smart
    } else {
        Case::Exact
    }
}

fn start(cx: &mut Cx<'_>, inv: &Invocation, forward: bool, regexp: bool) -> CmdResult {
    start_in(cx, inv, forward, regexp, SearchStart::Buffer)
}

#[derive(Clone, Copy)]
enum SearchStart<'a> {
    Buffer,
    Region,
    Cursors,
    Repeat(&'a AcceptedSearch),
}

// Quoting, compiling and echoing a seed all run before the first cancellable search.
const MAX_SEED_BYTES: usize = 64 * 1024;

const DISJOINT_REGION: &str = "Search needs a continuous selection";

/// A search bound or replacement scope can hold exactly one nonempty row.
pub(crate) fn single_row(text: &Text, block: ops::BlockEdit) -> Option<Range<Pos>> {
    let mut rows = block.pieces(text);
    let row = rows.next()?.range;
    (!row.is_empty() && rows.next().is_none()).then_some(row)
}

fn start_in(
    cx: &mut Cx<'_>,
    inv: &Invocation,
    forward: bool,
    regexp: bool,
    scoped: SearchStart<'_>,
) -> CmdResult {
    end(cx, End::Abandon);
    let buffer = cx
        .editor()
        .views
        .get(inv.view)
        .map(|v| v.buffer)
        .ok_or_else(|| CmdError::user(ned_core::view::WINDOW_CLOSED))?;
    // The frames' positions are in a committed version, which the edits made later map from.
    commit_buffer(cx, buffer);
    let ed = cx.editor();
    ed.flush(buffer);
    let replay = kbd_macro::executing(ed);
    let block = match scoped {
        SearchStart::Repeat(_) => None,
        _ => ops::selected_block(ed, inv)?,
    };
    let source = ed
        .buffers
        .get(buffer)
        .ok_or_else(|| CmdError::user("The buffer was killed"))?;
    let version = source.version();
    let sels = &ed.views[inv.view].sels;
    let opoint = sels.primary().head;
    let region = match block {
        Some(block) => single_row(source.text(), block),
        None if matches!(scoped, SearchStart::Repeat(_)) => None,
        None => crate::mark::active_range(sels),
    };
    let disjoint = block.is_some() && region.is_none();
    if disjoint && (!matches!(scoped, SearchStart::Buffer) || replay) {
        return Err(CmdError::user(DISJOINT_REGION));
    }
    let query = match scoped {
        SearchStart::Repeat(last) => last.query.clone(),
        _ => Query {
            text: String::new(),
            regexp,
            case: case_rule(ed, buffer, inv.view),
            lax: opt(ed, LAX_WHITESPACE, buffer, inv.view),
            syntax: regex_syntax(ed, buffer, inv.view),
        },
    };
    let (seed, bound) = match (scoped, &region) {
        (SearchStart::Buffer, Some(r)) if r.len() > MAX_SEED_BYTES => {
            if replay {
                return Err(CmdError::user("Search failed"));
            }
            // Retain the range for a later switch to searching within it.
            (Some(String::new()), None)
        }
        (SearchStart::Buffer, Some(r)) => {
            let slice = source
                .text()
                .get_slice(r.clone())
                .ok_or_else(ned_core::edit::prepared::changed)?;
            (Some(quoted(&slice.to_cow(), &query)), None)
        }
        (SearchStart::Region | SearchStart::Cursors, _) => (None, region.clone()),
        _ => (None, None),
    };
    let cursors = matches!(scoped, SearchStart::Cursors);
    let restore = (sels.len() > 1 || disjoint || cursors || (replay && sels.region.is_active()))
        .then(|| sels.snapshot());
    let point = match &bound {
        Some(b) if forward => b.start,
        Some(b) => b.end,
        None => opoint,
    };
    let mut frame = Frame {
        query,
        forward,
        point,
        other_end: None,
        found: Found::Yes,
        wrapped: false,
        error: None,
        origin: point,
        toggle_origin: None,
        barrier: point,
        turn_to: None,
        then_wrap: false,
        others: other_cursors(sels),
    };
    let repeat_from = match scoped {
        SearchStart::Repeat(last) => Some(last.repeat_from(&mut frame, buffer, version, source.text())),
        _ => None,
    };
    if disjoint || region.is_some() || repeat_from.is_some() {
        ops::deactivate(ed, inv.view);
    }
    show_scope(ed, inv.view, buffer, bound.clone());
    let select_match = opt(ed, SELECT_MATCH, buffer, inv.view);
    let transient = push_isearch_map(cx, inv.view, buffer)?;
    searches(cx.editor()).session = Some(Session {
        select_match,
        navigation: jumps::records_navigation(inv),
        view: inv.view,
        buffer,
        frame: inv.frame,
        transient,
        pending_map: None,
        opoint,
        current: frame,
        history: Vec::new(),
        compiled: None,
        memo: FailMemo::default(),
        pending: None,
        version,
        generation: next_generation(),
        count: None,
        counted: None,
        counting: None,
        note: None,
        ring_at: None,
        bound,
        seeded: region.zip(seed.clone()),
        finish: if cursors { Finish::Cursors } else { Finish::AtMatch },
        expanded: None,
        restore,
        others_pending: None,
        others_epoch: next_generation(),
        others_memo: FailMemo::default(),
        show_moved: false,
        key: None,
        suspended: false,
        yanked: false,
        picking_kill: false,
        editing: None,
    });
    if let Some(frame) = cx.editor().frames.get_mut(inv.frame) {
        frame.echo.isearch = true;
    }
    jumps::search_started(cx.editor(), inv);
    match seed {
        Some(text) if !text.is_empty() => extend(cx, &text, Instant::now(), true),
        _ => {
            if let Some(from) = repeat_from {
                search(cx, from, Instant::now());
            }
            show(cx);
            Ok(())
        }
    }
}

fn push_isearch_map(cx: &mut Cx<'_>, view: ViewId, buffer: BufferId) -> Result<TransientId, CmdError> {
    let keymap = cx
        .editor()
        .reg
        .keymaps
        .id(MAP)
        .ok_or_else(|| CmdError::user("The search keymap is not defined"))?;
    let id = push_transient(
        cx,
        Transient {
            keymap,
            keep: Keep::WhileInMap,
            timeout: None,
            on_exit: Some(Callback::Rust(Rc::new(|cx: &mut Cx<'_>, _: &[Value]| {
                end(cx, End::Done);
                Ok(Value::Nil)
            }))),
            echo: None,
        },
    );
    allow_ime(cx.editor(), id, view, buffer);
    Ok(id)
}

/// A mark-all scope grows with text typed at either edge.
pub(crate) fn scope_highlight(view: ViewId, range: Range<Pos>, face: FaceId) -> Decoration {
    Decoration {
        range,
        kind: DecorKind::Highlight { face },
        priority: SCOPE_PRIORITY,
        scope: DecorScope::View(view),
        gravity: (Gravity::Left, Gravity::Right),
        evaporate: false,
        data: None,
    }
}

/// Like the bound, the shading takes in no text typed at its edges.
fn show_scope(ed: &mut Editor, view: ViewId, buffer: BufferId, bound: Option<Range<Pos>>) {
    let (Some(ns), Some(face)) = (ed.reg.namespaces.id(SCOPE_NAMESPACE), ed.reg.faces.id(SCOPE_FACE)) else {
        return;
    };
    let decorations = bound
        .map(|range| Decoration {
            gravity: (Gravity::Right, Gravity::Left),
            ..scope_highlight(view, range, face)
        })
        .into_iter()
        .collect();
    ed.flush(buffer);
    if let Some(b) = ed.buffers.get_mut(buffer) {
        b.derived().decor.replace(ns, None, decorations);
    }
}

fn show(cx: &mut Cx<'_>) {
    display(cx, true);
}

fn display(cx: &mut Cx<'_>, place_point: bool) {
    let ed = cx.editor();
    let Some(s) = session(ed) else {
        return;
    };
    let generation = s.bump();
    let (view, buffer, version, bound) = (s.view, s.buffer, s.version, s.bound.clone());
    let (frame, expanded) = (s.frame, s.expanded.is_some());
    let top = s.top().clone();
    let searcher = if top.query.text.is_empty() {
        None
    } else {
        s.searcher().ok()
    };
    let regexp = top.query.regexp;
    // A pending search must leave point where edits in the focused window put it.
    let editing = expanded && ed.focused_view(frame) == Some(view);
    if place_point && !editing && ed.views.get(view).is_some_and(|v| v.buffer == buffer) {
        place(ed, view, top.point);
    }
    // Keep the last match's fold open when a search fails.
    let shown_at = top.matched().map(|m| m.start).or_else(|| top.last_match_start());
    crate::fold::search_shows(ed, buffer, view, shown_at);
    move_others(cx);
    update_pending_map(cx);
    let ed = cx.editor();
    if let Some((current_face, lazy_face)) = highlight_faces(ed, CURRENT_FACE) {
        let epoch = highlight_epoch(ed);
        let hl = MatchHighlight {
            view,
            searcher: searcher.clone(),
            current: top.matched(),
            current_face,
            lazy_face,
            version,
            epoch,
            bound: bound.clone(),
        };
        set_highlight(ed, buffer, Some(hl));
    }
    let grouped = searcher.as_ref().filter(|s| regexp && s.has_groups());
    let live = grouped.map(|searcher| Live {
        view,
        searcher: searcher.with_groups(),
        replacer: None,
        bound,
        version,
        first: 0,
        matches: false,
    });
    vregex::show(ed, live);
    show_others(ed);
    let pending = session(ed).is_some_and(|s| s.pending.is_some());
    match searcher.filter(|_| !pending && opt(ed, LAZY_COUNT, buffer, view)) {
        Some(searcher) => start_count(cx, generation, searcher, &top),
        None => echo_prompt(cx),
    }
    mirror_input(cx);
    publish(cx);
}

fn mirror_input(cx: &mut Cx<'_>) {
    let Some((prompt, text)) =
        session(cx.editor()).and_then(|s| Some((s.expanded.as_ref()?.prompt, s.top().query.text.clone())))
    else {
        return;
    };
    if prompt::buffer::input(cx.editor(), prompt).as_deref() != Some(text.as_str()) {
        // The prompt can close before its answer ends the expansion.
        let _ = prompt::buffer::set_input(cx, prompt, &text);
    }
}

fn echo_prompt(cx: &mut Cx<'_>) {
    let faces = LineFaces::of(cx.editor());
    let Some(s) = session(cx.editor()) else {
        return;
    };
    let count = s.count.filter(|(g, _)| *g == s.generation).map(|(_, c)| c);
    let top = s.top();
    let busy = s.pending.is_some() || s.others_pending.is_some();
    let mut suffix = prompt_suffix(top, busy, s.note);
    if !busy && s.show_moved {
        let moved = top.others.hits + usize::from(top.found == Found::Yes);
        suffix.push_str(&moved_note(moved, top.others.cursors.len() + 1));
    }
    match s.expanded.as_ref().map(|e| (e.prompt, e.input)) {
        Some((prompt, input)) => {
            let label = prompt_label(top, s.opoint, count);
            let ed = cx.editor();
            say_after(ed, input, &suffix);
            if prompt::buffer::label(ed, prompt).as_deref() != Some(label.as_str()) {
                // The prompt can close before its answer ends the expansion.
                let _ = prompt::buffer::set_label(cx, prompt, &label);
            }
        }
        None => {
            let line = echo_line(top, s.opoint, count, &suffix, faces);
            let frame = s.frame;
            prompt::echo::flash_styled(cx.editor(), frame, line);
        }
    }
}

fn say_after(ed: &mut Editor, input: BufferId, suffix: &str) {
    let ns = ned_core::decor::namespace(ed, LIST_NOTE_NAMESPACE);
    ed.flush(input);
    let Some(b) = ed.buffers.get_mut(input) else {
        return;
    };
    let end = b.text().len();
    let decorations: Vec<Decoration> = (!suffix.is_empty())
        .then(|| Decoration {
            range: end..end,
            kind: DecorKind::Inline {
                text: StyledText::plain(suffix, None),
                side: Side::After,
                cursor: CursorRel::BeforeText,
            },
            priority: 0,
            scope: DecorScope::Buffer,
            gravity: (Gravity::Right, Gravity::Right),
            evaporate: false,
            data: None,
        })
        .into_iter()
        .collect();
    b.derived().decor.replace(ns, None, decorations);
}

pub(crate) fn place(ed: &mut Editor, view: ViewId, at: Pos) {
    if ned_core::view::flushed_buffer_of(ed, view).is_err() {
        return;
    }
    let Some(v) = ed.views.get(view) else {
        return;
    };
    let at = ed.buffers.get(v.buffer).map_or(at, |b| inside(b.text(), at));
    if let Some(v) = ed.views.get_mut(view) {
        let i = v.sels.primary_index();
        let s = *v.sels.primary();
        v.sels.set(
            i,
            Selection {
                head: at,
                mark: s.mark,
                goal: None,
            },
        );
    }
}

fn cancel_pending(cx: &mut Cx<'_>) -> bool {
    let Some(pending) = session(cx.editor()).and_then(|s| s.pending.take()) else {
        return false;
    };
    pending.cancel.cancel();
    true
}

fn search_text(ed: &mut Editor) -> Option<Text> {
    let buffer = session(ed)?.buffer;
    Some(ed.buffers.get(buffer)?.text().clone())
}

/// A pending search keeps its own version so its hit can be checked after further edits.
fn follow_edits(cx: &mut Cx<'_>) {
    let ed = cx.editor();
    let Some(s) = ed.ext.get_mut::<Searches>().and_then(|x| x.session.as_mut()) else {
        return;
    };
    let Some(b) = ed.buffers.get(s.buffer) else {
        return;
    };
    if b.version() == s.version {
        return;
    }
    match b.changes().since(s.version) {
        Some(changes) => s.map(&changes),
        None => s.clamp(b.text()),
    }
    s.version = b.version();
    s.memo.clear();
    s.count = None;
}

/// Refresh highlights between keys or a version change hides the current match.
/// Pending searches follow edits when they settle.
fn text_changed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let changed = args.first().and_then(Value::as_buffer);
    let follows = session(cx.editor()).is_some_and(|s| Some(s.buffer) == changed && s.pending.is_none());
    if follows {
        follow_edits(cx);
        rehighlight(cx.editor());
    }
    Ok(Value::Nil)
}

fn rehighlight(ed: &mut Editor) {
    let Some(s) = session(ed) else {
        return;
    };
    let (view, buffer, version) = (s.view, s.buffer, s.version);
    let top = s.top();
    let current = top.matched();
    let others = top.others.matches();
    let bound = s.bound.clone();
    let epoch = highlight_epoch(ed);
    let Some(b) = ed.buffers.get_mut(buffer) else {
        return;
    };
    if let Some(hl) = b.ext.get_mut::<MatchHighlight>().filter(|hl| hl.view == view) {
        (hl.current, hl.version, hl.epoch, hl.bound) = (current, version, epoch, bound);
    }
    if let Some(o) = b.ext.get_mut::<OtherMatches>().filter(|o| o.view == view) {
        (o.matches, o.version) = (others, version);
    }
}

fn search(cx: &mut Cx<'_>, origin: Pos, key: Instant) {
    let Some(text) = search_text(cx.editor()) else {
        return;
    };
    let Some(s) = session(cx.editor()) else {
        return;
    };
    s.key = Some(key);
    let origin = s.within(origin);
    s.top_mut().origin = origin;
    let searcher = match s.searcher() {
        Ok(searcher) => searcher,
        Err(error) => {
            s.top_mut().error = Some(error);
            return;
        }
    };
    s.top_mut().error = None;
    let forward = s.top().forward;
    let buffer = s.buffer;
    if let Some(external) = external_text(cx.editor(), buffer) {
        let Some(s) = session(cx.editor()) else {
            return;
        };
        // Only cache failures over rows that have been read.
        if s.memo
            .fails(&text, searcher.pattern(), origin, direction(forward), false)
        {
            failed(s, &text, &searcher, origin);
            return;
        }
        s.top_mut().found = Found::Unknown;
        let generation = s.bump();
        let version = s.version;
        let scan = ExternalScan {
            external,
            searcher,
            origin,
            forward,
        };
        search_external(cx, generation, (text, version), scan);
        return;
    }
    let Some(s) = session(cx.editor()) else {
        return;
    };
    let outcome = match &s.bound {
        Some(bound) => bounded_step(&searcher, &s.memo, &text, (origin, forward), bound, key),
        None => step(&searcher, &s.memo, &text, origin, forward, key),
    };
    match outcome {
        Ok(Outcome::Found(hit)) if s.admits(&hit.range) => found(s, hit.range),
        Ok(Outcome::Found(_) | Outcome::NotFound) => failed(s, &text, &searcher, origin),
        Ok(Outcome::Pending(rest)) => {
            s.top_mut().found = Found::Unknown;
            let generation = s.bump();
            let version = s.version;
            continue_on_pool(cx, generation, version, rest, None);
        }
        Err(e) => s.top_mut().error = Some(search_message(&e)),
    }
    wrap_failing(cx, key);
}

fn wrap_failing(cx: &mut Cx<'_>, key: Instant) {
    if kbd_macro::executing(cx.editor()) {
        return;
    }
    let Some(s) = session(cx.editor()) else {
        return;
    };
    let top = s.top_mut();
    if top.found != Found::No || !top.then_wrap {
        return;
    }
    top.then_wrap = false;
    top.wrapped = true;
    let forward = top.forward;
    let from = buffer_end(cx, !forward);
    search(cx, from, key);
}

fn found(s: &mut Session, m: Range<Pos>) {
    let top = s.top_mut();
    top.found = Found::Yes;
    top.then_wrap = false;
    if let Some(forward) = top.turn_to.take() {
        top.forward = forward;
    }
    let (point, other) = if top.forward {
        (m.end, m.start)
    } else {
        (m.start, m.end)
    };
    top.point = point;
    top.other_end = Some(other);
}

fn failed(s: &mut Session, text: &Text, searcher: &Searcher, origin: Pos) {
    let back = s.below().map_or(s.opoint, |f| f.point);
    let top = s.top_mut();
    top.found = Found::No;
    top.point = back;
    let forward = top.forward;
    if let Some(turned) = top.turn_to.take() {
        top.forward = turned;
    }
    s.memo
        .record(text, searcher.pattern(), origin, direction(forward), false);
}

fn continue_on_pool(
    cx: &mut Cx<'_>,
    generation: u64,
    version: Version,
    rest: Search,
    expected: Option<Range<Pos>>,
) {
    let cancel = CancelToken::quit_scoped(&cx.services().interrupt.quit);
    let text = rest.text().clone();
    let result: SharedResult = rest
        .continue_on(&cx.services().cpu, cancel.clone())
        .map(move |found| {
            found.map(|hit| {
                let hit = hit.map(|hit| hit.range);
                if expected.is_some() && hit != expected {
                    Pooled::Changed
                } else {
                    Pooled::Searched { hit, read: None }
                }
            })
        })
        .boxed()
        .shared();
    pend(cx, generation, (text, version), cancel, result);
}

fn external_text(ed: &Editor, b: BufferId) -> Option<Arc<dyn ExternalText>> {
    ed.buffers.get(b)?.ext.get::<Arc<dyn ExternalText>>().cloned()
}

/// Unread rows in external text look like empty lines. Load them before searching.
struct ExternalScan {
    external: Arc<dyn ExternalText>,
    searcher: Searcher,
    origin: Pos,
    forward: bool,
}

fn search_external(cx: &mut Cx<'_>, generation: u64, (text, version): (Text, Version), scan: ExternalScan) {
    let cancel = CancelToken::quit_scoped(&cx.services().interrupt.quit);
    let pool = cx.services().cpu.clone();
    let budget = pool.budget();
    let base = text.clone();
    let job = pool.run(Prio::Interactive, cancel.clone(), move |tok| {
        let line = base.line_of(scan.origin.min(base.len()));
        let last = base.line_of(base.len()).saturating_add(1);
        let rows = if scan.forward {
            line..last
        } else {
            0..line.saturating_add(1)
        };
        let prepared = scan.external.materialize(&base, version, Some(rows), tok);
        let read = (!prepared.changes.is_empty()).then_some(prepared);
        let searched = read.as_ref().map_or(&base, |p| &p.result);
        // Text brought in at the origin lies after it, in either direction.
        let origin = read
            .as_ref()
            .map_or(scan.origin, |p| p.changes.map(scan.origin, Assoc::Before));
        let hit = scan
            .searcher
            .search(searched, origin, direction(scan.forward), false)
            .run_in(&budget, tok)?
            .map(|hit| hit.range);
        Ok(Pooled::Searched { hit, read })
    });
    let result: SharedResult = async move { job.await.map_err(|_| SearchError::Cancelled)? }
        .boxed()
        .shared();
    pend(cx, generation, (text, version), cancel, result);
}

/// A search key can still correct a miss. Any other key must go through
/// `settle_other` while a cursor is waiting or replay has no usable result.
/// The ordinary map's exit hook runs too late to refuse that key.
fn update_pending_map(cx: &mut Cx<'_>) {
    let ed = cx.editor();
    let replay = kbd_macro::executing(ed);
    let Some(s) = session(ed) else {
        return;
    };
    let needed = !s.suspended
        && (s.pending.is_some() || s.others_pending.is_some() || (replay && s.top().replay_failed()));
    if !needed {
        if let Some(id) = s.pending_map.take() {
            pop_transient(cx, id);
        }
        return;
    }
    if s.pending_map.is_some() {
        return;
    }
    let owner = s.transient;
    let Some(keymap) = ed.reg.keymaps.id(PENDING_MAP) else {
        return;
    };
    let id = push_transient(
        cx,
        Transient {
            keymap,
            keep: Keep::Pred(Rc::new(move |ed| {
                ed.ext
                    .get::<Searches>()
                    .and_then(|state| state.session.as_ref())
                    .is_some_and(|s| s.transient == owner)
            })),
            timeout: None,
            on_exit: None,
            echo: None,
        },
    );
    if let Some(s) = session(cx.editor()) {
        s.pending_map = Some(id);
    }
}

fn pend(
    cx: &mut Cx<'_>,
    generation: u64,
    (text, version): (Text, Version),
    cancel: CancelToken,
    result: SharedResult,
) {
    if let Some(s) = session(cx.editor()) {
        s.pending = Some(Pending {
            generation,
            text,
            version,
            cancel,
            result: result.clone(),
        });
    }
    cx.spawn(TaskScope::Detached, "isearch.continue", move |core| {
        Box::pin(async move {
            let outcome = result.await;
            // The editor is never borrowed here: the task runs between the loop's turns.
            let _ = core.update(|cx| settle(cx, generation, outcome));
        })
    });
}

/// Both the background task and a waiting command can try to settle the same generation.
fn settle(cx: &mut Cx<'_>, generation: u64, outcome: Result<Pooled, SearchError>) {
    let Some(s) = session(cx.editor()) else {
        return;
    };
    if s.pending.as_ref().is_none_or(|p| p.generation != generation) {
        return;
    }
    let buffer = s.buffer;
    let Some(mut pending) = s.pending.take() else {
        return;
    };
    cx.editor().flush(buffer);
    let outcome = match outcome {
        // Only a hit needs a retry if the newly read rows can no longer be applied.
        Ok(Pooled::Searched {
            hit,
            read: Some(prepared),
        }) => match external::apply(cx, buffer, prepared) {
            Ok(Some((text, version))) => {
                (pending.text, pending.version) = (text, version);
                Some(Ok(hit))
            }
            Ok(None) if hit.is_none() => Some(Ok(None)),
            Ok(None) => None,
            Err(err) => {
                if let Some(s) = session(cx.editor()) {
                    s.top_mut().error = Some(Arc::from(err.to_string()));
                }
                show(cx);
                return;
            }
        },
        Ok(Pooled::Searched { hit, read: None }) => Some(Ok(hit)),
        Ok(Pooled::Changed) => None,
        Err(err) => Some(Err(err)),
    };
    // Map the bounds and origin before checking the hit.
    follow_edits(cx);
    let outcome = outcome.and_then(|result| in_current_text(cx.editor(), buffer, pending.version, result));
    let Some(s) = session(cx.editor()) else {
        return;
    };
    let mut quit = false;
    match outcome {
        Some(Ok(Current::Checking(rest, expected))) => {
            let generation = s.bump();
            let version = s.version;
            continue_on_pool(cx, generation, version, rest, Some(expected));
            return;
        }
        Some(Ok(Current::Ready(Some(range)))) if s.admits(&range) => found(s, range),
        Some(Ok(_)) => {
            let origin = s.top().origin;
            if let Ok(searcher) = s.searcher() {
                failed(s, &pending.text, &searcher, origin);
            }
            wrap_failing(cx, Instant::now());
        }
        Some(Err(SearchError::Cancelled)) => {
            s.top_mut().found = Found::No;
            quit = true;
        }
        Some(Err(e @ SearchError::Regex(_))) => s.top_mut().error = Some(search_message(&e)),
        None => {
            let origin = s.top().origin;
            search(cx, origin, Instant::now());
        }
    }
    if quit {
        drop_failing(cx);
    }
    show(cx);
}

enum Current {
    Ready(Option<Range<Pos>>),
    Checking(Search, Range<Pos>),
}

/// A miss stands until the next key. Only retry a hit that cannot be mapped and
/// verified within the current region (or up to the origin for backward searches).
fn in_current_text(
    ed: &mut Editor,
    buffer: BufferId,
    version: Version,
    outcome: Result<Option<Range<Pos>>, SearchError>,
) -> Option<Result<Current, SearchError>> {
    let hit = match outcome {
        Ok(Some(hit)) => hit,
        Ok(None) => return Some(Ok(Current::Ready(None))),
        Err(err) => return Some(Err(err)),
    };
    let b = ed.buffers.get(buffer)?;
    if b.version() == version {
        return Some(Ok(Current::Ready(Some(hit))));
    }
    let changes = b.changes().since(version)?;
    let mapped = map_match(&hit, &changes);
    let text = b.text().clone();
    let s = session(ed)?;
    if !s.admits(&mapped) {
        return None;
    }
    let limit = if s.top().forward {
        s.bound.as_ref().map_or(text.len(), |b| b.end)
    } else {
        let origin = s.top().origin;
        if mapped.start >= origin {
            return None;
        }
        origin
    };
    match still_matches(&s.searcher().ok()?, &text, &mapped, limit, &changes) {
        Ok(Outcome::Found(hit)) => Some(Ok(Current::Ready(Some(hit.range)))),
        Ok(Outcome::NotFound) => None,
        Ok(Outcome::Pending(rest)) => Some(Ok(Current::Checking(rest, mapped))),
        Err(err) => Some(Err(err)),
    }
}

/// A regexp can start with a miss or a syntax error and still match when complete.
async fn accept_search(core: &AsyncCx) -> CmdResult {
    settled(core).await?;
    core.update(|cx| {
        let replay = kbd_macro::executing(cx.editor());
        let s = session(cx.editor()).ok_or_else(not_searching)?;
        if replay && s.top().replay_failed() {
            end(cx, End::Cancel);
            return Err(CmdError::user("Search failed"));
        }
        Ok(())
    })?
}

/// Hold the input gate while waiting so typed-ahead keys act at the match.
/// Settling a hit after an edit can start another search.
async fn settled(core: &AsyncCx) -> CmdResult {
    loop {
        let running = core.update(|cx| {
            follow_edits(cx);
            session(cx.editor())
                .and_then(|s| s.pending.as_ref())
                .map(|p| (p.generation, p.result.clone()))
        })?;
        if let Some((generation, result)) = running {
            let outcome = result.await;
            core.update(|cx| settle(cx, generation, outcome))?;
            continue;
        }
        let others = core.update(|cx| {
            session(cx.editor())
                .and_then(|s| s.others_pending.as_ref())
                .map(|p| (p.epoch, p.result.clone()))
        })?;
        let Some((epoch, result)) = others else {
            return Ok(());
        };
        let found = result.await;
        core.update(|cx| others_settled(cx, epoch, found))?;
    }
}

/// Skip cancelled frames too, so quitting lands on a match the user saw.
fn drop_failing(cx: &mut Cx<'_>) {
    let Some(s) = session(cx.editor()) else {
        return;
    };
    s.note = None;
    while (s.top().found != Found::Yes || s.top().error.is_some()) && s.pop() {}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum End {
    /// Save a non-empty query in the ring even on failure.
    Done,
    /// Continue in another command without applying `search.select_match`.
    Handover,
    /// Keep the opening selections until all matches have been accepted.
    Cursors,
    /// As `Handover` for query-replace, with the mark pushed silently.
    Edit,
    /// A single repeat has settled. Its result stays in the echo area.
    Repeat,
    Cancel,
    Abandon,
}

pub(crate) struct Ended {
    pub view: ViewId,
    pub buffer: BufferId,
    pub query: Query,
    pub forward: bool,
    pub matched: Option<Range<Pos>>,
    pub point: Pos,
    pub bound: Option<Range<Pos>>,
}

fn end(cx: &mut Cx<'_>, how: End) -> Option<Ended> {
    follow_edits(cx);
    drop_list(cx);
    let ed = cx.editor();
    let searches = ed.ext.get_mut::<Searches>()?;
    let s = searches.session.take()?;
    let top = &s.current;
    let at_match = !matches!(how, End::Cancel | End::Abandon);
    // The query can be seeded directly from a selection. Keep decrypted text
    // out of both the repeat command and the persistent search history.
    let retain = at_match && ed.buffers.get(s.buffer).is_some_and(|b| !b.is_decrypted());
    if retain && !top.query.text.is_empty() {
        let forward = if how == End::Repeat {
            searches
                .accepted
                .as_ref()
                .map_or(top.forward, |last| last.forward)
        } else {
            top.forward
        };
        searches.accepted = Some(Rc::new(AcceptedSearch::at_end(&s, forward)));
    }
    if retain && how != End::Repeat {
        remember(cx, &top.query.text, top.query.regexp);
    }
    let ed = cx.editor();
    if let Some(frame) = ed.frames.get_mut(s.frame) {
        frame.echo.isearch = false;
    }
    if let Some(counting) = &s.counting {
        counting.cancel.cancel();
    }
    set_highlight(ed, s.buffer, None);
    if let Some(b) = ed.buffers.get_mut(s.buffer) {
        b.ext.remove::<OtherMatches>();
    }
    if let Some(pending) = &s.others_pending {
        pending.cancel.cancel();
    }
    vregex::show(ed, None);
    show_scope(ed, s.view, s.buffer, None);
    let point = if how == End::Cancel { s.opoint } else { top.point };
    if ed.views.get(s.view).is_some_and(|v| v.buffer == s.buffer) {
        place(ed, s.view, point);
    }
    crate::fold::search_ended(ed, point, at_match);
    if let (End::Cancel | End::Cursors, Some(restore), Some(v)) = (
        how,
        &s.restore,
        ed.views.get_mut(s.view).filter(|v| v.buffer == s.buffer),
    ) {
        v.sels.restore(restore);
    }
    match how {
        _ if !s.navigation => {}
        End::Done | End::Handover | End::Cursors | End::Edit | End::Repeat => {
            jumps::search_ended(ed, s.frame, true)
        }
        End::Cancel => jumps::search_ended(ed, s.frame, false),
        // A new search replaces this one and inherits its origin.
        End::Abandon => {}
    }
    let primary = top.matched();
    if s.select_match
        && matches!(how, End::Done | End::Repeat)
        && top.found == Found::Yes
        && (primary.is_some() || top.others.cursors.iter().any(|c| c.matched.is_some()))
        && let Some(v) = ed.views.get_mut(s.view).filter(|v| v.buffer == s.buffer)
    {
        let mut snapshot = v.sels.snapshot();
        let selection = |range: &Range<Pos>| crate::cursors::region_selection(range, true);
        let head = primary.as_ref().map_or(Selection::at(top.point), selection);
        snapshot.sels = std::iter::once(head)
            .chain(
                top.others
                    .cursors
                    .iter()
                    .map(|c| c.matched.as_ref().map_or(Selection::at(c.point), selection)),
            )
            .collect();
        snapshot.primary = 0;
        snapshot.region = RegionState::Temporary;
        v.sels.restore(&snapshot);
    }
    let pushed = at_match && point != s.opoint && mark_start(ed, s.view, s.buffer, s.opoint);
    if pushed && !matches!(how, End::Edit | End::Repeat) {
        ed.message("Mark saved where search started");
    } else if !matches!(how, End::Abandon | End::Repeat) {
        clear_prompt(ed, s.frame);
    }
    if let Some(pending) = &s.pending {
        pending.cancel.cancel();
    }
    if let Some(transient) = s.pending_map {
        pop_transient(cx, transient);
    }
    pop_transient(cx, s.transient);
    Some(Ended {
        view: s.view,
        buffer: s.buffer,
        matched: top.matched(),
        forward: top.forward,
        query: s.current.query,
        point,
        bound: s.bound,
    })
}

pub(crate) fn mark_start(ed: &mut Editor, view: ViewId, buffer: BufferId, opoint: Pos) -> bool {
    ed.flush(buffer);
    let Some(v) = ed.views.get(view).filter(|v| v.buffer == buffer) else {
        return false;
    };
    if v.sels.region.is_active() {
        return false;
    }
    let old = v.sels.primary().mark;
    ops::push_mark(ed, buffer, old, opoint);
    if let Some(v) = ed.views.get_mut(view) {
        let i = v.sels.primary_index();
        let head = v.sels.primary().head;
        v.sels.set(
            i,
            Selection {
                head,
                mark: Some(opoint),
                goal: None,
            },
        );
    }
    true
}

fn clear_prompt(ed: &mut Editor, frame: FrameId) {
    if let Some(f) = ed.frames.get_mut(frame) {
        f.echo.message = None;
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    reg.face(CURRENT_FACE, palette_face(Some("bg"), Some("fg")));
    reg.face(LAZY_FACE, palette_face(Some("fg"), Some("fg-dim")));
    reg.face(SCOPE_FACE, palette_face(None, Some("bg-alt")));
    let failing_tag = FaceSpec {
        inherit: smallvec::smallvec![
            ensure_face(reg.editor(), FAILING_FACE),
            ensure_face(reg.editor(), TAG_FACE),
        ],
        ..FaceSpec::default()
    };
    reg.face(FAILING_TAG_FACE, failing_tag);
    ned_core::decor::namespace(reg.editor(), SCOPE_NAMESPACE);
    reg.decorator(HIGHLIGHT_NAMESPACE, Box::new(LazyHighlight));
    define_lighter(reg, LIGHTER);
    reg.on(Subscription {
        id: Default::default(),
        kind: EventKind::CommandPre,
        priority: 0,
        scope: Scope::Global,
        once: false,
        is_async: false,
        callback: Callback::Rust(Rc::new(before_command)),
        owner: reg.unit(),
    });
    // Terminal output can change the text during a search in copy mode.
    subscribe_with(
        reg,
        Subscription {
            id: Default::default(),
            kind: EventKind::BufferChanged,
            priority: 0,
            scope: Scope::Global,
            once: false,
            is_async: false,
            callback: Callback::Rust(Rc::new(text_changed)),
            owner: reg.unit(),
        },
        SubOptions {
            kinds: Some(BufferKinds::DEFAULT.union(BufferKinds::TERMINAL)),
            about: None,
        },
    );
    for (name, place, doc, run) in SYNC_COMMANDS {
        // Marking every match creates its own cursors.
        let flags = if name.starts_with("cursors.") {
            CmdFlags::MC_BLOCKED
        } else if name.starts_with("search.") {
            CmdFlags::empty()
        } else {
            CmdFlags::NO_REPEAT
        };
        reg.command(CommandDef::at(*place, name, doc, Handler::Sync(*run)).with_flags(flags))?;
    }
    for (name, place, doc, run) in ASYNC_COMMANDS {
        reg.command(CommandDef::at(*place, name, doc, Handler::Async(*run)).with_flags(CmdFlags::NO_REPEAT))?;
    }
    map::define_predicate(
        reg,
        MAP,
        map::Predicate::Key(|ctx| active_in(ctx.editor(), ctx.view())),
    )?;
    map::define_predicate(
        reg,
        "search-in-menu",
        map::Predicate::Key(|ctx| {
            active_in(ctx.editor(), ctx.view()) && ned_core::menu::engine::top(ctx.editor()).is_some()
        }),
    )?;
    map::define_predicate(reg, EDITING_STRING, map::Predicate::Key(editing_string))?;
    map::define_predicate(reg, PICKING_KILL, map::Predicate::Key(picking_kill))?;
    install_maps(reg)
}

fn install_maps(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let isearch = map::define(reg, MAP, Some(Arc::from("The keys of a running search.")), None)?;
    map::define(
        reg,
        PENDING_MAP,
        Some(Arc::from(
            "While a search runs on the CPU pool: a key that leaves it waits for it.",
        )),
        Some(&[isearch]),
    )?;
    let prompt = reg.keymap(prompt::PROMPT_MAP);
    map::define(
        reg,
        LIST_MAP,
        Some(Arc::from(
            "An expanded search's prompt: isearch's keys act on the listed matches, the motions on its rows.",
        )),
        Some(&[prompt]),
    )?;
    Ok(())
}
