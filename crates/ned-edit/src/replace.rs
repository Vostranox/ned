// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Query replacement tracks matches through edits made while a question is open.
//! Going back preserves replacements for undo. Never search their text again.
//! Evaluate Lua on the core outside `update`, then apply the automatic replacements together.

use std::borrow::Cow;
use std::cell::{OnceCell, RefCell};
use std::collections::HashMap;
use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, Pos, Prio, Version, ViewId};
use ned_core::buffer::Buffer;
use ned_core::command::{
    ArgSpec, ArgValue, Args, CmdError, CmdResult, CommandDef, Handler, Initial, Invocation, StaticPlace,
};
use ned_core::cx::{AsyncCx, Cx};
use ned_core::edit::commit::commit_buffer;
use ned_core::editor::Editor;
use ned_core::face::FaceSpec;
use ned_core::list::editable;
use ned_core::prompt::choice;
use ned_core::prompt::{self, Asker, KeyAnswer};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::select::ops;
use ned_core::view::ops as windows;
use ned_display::Key;
use ned_search::buffer::{FailMemo, Hit, Match, SearchError, Searcher};
use ned_search::regex::casing::{self, ReplaceCasing};
use ned_search::regex::template::{Template, TemplateSyntax};
use ned_search::regex::{Context, Pattern, Syntax};
use ned_text::{Anchor, Assoc, ChangeLog, ChangeSet, Gravity, PreparedChange, RegionState, Selection, Text};

use crate::isearch::{
    Ended, LAZY_FACE, MatchHighlight, Outcome, bounded_step, case_rule, char_descriptions, edited_later,
    highlight_epoch, map_match, map_match_since, matches_at, next_char, regex_syntax, replay, set_highlight,
};
use crate::vregex::{self, Live, Watcher, ask_watched};

pub const FACE: &str = "query-replace";

const HISTORY: &str = "query-replace";

const HELP: &str = "\\[question.yes] replace  \\[question.no] skip  \\[question.all] all  \\[question.last] last  \\[replace.act_and_show] stay  \\[replace.back] back  \\[replace.undo]/\\[replace.undo_all] undo  \\[replace.edit] edit  \\[question.stop] quit";

pub const QUERY_MAP: &str = "question:replace";

const ANSWERS: [(&str, &str); 8] = [
    (ACT_AND_SHOW, "replace this match and stay at it."),
    (BACK, "go back to the match before."),
    (UNDO, "undo the last replacement and go back to it."),
    (UNDO_ALL, "undo every replacement and go back to the first."),
    (EDIT, "edit the replacement for this match."),
    (
        EDIT_EXACT,
        "edit the replacement for this match, its case kept as typed.",
    ),
    (RECENTER, "scroll the match to the middle of the window."),
    (HELP_ANSWER, "show the question's keys."),
];

const ACT_AND_SHOW: &str = "replace.act_and_show";
const BACK: &str = "replace.back";
const UNDO: &str = "replace.undo";
const UNDO_ALL: &str = "replace.undo_all";
const EDIT: &str = "replace.edit";
const EDIT_EXACT: &str = "replace.edit_exact";
const RECENTER: &str = "replace.recenter";
const HELP_ANSWER: &str = "replace.help";

#[derive(Clone, Debug)]
pub enum Replacement {
    Literal(String),
    Template(Template),
}

#[derive(Clone, Debug)]
pub struct Replacer {
    pattern: Pattern,
    searcher: Searcher,
    to: Replacement,
    syntax: TemplateSyntax,
    casing: ReplaceCasing,
}

impl Replacer {
    /// Replacements are cased when the search ignores case.
    /// In Emacs syntax a `\N` for a group the pattern lacks expands to nothing.
    pub fn new(pattern: Pattern, to: &str, regexp: bool, syntax: TemplateSyntax) -> Result<Replacer, String> {
        let searcher = Searcher::new(&pattern).map_err(|e| e.to_string())?;
        let to = if regexp {
            Replacement::Template(parse_template(&searcher, to, syntax)?)
        } else {
            Replacement::Literal(to.to_owned())
        };
        let casing = ReplaceCasing {
            case_replace: true,
            search_folded: pattern.case_insensitive(),
        };
        Ok(Replacer {
            pattern,
            searcher,
            to,
            syntax,
            casing,
        })
    }

    /// Reuse the compiled search across keystrokes in the replacement prompt.
    pub fn with_replacement(&self, to: &str) -> Result<Replacer, String> {
        let to = match &self.to {
            Replacement::Template(_) => {
                Replacement::Template(parse_template(&self.searcher, to, self.syntax)?)
            }
            Replacement::Literal(_) => Replacement::Literal(to.to_owned()),
        };
        Ok(Replacer { to, ..self.clone() })
    }

    /// `count` starts at zero. Supply Lua values in template order.
    pub fn replacement(
        &self,
        text: &Text,
        m: &Range<Pos>,
        groups: &[Option<Range<Pos>>],
        count: usize,
        exact: bool,
        values: &[String],
    ) -> String {
        with_group_texts(text, m, groups, |matched, group| {
            self.expand(matched, group, count, exact, Some(values))
        })
    }

    pub fn scripted(&self) -> bool {
        matches!(&self.to, Replacement::Template(t) if t.has_expressions())
    }

    pub fn expression_sources(
        &self,
        text: &Text,
        m: &Range<Pos>,
        groups: &[Option<Range<Pos>>],
        count: usize,
    ) -> Vec<String> {
        let Replacement::Template(t) = &self.to else {
            return Vec::new();
        };
        with_group_texts(text, m, groups, |_, group| t.expression_sources(group, count))
    }

    fn cased(&self, matched: &str, raw: Cow<'_, str>, exact: bool) -> String {
        if exact {
            return raw.into_owned();
        }
        casing::apply(self.casing.action(matched), &raw).into_owned()
    }

    /// Preview Lua expressions as source without evaluating them.
    pub(crate) fn replacement_of<'g>(
        &self,
        matched: &str,
        group: impl Fn(usize) -> Option<&'g str>,
        count: usize,
        exact: bool,
    ) -> String {
        self.expand(matched, group, count, exact, None)
    }

    fn expand<'g>(
        &self,
        matched: &str,
        group: impl Fn(usize) -> Option<&'g str>,
        count: usize,
        exact: bool,
        values: Option<&[String]>,
    ) -> String {
        let raw = match &self.to {
            Replacement::Literal(s) => Cow::Borrowed(s.as_str()),
            Replacement::Template(t) => {
                let mut out = String::new();
                match values {
                    Some(values) => t.expand_with(group, count, values, &mut out),
                    None => t.expand(group, count, &mut out),
                }
                Cow::Owned(out)
            }
        };
        self.cased(matched, raw, exact)
    }

    /// A template with `\#` needs a different preview for each replacement number.
    pub(crate) fn counts(&self) -> bool {
        let Replacement::Template(t) = &self.to else {
            return false;
        };
        let expand = |count| {
            let mut out = String::new();
            t.expand(|_| Some(""), count, &mut out);
            out
        };
        expand(0) != expand(1)
    }

    pub fn capturing(&self) -> Searcher {
        if matches!(self.to, Replacement::Template(_)) {
            self.searcher.with_groups()
        } else {
            self.searcher.clone()
        }
    }

    pub fn pattern(&self) -> &Pattern {
        &self.pattern
    }
}

pub(crate) fn with_group_texts<R>(
    text: &Text,
    m: &Range<Pos>,
    ranges: &[Option<Range<Pos>>],
    f: impl for<'g> FnOnce(&'g str, &dyn Fn(usize) -> Option<&'g str>) -> R,
) -> R {
    let text_of = |r: Range<Pos>| text.get_slice(r).map(|s| s.to_cow());
    let matched = text_of(m.clone()).unwrap_or_default();
    // A look-around can capture a long prefix that the template never asks for.
    let texts: Vec<_> = ranges.iter().map(|_| OnceCell::new()).collect();
    f(&matched, &|i| {
        if i == 0 {
            return Some(matched.as_ref());
        }
        texts
            .get(i)?
            .get_or_init(|| ranges[i].clone().and_then(text_of))
            .as_deref()
    })
}

fn parse_template(searcher: &Searcher, to: &str, syntax: TemplateSyntax) -> Result<Template, String> {
    Template::parse(to, syntax, &searcher.group_names()[..]).map_err(|e| e.to_string())
}

#[derive(Clone, Debug)]
pub struct Replaced {
    pub changes: ChangeSet,
    pub count: usize,
    /// Where the last replacement ends once the change is made.
    pub end: Option<Pos>,
}

/// `count` numbers the first replacement. Skip an empty match immediately after a match.
pub fn replace_all(
    replacer: &Replacer,
    text: &Text,
    range: Range<Pos>,
    count: usize,
    cancel: &ned_base::CancelToken,
) -> Result<Replaced, SearchError> {
    replace_parts(replacer, text, &[range], None, None, count, cancel)
}

