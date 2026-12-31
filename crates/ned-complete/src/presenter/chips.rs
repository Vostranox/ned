// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Picker chips narrow by candidate kind. The source ranks matches and counts
//! all kinds even when the session shows only one.

use std::cell::{Cell, RefCell};
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use ned_base::{FaceId, Prio, PromptId, ViewId};
use ned_core::command::dispatch::{PointerSink, ResolvedCall};
use ned_core::command::invocation::InvokeOrigin;
use ned_core::command::{
    ArgValue, Args, CmdError, CmdResult, CommandDef, Handler, Invocation, Prefix, StaticPlace,
};
use ned_core::face::{ColorRef, FaceSpec, Weight};
use ned_core::prompt;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::TaskScope;
use ned_core::value::Value;
use ned_core::view::pointer::{Hit, HitArea, HitTarget, InputEvent, MouseButton, PointerKind};
use ned_core::{Cx, Editor};
use ned_display::{InputOrigin, KeySeq};
use ned_match::Pattern;
use smallvec::SmallVec;

use super::Model;
use super::canvas::Canvas;
use super::render::{self, AnnotationAt, Faces, RowLayout, cells};
use crate::input;
use crate::session;
use crate::source::{Candidate, CandidateBatch, CandidateSink, Category, Source, SourceRequest, deliver};

pub const ALL: char = '*';

pub const MAP: &str = "picker:help-search";

pub const CHIP: &str = "picker.chip";

pub const CHIP_FACE: &str = "picker-chip";

pub const CURRENT_FACE: &str = "picker-chip-current";

pub const EMPTY_FACE: &str = "picker-chip-empty";

const CHIP_GAP: usize = 1;