/// Earlier replacements separate the parts. `last` is the match end before the first part.
fn replace_parts(
    replacer: &Replacer,
    text: &Text,
    parts: &[Range<Pos>],
    fields: Option<&[Range<Pos>]>,
    mut last: Option<Pos>,
    count: usize,
    cancel: &ned_base::CancelToken,
) -> Result<Replaced, SearchError> {
    let mut changes = ChangeSet::builder(text.len());
    let searcher = replacer.capturing();
    let (mut n, mut end) = (0, None);
    let (mut removed, mut inserted) = (0, 0);
    for (i, part) in parts.iter().enumerate() {
        if i > 0 {
            last = Some(part.start);
        }
        // An empty match there belongs to the text already replaced.
        let next = parts.get(i + 1).map(|_| part.end);
        searcher.for_each_match_bounded(text, part.clone(), cancel, |Match { range: m, groups }| {
            // Keep the regexp's original bounds. A field edge need not be a line or word boundary.
            if let Some(fields) = fields {
                let at = fields.partition_point(|f| f.end < m.start);
                if fields.get(at).is_none_or(|f| m.start < f.start || m.end > f.end) {
                    return;
                }
            }
            if (m.is_empty() && next == Some(m.start)) || !counts_match(&m, &mut last) {
                return;
            }
            let new = replacer.replacement(text, &m, &groups, count + n, false, &[]);
            removed += m.len();
            inserted += new.len();
            end = Some(m.end + inserted - removed);
            changes.replace(m, &new);
            n += 1;
        })?;
    }
    Ok(Replaced {
        changes: changes.build(),
        count: n,
        end,
    })
}

#[derive(Default)]
struct Defaults(Option<(Arc<str>, Arc<str>)>);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Act,
    Skip,
    Exit,
    ActAndExit,
    ActAndShow,
    Automatic,
    Backup,
    Undo,
    UndoAll,
    Edit { exact: bool },
    Recenter,
    Help,
    Other,
}

fn action(choice: &KeyAnswer) -> Action {
    let KeyAnswer::Answer(answer) = choice else {
        return Action::Other;
    };
    match &**answer {
        choice::YES => Action::Act,
        choice::NO => Action::Skip,
        choice::STOP => Action::Exit,
        choice::LAST => Action::ActAndExit,
        choice::ALL => Action::Automatic,
        ACT_AND_SHOW => Action::ActAndShow,
        BACK => Action::Backup,
        UNDO => Action::Undo,
        UNDO_ALL => Action::UndoAll,
        EDIT => Action::Edit { exact: false },
        EDIT_EXACT => Action::Edit { exact: true },
        RECENTER => Action::Recenter,
        HELP_ANSWER => Action::Help,
        _ => Action::Other,
    }
}

#[derive(Clone, Debug)]
struct Stop {
    range: Range<Pos>,
    text: String,
    replaced: Option<Rc<Original>>,
    /// How the search found it. `None` for a replacement and what an undo restored.
    seen: Option<Seen>,
    /// Undoing a deletion requires the gap to be intact.
    gap_edited: bool,
}

/// Later replacements can change even a capture outside the match, such as a lookahead.
#[derive(Debug)]
struct Original {
    text: String,
    groups: Vec<Option<String>>,
    number: usize,
}

impl Original {
    fn capture(text: &Text, stop: &Stop, number: usize) -> Self {
        let groups = stop.groups();
        with_group_texts(text, &stop.range, groups, |matched, group| Self {
            text: matched.to_owned(),
            groups: (1..groups.len()).map(|i| group(i).map(str::to_owned)).collect(),
            number,
        })
    }

    fn group(&self, index: usize) -> Option<&str> {
        match index {
            0 => Some(&self.text),
            i => self.groups.get(i - 1)?.as_deref(),
        }
    }
}

#[derive(Clone, Debug)]
struct Seen {
    /// Later edits can invalidate a regexp even if the matched text is unchanged.
    edits: u64,
    groups: Vec<Option<Range<Pos>>>,
}

impl Stop {
    fn map(&mut self, changes: &ChangeSet, log: &ChangeLog, from: Version) {
        if self.range.is_empty() && self.replaced.is_some() && !self.gap_edited {
            if let Some(at) = log.map_gap(from, self.range.start) {
                self.range = at..at;
                return;
            }
            self.gap_edited = true;
        }
        self.range = map_match(&self.range, changes);
    }

    fn is_current(&self, edits: u64) -> bool {
        self.seen.as_ref().is_some_and(|seen| seen.edits == edits)
    }

    fn groups(&self) -> &[Option<Range<Pos>>] {
        self.seen.as_ref().map_or(&[], |seen| &seen.groups)
    }

    fn can_undo(&self, text: &Text) -> bool {
        !self.gap_edited && self.holds(text)
    }

    fn holds(&self, text: &Text) -> bool {
        text.get_slice(self.range.clone())
            .is_some_and(|s| s.to_cow() == self.text.as_str())
    }
}

/// `replace.act_and_show` leaves the stop on the stack. `replace.back` takes it off.
#[derive(Clone, Debug)]
struct Offer {
    stop: Stop,
    stacked: bool,
}

impl Offer {
    fn new(range: Range<Pos>, text: String, seen: Option<Seen>) -> Offer {
        Offer {
            stop: Stop {
                range,
                text,
                replaced: None,
                seen,
                gap_edited: false,
            },
            stacked: false,
        }
    }

    fn range(&self) -> &Range<Pos> {
        &self.stop.range
    }

    fn replaced(&self) -> bool {
        self.stop.replaced.is_some()
    }
}

struct Run {
    view: ViewId,
    buffer: BufferId,
    replacer: Replacer,
    from: String,
    regexp: bool,
    to: String,
    limit: Option<Anchor>,
    pos: Pos,
    count: usize,
    /// Stops from `passed` onward are replacements ahead of the question after `replace.back`.
    stops: Vec<Stop>,
    passed: usize,
    version: Version,
    edits: u64,
    note: Option<Note>,
    /// Index in an explicit file batch. A single-buffer query stays in its original window.
    file: Option<usize>,
    earlier: Vec<Run>,
}

enum Note {
    Told(String),
    Help,
}

impl Run {
    fn show_for_edit(&self, core: &AsyncCx) -> CmdResult {
        core.update(|cx| {
            let ed = cx.editor();
            if windows::is_shown(ed, self.view) {
                return Ok(());
            }
            if self.file.is_none() {
                return Err(CmdError::Cancelled);
            }
            windows::select(ed, self.view).map_err(|_| CmdError::Cancelled)?;
            windows::is_shown(ed, self.view)
                .then_some(())
                .ok_or(CmdError::Cancelled)
        })?
    }

    fn last_end(&self) -> Option<Pos> {
        Some(self.stops[..self.passed].last()?.range.end)
    }

    fn next_replaced(&self) -> Option<&Range<Pos>> {
        Some(&self.stops.get(self.passed)?.range)
    }

    fn bound(&self, limit: Pos) -> Pos {
        self.next_replaced().map_or(limit, |r| r.start.min(limit))
    }

    fn pass_replaced(&mut self) -> bool {
        let Some(end) = self.next_replaced().map(|r| r.end) else {
            return false;
        };
        self.pos = self.pos.max(end);
        self.passed += 1;
        true
    }

    fn pass_over(&mut self, stop: Stop) {
        self.pos = stop.range.end;
        self.stops.insert(self.passed, stop);
        self.passed += 1;
    }

    fn edited(&mut self, at: usize, old: usize, new: usize) {
        for stop in &mut self.stops[at..] {
            stop.range = stop.range.start + new - old..stop.range.end + new - old;
        }
        self.edits += 1;
    }

    /// Single undo prefers the nearest replacement behind the question. Undo all starts at the end.
    fn newest_replaced(&self, all: bool) -> Option<usize> {
        let last = |stops: &[Stop]| stops.iter().rposition(|s| s.replaced.is_some());
        (!all)
            .then(|| last(&self.stops[..self.passed]))
            .flatten()
            .or_else(|| last(&self.stops))
    }

    fn live(&self, bound: Range<Pos>) -> Live {
        Live {
            view: self.view,
            searcher: self.replacer.capturing(),
            replacer: Some(self.replacer.clone()),
            bound: Some(bound),
            version: self.version,
            first: self.count,
            matches: false,
        }
    }
}

async fn perform(core: &AsyncCx, inv: &Invocation, mut run: Run) -> CmdResult {
    let ended = ask_each(core, inv, &mut run).await;
    core.update(|cx| {
        let ed = cx.editor();
        set_highlight(ed, run.buffer, None);
        vregex::show(ed, None);
        if matches!(ended, Ok(Report::Out | Report::All | Report::Count)) {
            ed.message(replaced(run.count));
        }
    })?;
    match ended? {
        Report::Out | Report::All | Report::Count => Ok(()),
        // Run the unrecognized key before any later input.
        Report::Gave(key) => replay(core, inv, vec![key]).await,
    }
}

const EXPRESSION_UNIT: &str = "replacement expression";

/// Evaluate Lua outside the editor borrow, before changing an accepted replacement.
fn evaluate(core: &AsyncCx, sources: &[String]) -> Result<Vec<String>, CmdError> {
    let host = core
        .read(|r| r.editor().reg.hooks.script_host.clone())?
        .ok_or_else(|| CmdError::user("No script runtime evaluates the replacement's expressions"))?;
    sources
        .iter()
        .map(|source| {
            let value = host
                .eval(core, EXPRESSION_UNIT, &format!("return tostring({source})"))
                .map_err(|e| CmdError::user(format!("In the replacement's expression: {e}")))?;
            Ok(value.as_str().map(str::to_owned).unwrap_or_default())
        })
        .collect()
}

fn replace_match(
    core: &AsyncCx,
    run: &mut Run,
    offer: &Offer,
    edit: Option<(&Replacer, bool)>,
) -> Result<Stop, CmdError> {
    let (text, _) = core.update(|cx| current_text(cx.editor(), run))??;
    let old = offer
        .stop
        .replaced
        .clone()
        .unwrap_or_else(|| Rc::new(Original::capture(&text, &offer.stop, run.count)));
    let (replacer, exact) = edit.unwrap_or((&run.replacer, false));
    let group = |i| old.group(i);
    let values = match &replacer.to {
        Replacement::Template(t) if t.has_expressions() => {
            evaluate(core, &t.expression_sources(group, old.number))?
        }
        _ => Vec::new(),
    };
    let new = replacer.expand(&old.text, group, old.number, exact, Some(&values));
    core.update(|cx| {
        // A script can edit the buffer in this transaction, before its version changes.
        if !values.is_empty() && current_text(cx.editor(), run)?.0.stamp() != text.stamp() {
            return Err(ned_core::edit::prepared::changed());
        }
        replace(cx, run, offer, old, new)
    })?
}

fn replaced(n: usize) -> String {
    format!(
        "Replaced {n} {}",
        if n == 1 { "occurrence" } else { "occurrences" }
    )
}

async fn query_files(core: &AsyncCx, inv: &Invocation, pair: Pair, files: Vec<PathBuf>) -> CmdResult {
    // A single "!" answers for files we have not visited yet. Keep the disk
    // versions and any unsaved text that participated in the search.
    let mut originals = HashMap::new();
    let mut draft_paths = HashMap::new();
    let mut draft_ids = HashMap::new();
    core.read(|r| {
        for (id, b) in r.editor().buffers.iter().filter(|(_, b)| b.modified()) {
            let Some(file) = &b.file else { continue };
            originals.insert(id, b.text().clone());
            for path in std::iter::once(&file.path).chain(&file.canonical) {
                draft_paths.insert(path.clone(), id);
            }
            if let Some(key) = file.stat.as_ref().and_then(|stat| stat.id) {
                draft_ids.insert(key, id);
            }
        }
    })?;
    let vfs = &core.services().vfs;
    let searched = core.interruptible(inv, vfs.stat_many(files.clone())).await?;
    let mut shown = inv.clone();
    let inv = &mut shown;
    let (mut next, mut automatic) = (0, false);
    let mut earlier: Vec<Run> = Vec::new();
    let mut skipped = 0;
    let total = |runs: &[Run]| runs.iter().map(|run| run.count).sum::<usize>();
    while let Some(file) = files.get(next) {
        let expected = searched.get(next).and_then(Option::as_ref);
        let now = core.interruptible(inv, vfs.stat(file)).await?.ok();
        if !now
            .as_ref()
            .zip(expected)
            .is_some_and(|(now, old)| now.is_unchanged(old))
        {
            // An alias of an already processed file needs no second replacement.
            let duplicate = core.read(|r| {
                now.and_then(|s| s.id).is_some_and(|id| {
                    earlier.iter().any(|run| {
                        r.editor()
                            .buffers
                            .get(run.buffer)
                            .and_then(|b| b.file.as_ref())
                            .and_then(|f| f.stat.as_ref()?.id)
                            == Some(id)
                    })
                })
            })?;
            if !duplicate {
                core.update(|cx| {
                    cx.editor().message(format!(
                        "Skipped {}: file changed since the search",
                        file.display()
                    ))
                })?;
                skipped += 1;
            }
            next += 1;
            continue;
        }
        let (buffer, view) = ned_core::files::visit::find_shown(core, inv.view, file, &inv.cancel).await?;
        inv.view = view;
        inv.buffer = buffer;
        // Two paths can name the same file. Don't replace its text twice.
        if earlier.iter().any(|run| run.buffer == buffer) {
            next += 1;
            continue;
        }
        let run = core.update(|cx| {
            let ed = cx.editor();
            ed.flush(buffer);
            let b = ed.buffers.get(buffer)?;
            // A visit may have reused another buffer, or raced an atomic save.
            let bound = b.file.as_ref()?.stat.as_ref()?;
            if !bound.is_unchanged(expected?) {
                return None;
            }
            if automatic {
                // Closing or rebinding a searched draft can leave a fresh, clean
                // buffer at the same name. Its disk text was never searched.
                let draft = draft_paths
                    .get(file)
                    .or_else(|| bound.id.and_then(|id| draft_ids.get(&id)));
                if draft.is_some_and(|&id| id != buffer) {
                    return None;
                }
                // Undo can restore a clean buffer whose text differs from the draft we searched.
                let changed = match originals.get(&buffer) {
                    Some(old) => old != b.text(),
                    None => b.modified(),
                };
                if changed {
                    return None;
                }
            } else {
                // An interactive undo can bring this file back into the automatic pass.
                originals.entry(buffer).or_insert_with(|| b.text().clone());
            }
            let len = b.text().len();
            Some(Run {
                file: Some(next),
                earlier: std::mem::take(&mut earlier),
                ..new_run(cx, view, buffer, 0..len, false, pair.clone())
            })
        })?;
        let Some(mut run) = run else {
            core.update(|cx| {
                cx.editor().message(format!(
                    "Skipped {}: buffer changed since the search",
                    file.display()
                ))
            })?;
            skipped += 1;
            next += 1;
            continue;
        };
        let ended = if automatic {
            replace_rest(core, inv, &mut run).await.map(|()| Report::Out)
        } else {
            ask_each(core, inv, &mut run).await
        };
        core.update(|cx| {
            let ed = cx.editor();
            set_highlight(ed, run.buffer, None);
            vregex::show(ed, None);
        })?;
        // Undo can move back a file, so revisit the files after it.
        next = run.file.unwrap_or(next) + 1;
        earlier = std::mem::take(&mut run.earlier);
        earlier.push(run);
        match ended? {
            Report::Out => {}
            Report::All => automatic = true,
            Report::Count => break,
            Report::Gave(key) => {
                core.update(|cx| cx.editor().message(replaced(total(&earlier))))?;
                return replay(core, inv, vec![key]).await;
            }
        }
    }
    let mut summary = replaced(total(&earlier));
    if skipped != 0 {
        summary.push_str(&format!(", {skipped} skipped"));
    }
    core.update(|cx| cx.editor().message(summary))
        .map_err(CmdError::from)
}

async fn ask_each(core: &AsyncCx, inv: &Invocation, run: &mut Run) -> Result<Report, CmdError> {
    let mut offered: Option<Offer> = None;
    let mut asking = inv.clone();
    loop {
        // An undo can go back to another file.
        (asking.view, asking.buffer) = (run.view, run.buffer);
        let inv = &asking;
        let mut offer = match offered.take() {
            Some(offer) => offer,
            None => match next_match(core, inv, run, None).await? {
                Some(offer) => offer,
                None => return Ok(Report::Out),
            },
        };
        let (label, keys) = core.update(|cx| {
            // Commit first so the highlight matches the displayed version.
            settle_edits(cx, run);
            let question = show(cx, run, &offer);
            match run.note.take() {
                None => (question, QUESTION_KEYS),
                Some(Note::Told(text)) => (text, ""),
                Some(Note::Help) => (String::new(), HELP),
            }
        })?;
        let key = prompt::read_choice(core, Asker::of(inv), QUERY_MAP, &label, keys).await?;
        if matches!(action(&key), Action::Exit) {
            return Ok(Report::Count);
        }
        if let KeyAnswer::Other(k) = key {
            return Ok(Report::Gave(k));
        }
        if !follow(core, inv, run, &mut offer).await? {
            // The answer no longer applies. Search again from the mapped start.
            run.pos = offer.range().start;
            continue;
        }
        match answer(core, inv, run, key, offer).await? {
            Next::Ask(next) => offered = next,
            Next::Done(report) => return Ok(report),
        }
    }
}