/// Keep in sync with `render`'s annotation gap.
const FIELDS_GAP: usize = 2;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Kind {
    /// Its narrowing key, which its candidates carry ([`Candidate::narrow`]).
    pub key: char,
    pub name: Arc<str>,
    pub tag: Arc<str>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Click {
    Kind(Option<char>),
    /// Index of the `… more` row among visible rows.
    More(usize),
}

type Spot = (Range<usize>, Click);

#[derive(Debug, Default)]
struct Spots {
    /// The card's list float, and the window of the prompt it shows.
    views: Option<(ViewId, ViewId)>,
    spots: Vec<Spot>,
}

#[derive(Debug)]
pub struct Board {
    kinds: Vec<Kind>,
    first: Option<char>,
    origin: ViewId,
    prompt: Cell<Option<PromptId>>,
    /// Counts in `kinds` order and the total.
    counts: RefCell<(Vec<usize>, usize)>,
    spots: RefCell<Spots>,
    /// Only this kind has been indexed so far.
    indexed_kind: Cell<Option<char>>,
}

impl Board {
    pub fn new(kinds: Vec<Kind>, first: Option<char>, origin: ViewId) -> Board {
        let none = vec![0; kinds.len()];
        Board {
            kinds,
            first,
            origin,
            prompt: Cell::new(None),
            counts: RefCell::new((none, 0)),
            indexed_kind: Cell::new(None),
            spots: RefCell::default(),
        }
    }

    /// An absent key keeps the opening kind. `ALL` explicitly clears it.
    pub fn current(&self, narrow: Option<char>) -> Option<char> {
        match narrow {
            Some(ALL) => None,
            Some(key) => Some(key),
            None => self.first,
        }
    }

    fn named(&self, narrowed: Option<&str>) -> Option<char> {
        match narrowed {
            None => self.first,
            Some(name) => self
                .kinds
                .iter()
                .find(|k| k.name.eq_ignore_ascii_case(name))
                .map(|k| k.key),
        }
    }

    fn kind(&self, key: char) -> Option<&Kind> {
        self.kinds.iter().find(|k| k.key == key)
    }

    fn place(&self, key: Option<char>) -> usize {
        key.and_then(|key| self.kinds.iter().position(|k| k.key == key))
            .unwrap_or(self.kinds.len())
    }

    fn set_counts(&self, counts: Vec<usize>, total: usize, cancel: &ned_base::CancelToken) {
        if cancel.is_cancelled() {
            return;
        }
        *self.counts.borrow_mut() = (counts, total);
    }

    /// Until the full index loads, counts outside the opening kind are unknown.
    fn chips(&self, current: Option<char>) -> Vec<Chip> {
        let (counts, total) = &*self.counts.borrow();
        let all = Chip {
            key: None,
            text: if self.indexed_kind.get().is_some() {
                " All ".to_owned()
            } else {
                chip_text("All", *total)
            },
            count: *total,
            current: current.is_none(),
        };
        let kinds = self.kinds.iter().zip(counts).map(|(kind, &count)| Chip {
            key: Some(kind.key),
            text: if self.indexed_kind.get().is_some_and(|k| k != kind.key) {
                format!(" {} ", kind.name)
            } else {
                chip_text(&kind.name, count)
            },
            count,
            current: current == Some(kind.key),
        });
        std::iter::once(all).chain(kinds).collect()
    }

    /// Keep unindexed kinds reachable and the current kind in the cycle even at zero matches.
    fn stepped(&self, current: Option<char>, step: isize) -> Option<char> {
        let shown: Vec<Option<char>> = self
            .chips(current)
            .into_iter()
            .filter(|chip| {
                self.indexed_kind.get().is_some() || chip.key.is_none() || chip.count > 0 || chip.current
            })
            .map(|chip| chip.key)
            .collect();
        let at = shown.iter().position(|key| *key == current).unwrap_or(0);
        let len = isize::try_from(shown.len()).unwrap_or(1).max(1);
        let next = (isize::try_from(at).unwrap_or(0) + step).rem_euclid(len);
        shown.get(usize::try_from(next).unwrap_or(0)).copied().flatten()
    }

    fn chosen(current: Option<char>, choice: Option<char>) -> char {
        match choice {
            Some(key) if current != Some(key) => key,
            _ => ALL,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Chip {
    key: Option<char>,
    text: String,
    count: usize,
    current: bool,
}

fn chip_text(name: &str, count: usize) -> String {
    format!(" {name} {count} ")
}

fn lay_out(texts: &[&str], width: usize) -> Vec<Vec<usize>> {
    let mut lines: Vec<Vec<usize>> = vec![Vec::new()];
    let mut used = 0;
    for (n, text) in texts.iter().enumerate() {
        if used > 0 && used + CHIP_GAP + cells(text) > width {
            lines.push(Vec::new());
            used = 0;
        }
        used += cells(text) + if used > 0 { CHIP_GAP } else { 0 };
        if let Some(line) = lines.last_mut() {
            line.push(n);
        }
    }
    lines
}

#[derive(Default)]
struct Boards(Vec<Rc<Board>>);

/// The prompt claims its board on opening, even in layouts that do not draw chips.
pub fn attach(ed: &mut Editor, board: Rc<Board>) {
    let boards = ed.ext.get_or_default::<Boards>();
    boards
        .0
        .retain(|b| b.prompt.get().is_some() || b.origin != board.origin);
    boards.0.push(board);
}

pub(crate) fn claim(ed: &Editor, prompt: PromptId, origin: ViewId) {
    if let Some(boards) = ed.ext.get::<Boards>()
        && let Some(board) = boards
            .0
            .iter()
            .find(|b| b.prompt.get().is_none() && b.origin == origin)
    {
        board.prompt.set(Some(prompt));
    }
}

pub(crate) fn detach(ed: &mut Editor, prompt: PromptId) {
    if let Some(boards) = ed.ext.get_mut::<Boards>() {
        boards.0.retain(|b| b.prompt.get() != Some(prompt));
    }
}

/// Look up the board by prompt because rendering takes the session out of the registry.
fn find(ed: &Editor, prompt: PromptId) -> Option<Rc<Board>> {
    ed.ext
        .get::<Boards>()?
        .0
        .iter()
        .find(|b| b.prompt.get() == Some(prompt))
        .cloned()
}

#[derive(Clone, Copy, Debug)]
struct ChipFaces {
    chip: Option<FaceId>,
    current: Option<FaceId>,
    empty: Option<FaceId>,
}

pub(crate) struct Chips {
    board: Rc<Board>,
    current: Option<char>,
    faces: ChipFaces,
}

pub(crate) fn of_prompt(ed: &Editor, prompt: ViewId, narrowed: Option<&str>) -> Option<Chips> {
    let board = find(ed, prompt::buffer::of_view(ed, prompt)?)?;
    let current = board.named(narrowed);
    let id = |name: &str| ed.reg.faces.id(name);
    let faces = ChipFaces {
        chip: id(CHIP_FACE),
        current: id(CURRENT_FACE),
        empty: id(EMPTY_FACE),
    };
    Some(Chips {
        board,
        current,
        faces,
    })
}

/// The chip text and wrapping used for both page height and painting.
pub(super) struct ChipRows {
    board: Rc<Board>,
    faces: ChipFaces,
    chips: Vec<Chip>,
    lines: Vec<Vec<usize>>,
}

impl Chips {
    pub(super) fn layout(self, width: usize) -> ChipRows {
        let chips = self.board.chips(self.current);
        let texts: Vec<_> = chips.iter().map(|c| c.text.as_str()).collect();
        let lines = lay_out(&texts, width);
        ChipRows {
            board: self.board,
            faces: self.faces,
            chips,
            lines,
        }
    }
}

impl ChipRows {
    pub(super) fn height(&self) -> usize {
        self.lines.len() + 1
    }

    pub(super) fn write(
        &self,
        canvas: &mut Canvas,
        model: &Model<'_>,
        (width, height): (usize, usize),
        faces: &Faces,
        (views, rule): ((ViewId, ViewId), &Canvas),
    ) {
        let mut spots = Vec::new();
        self.block_into(canvas, rule, &mut spots);
        self.rows_into(canvas, model, (width, height), faces, &mut spots);
        *self.board.spots.borrow_mut() = Spots {
            views: Some(views),
            spots,
        };
    }

    fn block_into(&self, canvas: &mut Canvas, rule: &Canvas, spots: &mut Vec<Spot>) {
        self.row_into(canvas, spots);
        canvas.newline();
        canvas.append(rule);
    }

    fn face_of(&self, chip: &Chip) -> Option<FaceId> {
        if chip.current {
            self.faces.current
        } else if chip.count == 0 {
            self.faces.empty
        } else {
            self.faces.chip
        }
    }

    fn row_into(&self, canvas: &mut Canvas, spots: &mut Vec<Spot>) {
        for (n, line) in self.lines.iter().enumerate() {
            if n > 0 {
                canvas.newline();
            }
            for (i, &at) in line.iter().enumerate() {
                if i > 0 {
                    canvas.push(&" ".repeat(CHIP_GAP), None);
                }
                let chip = &self.chips[at];
                let start = canvas.text().len();
                canvas.push(&chip.text, self.face_of(chip));
                spots.push((start..canvas.text().len(), Click::Kind(chip.key)));
            }
        }
    }

    /// Allow a blank inside each end of the tag and one before the name.
    fn tag_cells(&self) -> usize {
        self.board.kinds.iter().map(|k| cells(&k.tag)).max().unwrap_or(0) + 3
    }

    fn rows_into(
        &self,
        canvas: &mut Canvas,
        model: &Model<'_>,
        (width, height): (usize, usize),
        faces: &Faces,
        spots: &mut Vec<Spot>,
    ) {
        let rows = &model.rows;
        let end = render::visible_end(model, height);
        let lead = self.tag_cells();
        let room = width.saturating_sub(lead);
        let widest = (model.first..end)
            .filter_map(|k| rows.get(k))
            .map(|c| cells(&c.text))
            .max()
            .unwrap_or(0);
        let layout = RowLayout {
            width: room,
            annotation: model
                .annotate
                .then_some(AnnotationAt::Right((widest + FIELDS_GAP).min(room / 2))),
            path: false,
            icons: false,
            places: true,
            lines: model.strip_groups,
        };
        let mut highlights = Vec::new();
        for k in model.first..end {
            let Some(candidate) = rows.get(k) else {
                break;
            };
            if rows.title_before(k, model.first)
                && let Some(group) = candidate.group.as_deref()
            {
                render::group_title(canvas, group, width, faces);
                canvas.newline();
            }
            if Some(k) == model.selected {
                canvas.mark_current();
            }
            let start = canvas.text().len();
            if candidate.narrow.is_none() {
                canvas.push(&" ".repeat(lead), None);
                row_into(canvas, candidate, (rows, faces), &mut highlights, layout);
                spots.push((start..canvas.text().len(), Click::More(k)));
            } else {
                let tag = candidate
                    .narrow
                    .and_then(|key| self.board.kind(key))
                    .map_or("", |kind| &kind.tag);
                let pad = " ".repeat(lead.saturating_sub(cells(tag) + 3));
                canvas.push(&format!(" {tag}{pad} "), self.faces.chip);
                spots.push((start..canvas.text().len(), Click::Kind(candidate.narrow)));
                canvas.push(" ", None);
                row_into(canvas, candidate, (rows, faces), &mut highlights, layout);
            }
            if k + 1 < end {
                canvas.newline();
            }
        }
    }
}

/// Measure field positions relative to the start of the row after its tag.
fn row_into(
    canvas: &mut Canvas,
    candidate: &Candidate,
    (rows, faces): (&render::Rows<'_>, &Faces),
    highlights: &mut Vec<ned_match::Highlight>,
    layout: RowLayout,
) {
    let mut row = Canvas::new();
    render::candidate_row(
        &mut row,
        (candidate, &candidate.text),
        rows,
        faces,
        highlights,
        layout,
    );
    canvas.append(&row);
}

#[derive(Clone)]
pub struct Entry {
    /// Set `narrow` to the kind's key. Untagged rows act as `… more` buttons.
    pub candidate: Candidate,
    /// Searchable text beyond the name and annotation.
    pub body: Arc<str>,
    /// Group title when listing this kind without input.
    pub section: Option<Arc<str>>,
}

#[derive(Clone)]
pub struct Section {
    pub title: Arc<str>,
    pub rows: Vec<Candidate>,
    pub shown: usize,
}

impl Section {
    fn hidden(&self) -> usize {
        self.rows.len().saturating_sub(self.shown)
    }

    /// A single hidden row would fit in the space taken by `… more`.
    fn capped(&self) -> bool {
        self.hidden() >= 2
    }

    fn more_text(&self) -> String {
        format!("… {} more", self.hidden())
    }
}

/// Declaration order determines rank.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Rank {
    Exact,
    Prefix,
    Name,
    Doc,
    Body,
}

fn rank(entry: &Entry, pattern: &Pattern, typed: &str) -> Option<Rank> {
    let name = &*entry.candidate.text;
    if pattern.is_match(name) {
        let starts = name
            .get(..typed.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(typed));
        // Only the name itself is exact: the key `m` before `M`.
        return Some(if name == typed {
            Rank::Exact
        } else if starts {
            Rank::Prefix
        } else {
            Rank::Name
        });
    }
    if entry
        .candidate
        .annotation
        .as_deref()
        .is_some_and(|a| pattern.is_match(a))
    {
        return Some(Rank::Doc);
    }
    (!entry.body.is_empty() && pattern.is_match(&entry.body)).then_some(Rank::Body)
}

/// Highlighting every row of a large index costs more than matching.
const HIGHLIGHTED: usize = 1000;

/// Split large indexes across CPU jobs to keep up with typing.
const CHUNK: usize = 8192;

struct Index {
    entries: Box<[Entry]>,
    /// Kind index per entry, or the number of kinds for untagged rows.
    places: Box<[usize]>,
    counts: Vec<usize>,
}

enum Query {
    List,
    Match { pattern: Pattern, typed: String },
}

/// What a row sorts by: its rank, its kind's place, its name's length, its place in the index.
type HitKey = (Rank, usize, usize, usize);

struct Ranked {
    counts: Vec<usize>,
    total: usize,
    hits: Vec<HitKey>,
}

struct Merged {
    counts: Vec<usize>,
    total: usize,
    hits: Arc<[HitKey]>,
}

impl Index {
    fn new(entries: Vec<Entry>, board: &Board) -> Index {
        let places: Box<[usize]> = entries.iter().map(|e| board.place(e.candidate.narrow)).collect();
        let mut counts = vec![0; board.kinds.len()];
        for &place in &places {
            if let Some(n) = counts.get_mut(place) {
                *n += 1;
            }
        }
        Index {
            entries: entries.into_boxed_slice(),
            places,
            counts,
        }
    }

    fn chunks(&self) -> impl Iterator<Item = Range<usize>> + use<> {
        parts(self.entries.len())
    }

    fn rank(&self, range: Range<usize>, query: &Query, shown: Option<usize>) -> Ranked {
        let mut counts = vec![0; self.counts.len()];
        let mut total = 0;
        let mut hits = Vec::new();
        for at in range {
            let (entry, place) = (&self.entries[at], self.places[at]);
            let key = match query {
                Query::List => (Rank::Exact, 0, 0, at),
                Query::Match { pattern, typed } => {
                    let Some(rank) = rank(entry, pattern, typed) else {
                        continue;
                    };
                    (rank, place, entry.candidate.text.len(), at)
                }
            };
            if let Some(n) = counts.get_mut(place) {
                *n += 1;
            }
            total += 1;
            if shown.is_none_or(|k| k == place) {
                hits.push(key);
            }
        }
        hits.sort_unstable();
        Ranked { counts, total, hits }
    }

    fn rows(&self, hits: &[HitKey], first: usize, query: &Query) -> Vec<Candidate> {
        let mut spans = Vec::new();
        hits.iter()
            .enumerate()
            .map(|(n, &(rank, _, _, at))| {
                let entry = &self.entries[at];
                let mut candidate = entry.candidate.clone();
                if matches!(query, Query::List) && entry.section.is_some() {
                    candidate.group.clone_from(&entry.section);
                }
                if let Query::Match { pattern, .. } = query
                    && rank <= Rank::Name
                    && first + n < HIGHLIGHTED
                {
                    pattern.highlight(&candidate.text, &mut spans);
                    let ranges = spans.drain(..).filter_map(|h| {
                        Some(u32::try_from(h.range.start).ok()?..u32::try_from(h.range.end).ok()?)
                    });
                    candidate.highlights = ranges.collect::<SmallVec<_>>();
                }
                candidate
            })
            .collect()
    }
}

/// Even an empty index produces one part.
/// `merge` needs the first part's counts even when every kind has zero hits.
fn parts(len: usize) -> impl Iterator<Item = Range<usize>> + use<> {
    (0..len.max(1))
        .step_by(CHUNK)
        .map(move |from| from..(from + CHUNK).min(len))
}

fn merge(runs: Vec<Ranked>) -> Merged {
    let kinds = runs.first().map_or(0, |r| r.counts.len());
    let mut counts = vec![0; kinds];
    for run in &runs {
        for (sum, n) in counts.iter_mut().zip(&run.counts) {
            *sum += n;
        }
    }
    let total = runs.iter().map(|r| r.total).sum();
    let mut hits = Vec::with_capacity(runs.iter().map(|r| r.hits.len()).sum());
    let mut next = vec![0; runs.len()];
    let mut heads: BinaryHeap<Reverse<(HitKey, usize)>> = runs
        .iter()
        .enumerate()
        .filter_map(|(n, run)| Some(Reverse((*run.hits.first()?, n))))
        .collect();
    while let Some(Reverse((key, n))) = heads.pop() {
        hits.push(key);
        next[n] += 1;
        if let Some(&after) = runs[n].hits.get(next[n]) {
            heads.push(Reverse((after, n)));
        }
    }
    Merged {
        counts,
        total,
        hits: Arc::from(hits),
    }
}

type LoadKinds = Box<dyn Fn(&mut Cx<'_>) -> (Vec<Entry>, Vec<Section>)>;

/// With empty input, `All` shows the start view and individual kinds list their entries.
pub struct KindSource {
    loader: Option<LoadKinds>,
    full: std::cell::OnceCell<Box<KindSource>>,
    name: String,
    board: Rc<Board>,
    index: Arc<Index>,
    start: Vec<Section>,
    opened: RefCell<Vec<bool>>,
}

impl KindSource {
    pub fn new(
        name: impl Into<String>,
        board: Rc<Board>,
        entries: Vec<Entry>,
        start: Vec<Section>,
    ) -> KindSource {
        let index = Arc::new(Index::new(entries, &board));
        // The board can outlive a partial index when a key change rebuilds the source.
        board.indexed_kind.set(None);
        KindSource {
            loader: None,
            full: Default::default(),
            name: name.into(),
            board,
            index,
            opened: RefCell::new(vec![false; start.len()]),
            start,
        }
    }

    pub(crate) fn load_other_kinds(&mut self, kind: char, load: LoadKinds) {
        self.board.indexed_kind.set(Some(kind));
        self.loader = Some(load);
    }

    fn start_rows(&self) -> Vec<Candidate> {
        let opened = self.opened.borrow();
        let mut rows = Vec::new();
        for (section, &open) in self.start.iter().zip(opened.iter()) {
            let title = &section.title;
            let shown = if open || !section.capped() {
                section.rows.len()
            } else {
                section.shown
            };
            rows.extend(
                section.rows[..shown]
                    .iter()
                    .map(|c| c.clone().with_group(Arc::clone(title))),
            );
            if shown < section.rows.len() {
                let mut more = Candidate::new(section.more_text()).with_group(Arc::clone(title));
                more.dimmed = true;
                rows.push(more);
            }
        }
        rows
    }

    fn section_of_more(&self, candidate: &Candidate) -> Option<usize> {
        if candidate.narrow.is_some() || candidate.target.is_some() {
            return None;
        }
        self.start.iter().position(|section| {
            section.capped()
                && candidate.group.as_deref() == Some(&*section.title)
                && *candidate.text == section.more_text()
        })
    }
}

impl Source for KindSource {
    fn name(&self) -> &str {
        &self.name
    }

    fn category(&self) -> Category {
        Category::Custom(Arc::from(self.name.as_str()))
    }

    fn titles_sections(&self) -> bool {
        true
    }

    fn narrowing(&self) -> Vec<(char, Arc<str>)> {
        std::iter::once((ALL, Arc::from("All")))
            .chain(self.board.kinds.iter().map(|k| (k.key, Arc::clone(&k.name))))
            .collect()
    }

    fn is_async(&self) -> bool {
        true
    }

    fn more(&self, candidate: &Candidate) -> Option<Arc<str>> {
        if let Some(full) = self.full.get() {
            return full.more(candidate);
        }
        let k = self.section_of_more(candidate)?;
        let mut opened = self.opened.borrow_mut();
        if std::mem::replace(&mut opened[k], true) {
            return None;
        }
        let section = &self.start[k];
        Some(Arc::clone(&section.rows[section.shown].text))
    }

    fn is_more(&self, candidate: &Candidate) -> bool {
        self.full.get().map_or_else(
            || self.section_of_more(candidate).is_some(),
            |full| full.is_more(candidate),
        )
    }

    /// Exports include the entire section, even when collapsed.
    fn more_rows(&self, candidate: &Candidate) -> Option<Vec<Candidate>> {
        if let Some(full) = self.full.get() {
            return full.more_rows(candidate);
        }
        let section = &self.start[self.section_of_more(candidate)?];
        let title = &section.title;
        let hidden = section.rows[section.shown..].iter();
        Some(hidden.map(|c| c.clone().with_group(Arc::clone(title))).collect())
    }

    fn debounce(&self) -> Duration {
        Duration::ZERO
    }

    /// Empty input still needs a run to list the start view or the selected kind.
    fn runs_on_options(&self, _options: &[Arc<str>]) -> bool {
        true
    }

    fn start(&self, cx: &mut Cx<'_>, req: SourceRequest, sink: CandidateSink) -> Result<(), CmdError> {
        let kind = self.board.current(session::starting_narrow(cx.editor()));
        if let Some(load) = &self.loader
            && (self.board.indexed_kind.get() != kind || self.full.get().is_some())
        {
            let full = self.full.get_or_init(|| {
                let (entries, start) = load(cx);
                self.board.indexed_kind.set(None);
                Box::new(Self::new(&self.name, Rc::clone(&self.board), entries, start))
            });
            return full.start(cx, req, sink);
        }
        let ed = cx.editor();
        // The options a session splits off (` -x`) are words of the help search's input.
        let words: Vec<&str> = std::iter::once(&*req.input)
            .chain(req.options.iter().map(|o| &**o))
            .filter(|w| !w.is_empty())
            .collect();
        let typed = words.join(" ");
        if typed.is_empty() && kind.is_none() {
            let counts = self.index.counts.clone();
            let total = self.index.entries.len();
            self.board.set_counts(counts, total, &req.cancel);
            deliver(cx, sink, CandidateBatch(self.start_rows()));
            return Ok(());
        }
        let query = Arc::new(if typed.is_empty() {
            Query::List
        } else {
            let pattern = Pattern::compile(&typed, &input::pattern_config(ed));
            Query::Match { pattern, typed }
        });
        let shown = kind.map(|key| self.board.place(Some(key)));
        let cpu = cx.services().cpu.clone();
        let jobs: Vec<_> = self
            .index
            .chunks()
            .map(|range| {
                let (index, query) = (Arc::clone(&self.index), Arc::clone(&query));
                cpu.run(Prio::Interactive, req.cancel.clone(), move |_| {
                    index.rank(range, &query, shown)
                })
            })
            .collect();
        let (board, index, cancel) = (Rc::clone(&self.board), Arc::clone(&self.index), req.cancel);
        cx.spawn(TaskScope::Detached, "complete.chips", move |core| {
            Box::pin(async move {
                // On cancellation the replacement run supplies both counts and rows.
                let mut runs = Vec::with_capacity(jobs.len());
                for job in jobs {
                    let Ok(ranked) = job.await else {
                        return;
                    };
                    runs.push(ranked);
                }
                let Ok(merged) = cpu
                    .run(Prio::Interactive, cancel.clone(), move |_| merge(runs))
                    .await
                else {
                    return;
                };
                // Each job builds one batch of rows. Batches reach the sink in rank order.
                let made: Vec<_> = parts(merged.hits.len())
                    .map(|range| {
                        let (index, query, hits) =
                            (Arc::clone(&index), Arc::clone(&query), Arc::clone(&merged.hits));
                        cpu.run(Prio::Interactive, cancel.clone(), move |_| {
                            index.rows(&hits[range.clone()], range.start, &query)
                        })
                    })
                    .collect();
                // The chips need this run's counts before its first rows arrive.
                if core
                    .update(|_| board.set_counts(merged.counts, merged.total, &cancel))
                    .is_err()
                {
                    return;
                }
                for rows in made {
                    let Ok(rows) = rows.await else {
                        return;
                    };
                    if sink.push(CandidateBatch(rows)).await.is_err() {
                        return;
                    }
                }
                sink.close();
            })
        });
        Ok(())
    }
}

fn invoked(ed: &Editor, inv: &Invocation) -> Result<(PromptId, Rc<Board>, Option<char>), CmdError> {
    let prompt = session::prompt_of(ed, inv).ok_or_else(session::no_session)?;
    let board = find(ed, prompt).ok_or_else(|| CmdError::user("This picker has no chips"))?;
    let narrow = session::session(ed, prompt).and_then(|info| info.narrow);
    let current = board.current(narrow);
    Ok((prompt, board, current))
}

fn chip(cx: &mut Cx<'_>, inv: &Invocation, args: &Args) -> CmdResult {
    let place = match args.get(0) {
        Some(ArgValue::Number(n) | ArgValue::Value(Value::Int(n))) => usize::try_from(*n).ok(),
        Some(ArgValue::Text(n)) => n.parse().ok(),
        _ => None,
    }
    .ok_or_else(|| CmdError::user("picker.chip takes a chip's place"))?;
    let (prompt, board, current) = invoked(cx.editor(), inv)?;
    let choice = match place {
        0 => None,
        n => Some(
            board
                .kinds
                .get(n - 1)
                .ok_or_else(|| CmdError::user(format!("No chip {n}")))?
                .key,
        ),
    };
    session::set_narrow(cx, prompt, Some(Board::chosen(current, choice)))
}

fn step(cx: &mut Cx<'_>, inv: &Invocation, step: isize) -> CmdResult {
    let (prompt, board, current) = invoked(cx.editor(), inv)?;
    let next = board.stepped(current, step);
    session::set_narrow(cx, prompt, Some(next.unwrap_or(ALL)))
}

fn chip_next(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    step(cx, inv, 1)
}

fn chip_previous(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    step(cx, inv, -1)
}

struct ChipPointer {
    inner: Option<Rc<dyn PointerSink>>,
}

impl PointerSink for ChipPointer {
    fn pointer(&self, cx: &mut Cx<'_>, ev: &InputEvent) -> Option<ResolvedCall> {
        if let InputEvent::Pointer {
            kind:
                PointerKind::Press {
                    button: MouseButton::Left,
                    clicks: 1,
                },
            hit: Some(hit),
            frame,
            ..
        } = ev
            && let Some((board, prompt, click)) = clicked(cx.editor(), hit)
        {
            let (command, args) = match click {
                Click::Kind(key) => {
                    let place = key.map_or(0, |key| board.place(Some(key)) + 1);
                    (
                        CHIP,
                        smallvec::smallvec![ArgValue::Number(i64::try_from(place).ok()?)],
                    )
                }
                Click::More(row) => {
                    let id = board
                        .prompt
                        .get()
                        .and_then(|p| session::of_prompt(cx.editor(), p))?;
                    session::with_session(cx, id, |cx, s| s.select(cx, Some(row)))?;
                    (SUBMIT, SmallVec::new())
                }
            };
            return Some(ResolvedCall {
                command: cx.editor().reg.commands.id(command)?,
                keys: KeySeq::Keys(SmallVec::new()),
                origin: InvokeOrigin::Mouse,
                input: InputOrigin::Interactive,
                args: Some(Args(args)),
                prefix: Some(Prefix::None),
                shift_translated: false,
                frame: *frame,
                view: prompt,
                press: None,
            });
        }
        self.inner.as_ref().and_then(|inner| inner.pointer(cx, ev))
    }
}

const SUBMIT: &str = "prompt.submit_input";

fn clicked(ed: &Editor, hit: &Hit) -> Option<(Rc<Board>, ViewId, Click)> {
    let (HitArea::Float, Some(view), HitTarget::Pos(at)) = (hit.area, hit.view, hit.target) else {
        return None;
    };
    let boards = ed.ext.get::<Boards>()?;
    boards.0.iter().find_map(|board| {
        let spots = board.spots.borrow();
        let (_, prompt) = spots.views.filter(|(list, _)| *list == view)?;
        let click = spots.spots.iter().find(|(range, _)| range.contains(&at))?.1;
        Some((Rc::clone(board), prompt, click))
    })
}

fn chip_face(fg: &str, bg: Option<&str>) -> FaceSpec {
    let palette = |name: &str| Some(ColorRef::Palette(Arc::from(name)));
    FaceSpec {
        fg: palette(fg),
        bg: bg.and_then(palette),
        pill: Some(true),
        ..FaceSpec::default()
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let chips = StaticPlace::States(&["picker:help-search"]);
    let commands: [(&str, StaticPlace, &str, Handler); 3] = [
        (
            CHIP,
            StaticPlace::Internal,
            "In a picker with kind chips (`help.search`, `\\[help.search]`): narrow to the kind of the chip at the \
             position given (one for the first, zero for all), or show all kinds again when it is the current one.",
            Handler::Sync(chip),
        ),
        (
            "picker.chip_next",
            chips,
            "In a picker with kind chips (`help.search`, `\\[help.search]`): narrow to the next kind that has \
             matches, after the last one to all.",
            Handler::Sync(chip_next),
        ),
        (
            "picker.chip_previous",
            chips,
            "In a picker with kind chips (`help.search`, `\\[help.search]`): narrow to the previous kind that has \
             matches, before the first one to all.",
            Handler::Sync(chip_previous),
        ),
    ];
    for (name, place, doc, handler) in commands {
        reg.command(CommandDef::at(place, name, doc, handler))?;
    }
    session::child_map(reg, MAP, session::SESSION_MAP);
    reg.face(CHIP_FACE, chip_face("fg-muted", Some("bg2")));
    let current = FaceSpec {
        weight: Some(Weight(700)),
        ..chip_face("fg0", Some("niagara1"))
    };
    reg.face(CURRENT_FACE, current);
    reg.face(EMPTY_FACE, chip_face("bg4", None));
    let inner = reg.editor().reg.hooks.dispatch.pointer.clone();
    reg.pointer_sink(Rc::new(ChipPointer { inner }));
    Ok(())
}

#[cfg(test)]
mod tests {
    use ned_core::prompt::annotation::Field;
    use ned_match::PatternConfig;

    use super::*;

    fn kinds() -> Vec<Kind> {
        [
            ('c', "Commands", "command"),
            ('o', "Options", "option"),
            ('f', "Faces", "face"),
        ]
        .into_iter()
        .map(|(key, name, tag)| Kind {
            key,
            name: Arc::from(name),
            tag: Arc::from(tag),
        })
        .collect()
    }

    fn entry(key: char, name: &str, doc: &str, body: &str) -> Entry {
        let mut candidate = Candidate::new(name).with_fields(Arc::from([Field::doc(doc)]));
        candidate.narrow = Some(key);
        Entry {
            candidate,
            body: Arc::from(body),
            section: None,
        }
    }

    fn source(first: Option<char>) -> KindSource {
        let entries = vec![
            entry(
                'c',
                "file.find_other_window",
                "Visit a file in another window.",
                "",
            ),
            entry('c', "file.find", "Visit a file.", ""),
            entry('c', "window.split", "Split the window.", "find the split"),
            entry('o', "file.find_hidden", "Whether hidden files are listed.", ""),
            entry(
                'o',
                "font.size",
                "The text's size; find it in the display guide.",
                "",
            ),
            entry('f', "help-key", "A face.", ""),
        ];
        let start = vec![Section {
            title: Arc::from("At point"),
            rows: vec![Candidate::new("file.find")],
            shown: usize::MAX,
        }];
        let board = Rc::new(Board::new(kinds(), first, ViewId::default()));
        KindSource::new("test", board, entries, start)
    }

    fn texts(found: &Found) -> Vec<&str> {
        found.rows.iter().map(|c| &*c.text).collect()
    }

    struct Found {
        rows: Vec<Candidate>,
        counts: Vec<usize>,
        total: usize,
    }

    fn rows_of(index: &Index, merged: Merged, query: &Query) -> Found {
        let rows = parts(merged.hits.len())
            .flat_map(|range| index.rows(&merged.hits[range.clone()], range.start, query))
            .collect();
        Found {
            rows,
            counts: merged.counts,
            total: merged.total,
        }
    }

    fn run_here(s: &KindSource, query: &Query, shown: Option<usize>) -> Found {
        let runs = s
            .index
            .chunks()
            .map(|range| s.index.rank(range, query, shown))
            .collect();
        rows_of(&s.index, merge(runs), query)
    }

    fn query(typed: &str) -> Query {
        if typed.is_empty() {
            return Query::List;
        }
        Query::Match {
            pattern: Pattern::compile(typed, &PatternConfig::default()),
            typed: typed.to_owned(),
        }
    }

    fn found(s: &KindSource, typed: &str, kind: Option<char>) -> Found {
        let shown = kind.map(|key| s.board.place(Some(key)));
        run_here(s, &query(typed), shown)
    }

    #[test]
    fn matches_rank_exact_names_first_then_prefixes_names_documentation_and_text() {
        let s = source(None);
        let found = found(&s, "file.find", None);
        assert_eq!(
            texts(&found),
            ["file.find", "file.find_other_window", "file.find_hidden"],
            "the exact name, then the prefixes by kind, then length"
        );
        let found = super::tests::found(&s, "find", None);
        assert_eq!(
            texts(&found),
            [
                "file.find",
                "file.find_other_window",
                "file.find_hidden",
                "font.size",
                "window.split"
            ],
            "names, then the documentation's matches, then the further text's"
        );
        assert_eq!(found.counts, [3, 2, 0], "each kind's matches");
        assert_eq!(found.total, 5);
        assert_eq!(
            found.rows[0].highlights.to_vec(),
            vec![5..9],
            "a name's match is highlighted"
        );
        assert!(
            found.rows[3].highlights.is_empty(),
            "a documentation's match is not"
        );
    }

    #[test]
    fn a_large_index_is_ranked_in_parts_and_merged_best_first() {
        let board = Rc::new(Board::new(kinds(), None, ViewId::default()));
        let s = KindSource::new("parts", board, many(3 * CHUNK + 5), Vec::new());
        assert_eq!(s.index.chunks().count(), 4);
        for (typed, kind) in [("name_1", None), ("thing 7", Some('o')), ("", Some('f'))] {
            let query = query(typed);
            let shown = kind.map(|key| s.board.place(Some(key)));
            let one = s.index.rank(0..s.index.entries.len(), &query, shown);
            let whole = rows_of(&s.index, merge(vec![one]), &query);
            let parts = run_here(&s, &query, shown);
            assert_eq!(
                texts(&parts),
                texts(&whole),
                "{typed:?}: the parts merge as one run sorts"
            );
            assert_eq!(
                (&parts.counts, parts.total),
                (&whole.counts, whole.total),
                "{typed:?}"
            );
        }
        let listed = found(&s, "", Some('o'));
        assert_eq!(listed.total, 3 * CHUNK + 5, "an empty input counts every entry");
    }

    /// Approximate the help index with 2.3 KB of extra text per 40 entries.
    fn many(n: usize) -> Vec<Entry> {
        let tags = [('c', "command"), ('o', "option"), ('f', "face")];
        let guide =
            "A paragraph of a guide, with `ned.opt.font.size = 11` and keys like C-x C-f. ".repeat(30);
        (0..n)
            .map(|n| {
                let (key, tag) = tags[n % tags.len()];
                let name = format!("{tag}.group{}.name_{n}", n % 97);
                let doc = format!("Does the thing number {n} to the {tag}, as the docs of ned say.");
                let body = if n % 40 == 0 { guide.as_str() } else { "" };
                entry(key, &name, &doc, body)
            })
            .collect()
    }
}