enum Next {
    /// `None` asks about the next match.
    Ask(Option<Offer>),
    Done(Report),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Report {
    /// Exhausted this file. Continue with the next.
    Out,
    /// Replace the rest, including later files.
    All,
    Count,
    /// A key that answers no question runs next. A single-buffer query leaves
    /// the echo area to its command. A run over files reports the count before replaying it.
    Gave(Key),
}

async fn answer(
    core: &AsyncCx,
    inv: &Invocation,
    run: &mut Run,
    key: KeyAnswer,
    offer: Offer,
) -> Result<Next, CmdError> {
    Ok(match action(&key) {
        Action::Act | Action::Skip if offer.replaced() => {
            pass(run, offer);
            Next::Ask(None)
        }
        Action::Act => {
            run.show_for_edit(core)?;
            replace_match(core, run, &offer, None)?;
            Next::Ask(None)
        }
        Action::Skip => {
            skip(run, offer);
            Next::Ask(None)
        }
        Action::Exit => Next::Done(Report::Count),
        Action::ActAndExit => {
            if !offer.replaced() {
                run.show_for_edit(core)?;
                replace_match(core, run, &offer, None)?;
            }
            Next::Done(Report::Count)
        }
        Action::ActAndShow if offer.replaced() => Next::Ask(Some(offer)),
        Action::ActAndShow => {
            run.show_for_edit(core)?;
            let stop = replace_match(core, run, &offer, None)?;
            Next::Ask(Some(Offer { stop, stacked: true }))
        }
        Action::Automatic => {
            run.show_for_edit(core)?;
            // Starting at the current match lets the prepared change include it unless already replaced.
            if offer.replaced() {
                pass(run, offer);
            } else {
                run.pos = offer.range().start;
            }
            replace_rest(core, inv, run).await?;
            Next::Done(Report::All)
        }
        Action::Backup => {
            let mut offer = core.update(|cx| backup(cx, run, offer))?;
            if !offer.stop.is_current(run.edits)
                && !offer.replaced()
                && !follow(core, inv, run, &mut offer).await?
            {
                run.pos = offer.range().start;
                return Ok(Next::Ask(None));
            }
            Next::Ask(Some(offer))
        }
        action @ (Action::Undo | Action::UndoAll) => {
            run.show_for_edit(core)?;
            let mut offer = core.update(|cx| {
                let offer = undo(cx, run, offer, action == Action::UndoAll);
                settle_edits(cx, run);
                offer
            })??;
            if offer.stop.seen.is_none() && !offer.replaced() {
                // Refresh the restored groups for display. The next answer rechecks the match.
                follow(core, inv, run, &mut offer).await?;
            }
            Next::Ask(Some(offer))
        }
        Action::Edit { exact } => edit(core, inv, run, offer, exact).await?,
        Action::Recenter => {
            core.update(|cx| ned_core::view::view::recenter(cx.editor(), run.view))?;
            Next::Ask(Some(offer))
        }
        Action::Help => {
            run.note = Some(Note::Help);
            Next::Ask(Some(offer))
        }
        Action::Other => match key {
            KeyAnswer::Other(key) => Next::Done(Report::Gave(key)),
            KeyAnswer::Answer(_) => Next::Ask(Some(offer)),
        },
    })
}

fn pass(run: &mut Run, offer: Offer) {
    if offer.stacked {
        run.pos = offer.stop.range.end;
    } else {
        run.pass_over(offer.stop);
    }
}

/// Automatic replacements only need the previous match end. Keep the
/// history of individual stops for interactive undo and backtracking.
async fn next_match(
    core: &AsyncCx,
    inv: &Invocation,
    run: &mut Run,
    pending_end: Option<Pos>,
) -> Result<Option<Offer>, CmdError> {
    loop {
        let (text, limit) = core.update(|cx| {
            settle_edits(cx, run);
            current_text(cx.editor(), run)
        })??;
        let ahead = run.next_replaced().map(|r| r.start);
        let bound = run.bound(limit);
        if run.pos > bound {
            if run.pass_replaced() {
                continue;
            }
            return Ok(None);
        }
        let outcome = bounded_step(
            &run.replacer.capturing(),
            &FailMemo::default(),
            &text,
            (run.pos, true),
            &(0..bound),
            Instant::now(),
        );
        let (found, waited) = match outcome.map_err(search_error)? {
            Outcome::Found(hit) => (Some(hit), false),
            Outcome::NotFound => (None, false),
            Outcome::Pending(rest) => {
                let hit = core
                    .interruptible(inv, rest.continue_on(&core.services().cpu, inv.cancel.clone()))
                    .await?
                    .map_err(search_error)?;
                (hit, true)
            }
        };
        // An empty match at the bound of a replacement ahead belongs to it.
        let found =
            found.filter(|Hit { range: m, .. }| m.end <= bound && (!m.is_empty() || Some(m.start) != ahead));
        let Some(Hit { range: m, groups, .. }) = found else {
            if waited {
                core.update(|cx| {
                    let ed = cx.editor();
                    current_text(ed, run)?;
                    moved(ed, run, None)
                })??;
            }
            if run.pass_replaced() {
                continue;
            }
            return Ok(None);
        };
        let matched = text
            .get_slice(m.clone())
            .map(|s| s.to_cow().into_owned())
            .unwrap_or_default();
        let edits = run.edits;
        let mut offer = Offer::new(m, matched, Some(Seen { edits, groups }));
        if waited && !follow(core, inv, run, &mut offer).await? {
            continue;
        }
        let m = offer.range();
        let allowed = core.read(|r| {
            r.editor()
                .buffers
                .get(run.buffer)
                .is_some_and(|b| editable::allows_range(b, m))
        })?;
        if !allowed && !m.is_empty() {
            run.pos = m.end;
            continue;
        }
        if m.is_empty() && (!allowed || run.last_end() == Some(m.start) || pending_end == Some(m.start)) {
            let (text, _) = core.update(|cx| current_text(cx.editor(), run))??;
            run.pos = next_char(&text, m.start);
            if run.pos > text.len() || m.start >= text.len() {
                return Ok(None);
            }
            continue;
        }
        return Ok(Some(offer));
    }
}

/// Previews and replace-all must skip the same empty matches as `next_match`.
pub(crate) fn counts_match(m: &Range<Pos>, last: &mut Option<Pos>) -> bool {
    if m.is_empty() && *last == Some(m.start) {
        return false;
    }
    *last = Some(m.end);
    true
}

pub(crate) fn search_error(e: SearchError) -> CmdError {
    match e {
        SearchError::Cancelled => CmdError::Cancelled,
        SearchError::Regex(e) => CmdError::user(e.to_string()),
    }
}

/// Commit before waiting so the change log only maps edits made by others during the wait.
fn settle_edits(cx: &mut Cx<'_>, run: &mut Run) {
    commit_buffer(cx, run.buffer);
    if let Some(b) = cx.editor().buffers.get(run.buffer) {
        run.version = b.version();
    }
}

fn moved(ed: &mut Editor, run: &mut Run, offer: Option<&mut Offer>) -> Result<Option<ChangeSet>, CmdError> {
    ed.flush(run.buffer);
    let b = ed
        .buffers
        .get(run.buffer)
        .ok_or_else(|| CmdError::user("The buffer was killed"))?;
    if b.version() == run.version {
        return Ok(None);
    }
    let changes = b.changes().since(run.version).ok_or_else(|| {
        CmdError::user("The buffer changed too much while query-replace waited; it stopped")
    })?;
    run.pos = changes.map(run.pos, Assoc::Before);
    for stop in &mut run.stops {
        stop.map(&changes, b.changes(), run.version);
    }
    if let Some(offer) = offer {
        offer.stop.map(&changes, b.changes(), run.version);
    }
    run.version = b.version();
    run.edits += 1;
    Ok(Some(changes))
}

/// Keep the answer until we know whether the same match still holds, and with which groups.
async fn follow(
    core: &AsyncCx,
    inv: &Invocation,
    run: &mut Run,
    offer: &mut Offer,
) -> Result<bool, CmdError> {
    loop {
        // A revisited match can be older than the change set returned by `moved`.
        let edited_before = !offer.stop.is_current(run.edits);
        let (text, limit, changes) = core.update(|cx| {
            let ed = cx.editor();
            let (text, limit) = current_text(ed, run)?;
            moved(ed, run, Some(offer)).map(|changes| (text, limit, changes))
        })??;
        let limit = run.bound(limit);
        let range = offer.range().clone();
        if (!offer.replaced() && range.end > limit) || !offer.stop.holds(&text) {
            break;
        }
        if !run.regexp || offer.replaced() {
            return Ok(true);
        }
        let searcher = run.replacer.capturing();
        let edits = run.edits;
        if !edited_before && changes.is_none_or(|c| edited_later(&searcher, &text, &range, &c)) {
            if let Some(seen) = &mut offer.stop.seen {
                seen.edits = edits;
            }
            return Ok(true);
        }
        match matches_at(&searcher, &text, &range, limit).map_err(search_error)? {
            Outcome::Found(Hit { groups, .. }) => {
                offer.stop.seen = Some(Seen { edits, groups });
                return Ok(true);
            }
            Outcome::NotFound => break,
            Outcome::Pending(rest) => {
                let checking = ned_core::redisplay::modeline::RunningActivity::begin(
                    core,
                    "replace",
                    "Checking the match".into(),
                )?;
                let found = checking
                    .wait(inv, rest.continue_on(&core.services().cpu, inv.cancel.clone()))
                    .await?
                    .map_err(search_error)?;
                let Some(Hit { groups, .. }) = found.filter(|hit| hit.range == range) else {
                    // Map any edits made during the check before starting the next search.
                    core.update(|cx| moved(cx.editor(), run, Some(offer)))??;
                    break;
                };
                offer.stop.seen = Some(Seen { edits, groups });
                // A further edit during validation must also be followed before using the key.
            }
        }
    }
    Ok(false)
}

fn current_text(ed: &mut Editor, run: &Run) -> Result<(Text, Pos), CmdError> {
    ed.flush(run.buffer);
    if ned_core::view::buffer_of(ed, run.view)? != run.buffer {
        return Err(ned_core::edit::prepared::changed());
    }
    let b = ed
        .buffers
        .get_mut(run.buffer)
        .ok_or_else(|| CmdError::user("The buffer was killed"))?;
    let text = b.text().clone();
    let limit = match &run.limit {
        Some(anchor) => b.derived().anchors.pos(anchor.id()).unwrap_or(text.len()),
        None => text.len(),
    };
    let limit = limit.min(text.len());
    Ok((text, limit))
}

fn show(cx: &mut Cx<'_>, run: &Run, offer: &Offer) -> String {
    let range = offer.range();
    let ed = cx.editor();
    // The replacements still pending would map the head set here.
    ed.flush(run.buffer);
    if let Some(v) = ed.views.get_mut(run.view).filter(|v| v.buffer == run.buffer) {
        let i = v.sels.primary_index();
        let mark = v.sels.primary().mark;
        v.sels.set(
            i,
            Selection {
                head: range.end,
                mark,
                goal: None,
            },
        );
    }
    let Some(b) = ed.buffers.get(run.buffer) else {
        return question(&run.from, &run.to, run.regexp);
    };
    let (text, version) = (b.text().clone(), b.version());
    let replacement = match &offer.stop.replaced {
        Some(old) => run
            .replacer
            .replacement_of(&old.text, |i| old.group(i), old.number, false),
        None => with_group_texts(&text, range, offer.stop.groups(), |matched, group| {
            run.replacer.replacement_of(matched, group, run.count, false)
        }),
    };
    let limit = current_text(ed, run).map_or(text.len(), |(_, limit)| limit);
    if let (Some(current_face), Some(lazy_face)) = (ed.reg.faces.id(FACE), ed.reg.faces.id(LAZY_FACE)) {
        let epoch = highlight_epoch(ed);
        let hl = MatchHighlight {
            view: run.view,
            searcher: Some(run.replacer.searcher.clone()),
            current: Some(range.clone()),
            current_face,
            lazy_face,
            version,
            epoch,
            bound: run.limit.is_some().then_some(range.start..limit),
        };
        set_highlight(ed, run.buffer, Some(hl));
    }
    vregex::show(ed, Some(run.live(range.start..limit)));
    question(&run.from, &replacement, run.regexp)
}

fn replace(
    cx: &mut Cx<'_>,
    run: &mut Run,
    offer: &Offer,
    old: Rc<Original>,
    new: String,
) -> Result<Stop, CmdError> {
    let range = offer.range();
    cx.edit(run.buffer)
        .and_then(|mut tx| tx.replace(range.clone(), &new))
        .map_err(|e| CmdError::user(e.to_string()))?;
    let stop = Stop {
        range: range.start..range.start + new.len(),
        text: new,
        replaced: Some(old),
        seen: None,
        gap_edited: false,
    };
    if offer.stacked {
        run.passed -= 1;
        run.stops.remove(run.passed);
    }
    run.edited(run.passed, range.len(), stop.range.len());
    // Leave point after the replacement in case there is no next match.
    put_point(cx.editor(), run, stop.range.end);
    if !offer.replaced() {
        run.count += 1;
    }
    run.pass_over(stop.clone());
    Ok(stop)
}

fn skip(run: &mut Run, offer: Offer) {
    run.pass_over(offer.stop);
}

fn backup(cx: &mut Cx<'_>, run: &mut Run, here: Offer) -> Offer {
    if run.passed == 0 {
        tell(cx, run, String::from("No previous match"));
        return here;
    }
    if here.replaced() && !here.stacked {
        run.stops.insert(run.passed, here.stop);
    }
    run.passed -= 1;
    let stop = run.stops.remove(run.passed);
    run.pos = stop.range.start;
    Offer { stop, stacked: false }
}

/// Undo crosses file boundaries but stops if the replacement or the gap left by a deletion changed.
fn undo(cx: &mut Cx<'_>, run: &mut Run, mut here: Offer, all: bool) -> Result<Offer, CmdError> {
    if here.replaced() && !here.stacked {
        run.stops.insert(run.passed, here.stop.clone());
        run.passed += 1;
        here.stacked = true;
    }
    let mut undone = 0;
    let mut back = None;
    let mut kept = false;
    while all || undone == 0 {
        let Some(at) = run.newest_replaced(all) else {
            match go_back(cx, run)? {
                WentBack::Yes => continue,
                WentBack::Edited => kept = true,
                WentBack::Nowhere => {}
            }
            break;
        };
        let (text, _) = current_text(cx.editor(), run)?;
        let stop = run.stops[at].clone();
        let Some(old) = stop.replaced.as_ref().filter(|_| stop.can_undo(&text)) else {
            kept = true;
            break;
        };
        let old = &old.text;
        cx.edit(run.buffer)
            .and_then(|mut tx| tx.replace(stop.range.clone(), old))
            .map_err(|e| CmdError::user(e.to_string()))?;
        let mut first = at;
        if at < run.passed {
            run.stops.drain(at..run.passed);
        } else {
            run.stops.remove(at);
            if !here.replaced() && !all {
                // Keep this stop behind the later match we're about to offer.
                run.stops.insert(run.passed, here.stop.clone());
                first += 1;
            }
        }
        run.passed = first;
        run.edited(first, stop.range.len(), old.len());
        run.count -= 1;
        undone += 1;
        run.pos = stop.range.start;
        back = Some(Offer::new(
            stop.range.start..stop.range.start + old.len(),
            old.clone(),
            None,
        ));
    }
    if kept {
        tell(
            cx,
            run,
            String::from("A replacement was edited since; it is not undone"),
        );
    } else if undone == 0 {
        tell(cx, run, String::from("Nothing to undo"));
    } else if all {
        let what = if undone == 1 {
            "replacement"
        } else {
            "replacements"
        };
        tell(cx, run, format!("Undid {undone} {what}"));
    }
    Ok(back.unwrap_or(here))
}

enum WentBack {
    Yes,
    Edited,
    Nowhere,
}

fn go_back(cx: &mut Cx<'_>, run: &mut Run) -> Result<WentBack, CmdError> {
    let found = run
        .earlier
        .iter()
        .enumerate()
        .rev()
        .find_map(|(i, r)| Some((i, r.newest_replaced(true)?)));
    let Some((i, at)) = found else {
        return Ok(WentBack::Nowhere);
    };
    let ed = cx.editor();
    let target = &mut run.earlier[i];
    let holds = moved(ed, target, None).is_ok()
        && ed
            .buffers
            .get(target.buffer)
            .is_some_and(|b| target.stops[at].can_undo(b.text()));
    if !holds {
        return Ok(WentBack::Edited);
    }
    set_highlight(ed, run.buffer, None);
    let mut earlier = std::mem::take(&mut run.earlier);
    earlier.truncate(i + 1);
    let Some(mut target) = earlier.pop() else {
        return Ok(WentBack::Nowhere);
    };
    target.view = ed.show_buffer(run.view, target.buffer);
    target.earlier = earlier;
    *run = target;
    Ok(WentBack::Yes)
}

fn tell(cx: &mut Cx<'_>, run: &mut Run, text: String) {
    cx.editor().messages.push(Arc::from(text.as_str()));
    run.note = Some(Note::Told(text));
}

/// Edit just this occurrence, including one left on screen by `replace.act_and_show`.
async fn edit(
    core: &AsyncCx,
    inv: &Invocation,
    run: &mut Run,
    mut offer: Offer,
    exact: bool,
) -> Result<Next, CmdError> {
    let label = if exact {
        "Edit replacement string (exact case): "
    } else {
        "Edit replacement string: "
    };
    let spec = ArgSpec::Text {
        prompt: Arc::from(label),
        history: Some(Arc::from(HISTORY)),
        initial: Initial::Text(Arc::from(run.to.as_str())),
    };
    core.update(|cx| settle_edits(cx, run))?;
    let edited = match prompt::ask(core, Asker::of(inv), &spec, None).await? {
        ArgValue::Text(text) => text.to_string(),
        _ => return Err(CmdError::user("No text was read")),
    };
    let edited = run.replacer.with_replacement(&edited).map_err(CmdError::user)?;
    if !follow(core, inv, run, &mut offer).await? {
        run.pos = offer.range().start;
        return Ok(Next::Ask(None));
    }
    run.show_for_edit(core)?;
    if offer.stop.gap_edited {
        return Ok(Next::Ask(Some(offer)));
    }
    replace_match(core, run, &offer, Some((&edited, exact)))?;
    Ok(Next::Ask(None))
}

/// The prepared change must be the segment's first edit of the buffer.
async fn replace_rest(core: &AsyncCx, inv: &Invocation, run: &mut Run) -> CmdResult {
    let activity =
        ned_core::redisplay::modeline::RunningActivity::begin(core, "replace", "Replacing matches".into())?;
    activity.wait(inv, replace_remaining(core, inv, run)).await?
}

/// Search the original text until every expression succeeds. Re-evaluating
/// a script after a concurrent edit could repeat its side effects.
async fn replace_scripted(core: &AsyncCx, inv: &Invocation, run: &mut Run) -> CmdResult {
    let (text, version) = core.update(|cx| {
        settle_edits(cx, run);
        current_text(cx.editor(), run).map(|(text, _)| (text, run.version))
    })??;
    let mut changes = ChangeSet::builder(text.len());
    let mut count = 0;
    let mut end = None;

    while let Some(offer) = next_match(core, inv, run, end).await? {
        inv.cancel.check()?;
        if run.version != version {
            return Err(ned_core::edit::prepared::changed());
        }
        let range = offer.range();
        let groups = offer.stop.groups();
        let number = run.count + count;
        let sources = run.replacer.expression_sources(&text, range, groups, number);
        let values = evaluate(core, &sources)?;
        // Catch an expression's own edit before the next search commits it.
        if core.update(|cx| current_text(cx.editor(), run))??.0.stamp() != text.stamp() {
            return Err(ned_core::edit::prepared::changed());
        }

        let new = run
            .replacer
            .replacement(&text, range, groups, number, false, &values);

        changes.replace(range.clone(), &new);
        end = Some(range.end);
        count += 1;
        run.pos = range.end;
        if count.is_multiple_of(64) {
            crate::YieldOnce::default().await;
        }
    }

    let Some(end) = end else { return Ok(()) };
    let changes = changes.build();
    let end = changes.map(end, Assoc::After);
    let prepared = core
        .services()
        .cpu
        .run(Prio::Interactive, inv.cancel.clone(), move |_| {
            PreparedChange::from_edits(&text, version, changes)
        })
        .await
        .map_err(|_| CmdError::Cancelled)?;

    core.update(|cx| {
        inv.cancel.check()?;
        crate::stale::check_view(cx.editor(), inv)?;
        crate::stale::apply_user_change(cx, run.buffer, prepared, ned_core::edit::prepared::changed)?;
        put_point(cx.editor(), run, end);
        run.count += count;
        Ok(())
    })?
}

async fn replace_remaining(core: &AsyncCx, inv: &Invocation, run: &mut Run) -> CmdResult {
    if run.replacer.scripted() {
        return replace_scripted(core, inv, run).await;
    }
    // If an edit races the worker, recompute once so a busy buffer can't keep us retrying.
    for _ in 0..2 {
        let (text, limit, fields) = core.update(|cx| {
            moved(cx.editor(), run, None)?;
            let ed = cx.editor();
            let (text, limit) = current_text(ed, run)?;
            let fields = editable::is_editing(ed, run.buffer).then(|| editable::field_ranges(ed, run.buffer));
            Ok::<_, CmdError>((text, limit, fields))
        })??;
        let (replacer, count, version) = (run.replacer.clone(), run.count, run.version);
        let last = run.last_end();
        let mut from = run.pos.min(limit);
        let mut parts = Vec::new();
        for ahead in &run.stops[run.passed..] {
            parts.push(from..ahead.range.start.clamp(from, limit));
            from = ahead.range.end.clamp(from, limit);
        }
        parts.push(from..limit);
        let (prepared, n, end) = core
            .services()
            .cpu
            .run(Prio::Interactive, inv.cancel.clone(), move |tok| {
                let replaced = replace_parts(&replacer, &text, &parts, fields.as_deref(), last, count, tok)?;
                let prepared = PreparedChange::from_edits(&text, version, replaced.changes);
                Ok::<_, SearchError>((prepared, replaced.count, replaced.end))
            })
            .await
            .map_err(|_| CmdError::Cancelled)?
            .map_err(search_error)?;
        let applied = core.update(|cx| {
            crate::stale::check_view(cx.editor(), inv)?;
            if cx
                .editor()
                .buffers
                .get(run.buffer)
                .is_some_and(|b| b.version() != version)
            {
                return Ok(false);
            }
            crate::stale::apply_user_change(cx, run.buffer, prepared, ned_core::edit::prepared::changed)?;
            if let Some(end) = end {
                put_point(cx.editor(), run, end);
            }
            Ok::<_, CmdError>(true)
        })??;
        if applied {
            run.count += n;
            return Ok(());
        }
    }
    Err(CmdError::user("The buffer kept changing; the replacing stopped"))
}

fn put_point(ed: &mut Editor, run: &Run, at: Pos) {
    ed.flush(run.buffer);
    let len = ed.buffers.get(run.buffer).map_or(0, |b| b.text().len());
    if let Some(v) = ed.views.get_mut(run.view).filter(|v| v.buffer == run.buffer) {
        let i = v.sels.primary_index();
        let mark = v.sels.primary().mark;
        v.sels.set(
            i,
            Selection {
                head: at.min(len),
                mark,
                goal: None,
            },
        );
    }
}

fn template_syntax(syntax: Syntax) -> TemplateSyntax {
    match syntax {
        Syntax::Emacs => TemplateSyntax::Emacs,
        _ => TemplateSyntax::Ned,
    }
}

fn begin(cx: &mut Cx<'_>, view: ViewId) -> Result<BufferId, CmdError> {
    let ed = cx.editor();
    let v = ed
        .views
        .get(view)
        .ok_or_else(|| CmdError::user(ned_core::view::WINDOW_CLOSED))?;
    let buffer = v.buffer;
    ed.flush(buffer);
    let v = &ed.views[view];
    let point = v.sels.primary().head;
    let mark = v.sels.primary().mark;
    ops::deactivate(ed, view);
    ops::push_mark(ed, buffer, mark, point);
    Ok(buffer)
}

#[derive(Clone)]
struct Pair {
    replacer: Replacer,
    from: String,
    to: String,
    regexp: bool,
}

fn begin_run(cx: &mut Cx<'_>, inv: &Invocation, pair: Pair, scope: &Scope) -> Result<Run, CmdError> {
    let range = scope.now(cx, inv)?;
    let buffer = begin(cx, inv.view)?;
    Ok(new_run(cx, inv.view, buffer, range, scope.in_region, pair))
}

fn new_run(
    cx: &mut Cx<'_>,
    view: ViewId,
    buffer: BufferId,
    scope: Range<Pos>,
    in_region: bool,
    pair: Pair,
) -> Run {
    let ed = cx.editor();
    ed.flush(buffer);
    // A reload can leave the preview's end short of EOF even without a region.
    let limit = ed
        .buffers
        .get_mut(buffer)
        .filter(|b| in_region || scope.end < b.text().len())
        .map(|b| b.derived().anchors.hold(scope.end, Gravity::Right));
    let mut run = Run {
        view,
        buffer,
        replacer: pair.replacer,
        from: pair.from,
        regexp: pair.regexp,
        to: pair.to,
        limit,
        pos: scope.start,
        count: 0,
        stops: Vec::new(),
        passed: 0,
        version: Version::default(),
        edits: 0,
        note: None,
        file: None,
        earlier: Vec::new(),
    };
    settle_edits(cx, &mut run);
    run
}

const QUESTION_KEYS: &str = "(\\[replace.help] for help) ";

fn question(from: &str, to: &str, regexp: bool) -> String {
    let what = if regexp { "regexp " } else { "" };
    format!(
        "Query replacing {what}{} with {}: ",
        char_descriptions(from),
        char_descriptions(to)
    )
}

/// Capture the scope before prompting so selection changes cannot alter it.
#[derive(Clone)]
struct Scope {
    range: Range<Pos>,
    in_region: bool,
    version: Version,
}

impl Scope {
    fn of(cx: &mut Cx<'_>, inv: &Invocation) -> Result<Scope, CmdError> {
        let version = searched_buffer(cx, inv)?.version();
        let ed = cx.editor();
        ed.flush(inv.buffer);
        if !ned_core::option::opt(ed, crate::isearch::REPLACE_WHOLE_BUFFER, inv.buffer, inv.view)
            && let Some(block) = ops::selected_block(ed, inv)?
        {
            let text = ed
                .buffers
                .get(inv.buffer)
                .ok_or_else(ned_core::edit::prepared::changed)?
                .text();
            let range = crate::isearch::single_row(text, block)
                .ok_or_else(|| CmdError::user("Replace needs a continuous selection"))?;
            return Ok(Scope {
                range,
                in_region: true,
                version,
            });
        }
        let (range, in_region) =
            scope_of(cx.editor(), inv.view).ok_or_else(|| CmdError::user(ned_core::view::WINDOW_CLOSED))?;
        Ok(Scope {
            range,
            in_region,
            version,
        })
    }

    fn now(&self, cx: &mut Cx<'_>, inv: &Invocation) -> Result<Range<Pos>, CmdError> {
        map_match_since(searched_buffer(cx, inv)?, self.version, &self.range)
            .ok_or_else(ned_core::edit::prepared::changed)
    }
}

/// Both the preview and the run honor the same scope, including a selection left by Find.
fn scope_of(ed: &Editor, view: ViewId) -> Option<(Range<Pos>, bool)> {
    let v = ed.views.get(view)?;
    let len = ed.buffers.get(v.buffer)?.text().len();
    if ned_core::option::opt(ed, crate::isearch::REPLACE_WHOLE_BUFFER, v.buffer, view) {
        return Some((0..len, false));
    }
    if let Some(region) = crate::mark::active_range(&v.sels) {
        return Some((region, true));
    }
    Some((v.sels.primary().head.min(len)..len, false))
}

fn pattern_of(
    ed: &Editor,
    view: ViewId,
    from: &str,
    regexp: bool,
) -> Option<(Result<Pattern, String>, TemplateSyntax)> {
    let buffer = ed.views.get(view)?.buffer;
    let case = case_rule(ed, buffer, view).mode();
    let syntax = regex_syntax(ed, buffer, view);
    let pattern = if regexp {
        Pattern::compile(from, syntax, case, Context::Buffer).map_err(|e| vregex::error_line(&e))
    } else {
        Ok(Pattern::literal(from, case))
    };
    Some((pattern, template_syntax(syntax)))
}

#[derive(Clone)]
struct Previews {
    view: ViewId,
    regexp: bool,
    scope: Scope,
}

impl Previews {
    fn of(inv: &Invocation, regexp: bool, scope: &Scope) -> Previews {
        Previews {
            view: inv.view,
            regexp,
            scope: scope.clone(),
        }
    }

    fn base(&self, pattern: Pattern, syntax: TemplateSyntax) -> Result<Replacer, String> {
        Replacer::new(pattern, "", self.regexp, syntax).map_err(|e| vregex::error_line(&e))
    }

    fn live(&self, base: &Replacer, to: Option<&str>) -> Result<Option<Live>, String> {
        let replacer = to
            .filter(|to| !to.is_empty())
            .map(|to| base.with_replacement(to))
            .transpose()?;
        Ok(Some(Live {
            view: self.view,
            searcher: base.capturing(),
            replacer,
            bound: Some(self.scope.range.clone()),
            version: self.scope.version,
            first: 0,
            matches: true,
        }))
    }

    fn of_pattern(&self) -> Watcher {
        let previews = self.clone();
        let compiled: RefCell<Option<(String, Result<Replacer, String>)>> = RefCell::new(None);
        Rc::new(move |ed: &mut Editor, from: &str| {
            if from.is_empty() {
                return Ok(None);
            }
            let mut compiled = compiled.borrow_mut();
            if compiled.as_ref().is_none_or(|(seen, _)| seen != from) {
                let Some((pattern, syntax)) = pattern_of(ed, previews.view, from, previews.regexp) else {
                    return Ok(None);
                };
                let base = pattern.and_then(|p| previews.base(p, syntax));
                *compiled = Some((from.to_owned(), base));
            }
            match compiled.as_ref().map(|(_, base)| base) {
                Some(Ok(base)) => previews.live(base, None),
                Some(Err(e)) => Err(e.clone()),
                None => Ok(None),
            }
        })
    }

    fn of_replacement(&self, base: Replacer) -> Watcher {
        let previews = self.clone();
        Rc::new(move |_: &mut Editor, typed: &str| previews.live(&base, Some(typed)))
    }
}

async fn query(core: AsyncCx, inv: Invocation, regexp: bool) -> CmdResult {
    let what = if regexp {
        "Query replace regexp"
    } else {
        "Query replace"
    };
    let scope = core.update(|cx| Scope::of(cx, &inv))??;
    let pair = read_pair(
        &core,
        &inv,
        &title(what, &scope),
        &Previews::of(&inv, regexp, &scope),
    )
    .await?;
    let run = core.update(|cx| begin_run(cx, &inv, pair, &scope))??;
    perform(&core, &inv, run).await
}

async fn replace_regexp(core: AsyncCx, inv: Invocation) -> CmdResult {
    let scope = core.update(|cx| Scope::of(cx, &inv))??;
    let title = title("Replace regexp", &scope);
    let pair = read_pair(&core, &inv, &title, &Previews::of(&inv, true, &scope)).await?;
    let mut run = core.update(|cx| begin_run(cx, &inv, pair, &scope))??;
    replace_rest(&core, &inv, &mut run).await?;
    let n = run.count;
    core.update(|cx| cx.editor().message(replaced(n)))
        .map_err(CmdError::from)
}

fn title(what: &str, scope: &Scope) -> String {
    if scope.in_region {
        format!("{what} in region")
    } else {
        what.to_owned()
    }
}

fn replacement_base(
    core: &AsyncCx,
    inv: &Invocation,
    from: &str,
    regexp: bool,
) -> Result<Replacer, CmdError> {
    let (pattern, syntax) = core
        .read(|r| pattern_of(r.editor(), inv.view, from, regexp))?
        .ok_or_else(|| CmdError::user(ned_core::view::WINDOW_CLOSED))?;
    Replacer::new(pattern.map_err(CmdError::user)?, "", regexp, syntax).map_err(CmdError::user)
}

/// Only a valid template can become the next default. Use the same search and
/// template syntax the replacement prompt previewed, even across a settings reload.
fn pair_of(core: &AsyncCx, base: &Replacer, from: String, to: String) -> Result<Pair, CmdError> {
    let replacer = base.with_replacement(&to).map_err(CmdError::user)?;
    core.update(|cx| {
        cx.editor().ext.get_or_default::<Defaults>().0 =
            Some((Arc::from(from.as_str()), Arc::from(to.as_str())));
    })?;
    Ok(Pair {
        regexp: matches!(replacer.to, Replacement::Template(_)),
        replacer,
        from,
        to,
    })
}

async fn read_pair(
    core: &AsyncCx,
    inv: &Invocation,
    title: &str,
    previews: &Previews,
) -> Result<Pair, CmdError> {
    let last = core.update(|cx| cx.editor().ext.get_or_default::<Defaults>().0.clone())?;
    let label = match &last {
        Some((from, to)) => format!("{title} (default {from} → {to}): "),
        None => format!("{title}: "),
    };
    let answer = ask_text(core, inv, &label, previews.of_pattern()).await?;
    let (from, to) = match (answer.as_str(), &last) {
        ("", Some((from, to))) => (from.to_string(), Some(to.to_string())),
        ("", None) => return Err(CmdError::user("Nothing to replace")),
        _ => (answer, None),
    };
    let base = replacement_base(core, inv, &from, previews.regexp)?;
    let to = match to {
        Some(to) => to,
        None => {
            let watch = previews.of_replacement(base.clone());
            ask_text(core, inv, &format!("{title} {from} with: "), watch).await?
        }
    };
    pair_of(core, &base, from, to)
}

async fn ask_text(core: &AsyncCx, inv: &Invocation, label: &str, watch: Watcher) -> Result<String, CmdError> {
    let spec = ArgSpec::Text {
        prompt: Arc::from(label),
        history: Some(Arc::from(HISTORY)),
        initial: Initial::Empty,
    };
    match ask_watched(core, inv, &spec, watch).await? {
        ArgValue::Text(text) => Ok(text.to_string()),
        _ => Err(CmdError::user("No text was read")),
    }
}

/// The search positions and the change log must describe the same text on both sides of the prompt.
fn searched_buffer<'a>(cx: &'a mut Cx<'_>, inv: &Invocation) -> Result<&'a Buffer, CmdError> {
    crate::stale::check_view(cx.editor(), inv)?;
    commit_buffer(cx, inv.buffer);
    cx.editor()
        .buffers
        .get(inv.buffer)
        .ok_or_else(ned_core::edit::prepared::changed)
}

pub(crate) async fn from_isearch(
    core: &AsyncCx,
    inv: &Invocation,
    ended: &Ended,
    pattern: Pattern,
) -> CmdResult {
    let regexp = ended.query.regexp;
    let from = ended.query.text.clone();
    let title = if regexp {
        "Query replace regexp"
    } else {
        "Query replace"
    };
    let whole = ended.bound.is_none()
        && core.read(|r| {
            ned_core::option::opt(
                r.editor(),
                crate::isearch::REPLACE_WHOLE_BUFFER,
                ended.buffer,
                ended.view,
            )
        })?;
    let start = if whole {
        0
    } else {
        ended
            .matched
            .as_ref()
            .map_or(ended.point, |m| m.start.min(ended.point))
    };
    let syntax = template_syntax(ended.query.syntax);
    let (version, end) = core.update(|cx| {
        let b = searched_buffer(cx, inv)?;
        Ok::<_, CmdError>((
            b.version(),
            ended.bound.as_ref().map_or(b.text().len(), |r| r.end),
        ))
    })??;
    let scope = Scope {
        range: start..end.max(start),
        version,
        in_region: ended.bound.is_some(),
    };
    let previews = Previews::of(inv, regexp, &scope);
    let base = previews.base(pattern, syntax).map_err(CmdError::user)?;
    let watch = previews.of_replacement(base.clone());
    let to = ask_text(core, inv, &format!("{title} {from} with: "), watch).await?;
    let pair = pair_of(core, &base, from, to)?;
    let run = core.update(|cx| {
        let range = scope.now(cx, inv)?;
        let start = range.start;
        let bound = scope.in_region.then_some(range.end);
        let v = &mut cx.editor().views[ended.view];
        let i = v.sels.primary_index();
        match bound {
            Some(end) => {
                v.sels.set(
                    i,
                    Selection {
                        head: start,
                        mark: Some(end),
                        goal: None,
                    },
                );
                v.sels.set_region(RegionState::Active);
            }
            None => {
                v.sels.set(i, Selection::at(start));
            }
        }
        let buffer = begin(cx, ended.view)?;
        Ok::<_, CmdError>(new_run(cx, ended.view, buffer, range, scope.in_region, pair))
    })??;
    perform(core, inv, run).await
}

fn query_replace(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(query(core, inv, false))
}

fn query_replace_regexp(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (Some(ArgValue::Text(from)), Some(ArgValue::Text(to))) = (args.get(0), args.get(1)) else {
            return query(core, inv, true).await;
        };
        let (from, to) = (from.to_string(), to.to_string());
        let files: Vec<PathBuf> = args
            .0
            .iter()
            .skip(2)
            .filter_map(|arg| match arg {
                ArgValue::Path(path) => Some(path.clone()),
                _ => None,
            })
            .collect();
        // Visiting files may switch views and local search settings.
        let base = replacement_base(&core, &inv, &from, true)?;
        let pair = pair_of(&core, &base, from, to)?;
        if !files.is_empty() {
            return query_files(&core, &inv, pair, files).await;
        }
        let run = core.update(|cx| {
            let scope = Scope::of(cx, &inv)?;
            begin_run(cx, &inv, pair, &scope)
        })??;
        perform(&core, &inv, run).await
    })
}

fn regexp_replace(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(replace_regexp(core, inv))
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let isearch = reg.editor().reg.faces.id(crate::isearch::CURRENT_FACE);
    reg.face(
        FACE,
        FaceSpec {
            inherit: isearch.into_iter().collect(),
            ..FaceSpec::default()
        },
    );
    choice::install_map_over_shared(reg, QUERY_MAP);
    for (name, what) in ANSWERS {
        let doc = format!("In the question at each match of a query replace (`replace.query`): {what}");
        reg.command(choice::answer(StaticPlace::States(&[QUERY_MAP]), name, &doc))?;
    }
    reg.command(
        CommandDef::anywhere(
            "replace.query",
            "Replace a string, asking at each match. Use the primary selection or, if it is empty, the \
             first nonempty selection in buffer order. With no selection, start at point. \
             `search.replace_whole_buffer` overrides both rules.",
            Handler::Async(query_replace),
        )
        .on_text(),
    )?;
    reg.command(
        CommandDef::anywhere(
            "replace.query_regexp",
            "Replace a regexp’s matches with a template, asking at each match. Use the primary selection \
             or, if it is empty, the first nonempty selection in buffer order. With no selection, \
             start at point. `search.replace_whole_buffer` overrides both rules.",
            Handler::Async(query_replace_regexp),
        )
        .on_text(),
    )?;
    reg.command(
        CommandDef::anywhere(
            "replace.regexp",
            "Replace every match of a regexp with a template in one change. Use the primary selection \
             or, if it is empty, the first nonempty selection in buffer order. With no selection, \
             start at point. `search.replace_whole_buffer` overrides both rules.",
            Handler::Async(regexp_replace),
        )
        .on_text(),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use ned_base::CancelToken;
    use ned_search::buffer::Direction;
    use ned_search::regex::CaseMode;

    use super::*;

    #[test]
    fn regexp_replacements_count_matches_and_skip_empty_ones_after_a_match() {
        for (source, from, to, expected) in [
            ("a a a", "a", r"x\#", "x0 x1 x2"),
            ("baaac", "a*", "-", "-b-c-"),
            ("abc", "x*", "-", "-a-b-c-"),
        ] {
            let pattern = Pattern::compile(from, Syntax::Emacs, CaseMode::Smart, Context::Buffer).unwrap();
            let replacer = Replacer::new(pattern, to, true, TemplateSyntax::Emacs).unwrap();
            let mut text = Text::from(source);
            replace_all(&replacer, &text, 0..text.len(), 0, &CancelToken::never())
                .unwrap()
                .changes
                .apply(&mut text);
            assert_eq!(
                text.slice(0..text.len()).to_string(),
                expected,
                "{from:?} on {source:?}"
            );
        }
    }

    #[test]
    fn groups_come_from_the_text_around_a_match_on_a_long_line() {
        let line = "x,".repeat(50_000);
        let text = Text::from(format!("{line} a_b,{line}").as_str());
        let pattern =
            Pattern::compile(r"\(a\)_\(b\)\b", Syntax::Emacs, CaseMode::Smart, Context::Buffer).unwrap();
        let replacer = Replacer::new(pattern, r"\2-\1", true, TemplateSyntax::Emacs).unwrap();
        let start = line.len() + 1;
        let first = |replacer: &Replacer, text: &Text| {
            let search = replacer.capturing().search(text, 0, Direction::Forward, false);
            let hit = search.run(&CancelToken::never()).unwrap().unwrap();
            (
                hit.range.clone(),
                replacer.replacement(text, &hit.range, &hit.groups, 0, false, &[]),
            )
        };
        assert_eq!(first(&replacer, &text), (start..start + 3, "b-a".into()));
        let edited = replacer.with_replacement(r"[\&]").unwrap();
        assert_eq!(first(&edited, &text), (start..start + 3, "[a_b]".into()));
        let far = format!("{}{}", "y".repeat(400), "a");
        let text = Text::from(format!("{far}b").as_str());
        let pattern =
            Pattern::compile(r"(?<=y{300}a)(b)", Syntax::Ned, CaseMode::Smart, Context::Buffer).unwrap();
        let replacer = Replacer::new(pattern, r"<\1>", true, TemplateSyntax::Ned).unwrap();
        assert_eq!(first(&replacer, &text), (401..402, "<b>".into()));
    }

    #[test]
    fn capture_groups_follow_the_search_within_the_region() {
        for (source, end, pattern, template, expected) in [
            ("aa", 1, r"(a$)|(a+)", r"<\g<2>>", "<a>a"),
            ("aa", 1, r"(a\b)|(a+)", r"<\g<2>>", "<a>a"),
            ("aa", 1, r"(a\z)|(a+)", r"<\g<2>>", "<a>a"),
            ("abcd", 2, r"(a\w*)", r"<\g<1>>", "<ab>cd"),
            ("foo\r\n", 5, r"(foo$)|(foo)", r"[\g<1>]", "[foo]\r\n"),
            ("foo\r\n", 5, r"(?=f)(?:(foo$)|(foo))", r"[\g<1>]", "[foo]\r\n"),
            ("abc", 3, "(?>abc|a)b|(ab)", r"[\g<1>]", "[ab]c"),
            ("abc", 3, "a(?:bc)?+b|(ab)", r"[\g<1>]", "[ab]c"),
        ] {
            assert_eq!(expanded(pattern, template, source, 0..end), expected, "{pattern}");
        }
    }

    fn expanded(pattern: &str, to: &str, text: &str, scope: Range<Pos>) -> String {
        let pattern = Pattern::compile(pattern, Syntax::Python, CaseMode::Exact, Context::Buffer).unwrap();
        let r = Replacer::new(pattern, to, true, TemplateSyntax::Ned).unwrap();
        let mut text = Text::from(text);
        replace_all(&r, &text, scope, 0, &CancelToken::never())
            .unwrap()
            .changes
            .apply(&mut text);
        text.slice(0..text.len()).to_string()
    }

    #[test]
    fn a_group_in_a_look_around_is_whole() {
        let bs = "b".repeat(5000);
        let text = format!("a{bs}");
        assert_eq!(
            expanded("a(?=(b+))", r"[\g<1>]", &text, 0..text.len()),
            format!("[{bs}]{bs}")
        );
        assert_eq!(
            expanded("a(?=(b+))", r"[\g<1>]", &text, 0..1),
            format!("[{bs}]{bs}"),
            "past the end of the region"
        );
    }

    #[test]
    fn a_region_replacement_looks_past_the_region_and_changes_nothing_there() {
        let text = format!("a{}z", "b".repeat(5000));
        assert_eq!(expanded("a(?!b+z)", "X", &text, 0..1), text);
        assert_eq!(expanded("(?=a)a+", "X", "aaaa", 0..2), "Xaa");
    }
}
