// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! `prompt.export` turns a session's candidates into a buffer.
//! Resolve modes by name because `ned-complete` cannot depend on `ned-edit`.
//! An exporter registered for the picker takes precedence over one registered for the category.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BatchLimits, BufferId, CancelToken, FaceId, Merge, Prio, PromptId, UnitId};
use ned_core::buffer::kind::Group;
use ned_core::buffer::provider::{BufferProvider, Refresh};
use ned_core::buffer::{BufferFlags, BufferKind, BufferSpec};
use ned_core::command::dispatch::run_nested;
use ned_core::command::{
    ArgValue, Args, CmdResult, CommandDef, Handler, Invocation, InvokeOrigin, StaticPlace,
};
use ned_core::edit::{Caps, Origin};
use ned_core::keymap::map::{self, Predicate};
use ned_core::keymap::resolve::KeyCtx;
use ned_core::list::align;
use ned_core::list::buffers::{self, Row};
use ned_core::list::editable::is_editing;
use ned_core::list::header::{Count, Noun, Place, search_header};
use ned_core::list::index::{FileRef, Item, ItemKind, Target};
use ned_core::list::table::{self, TableRow};
use ned_core::project::root::normalize;
use ned_core::prompt::annotation::{self, Field};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::{BatchApply, Progress, StreamStep, TaskScope};
use ned_core::session::restore::{failed_placeholder, live};
use ned_core::value::Value;
use ned_core::view::display_rule::{DisplayAction, DisplayParams, display_buffer};
use ned_core::{AsyncCx, CmdError, Cx, Editor};
use ned_display::Icon;
use ned_text::Selection;
use smallvec::smallvec;
use tokio::sync::oneshot;

use crate::input;
use crate::pickers::fd::FileSelection;
use crate::presenter::render::{DOC_FACE, doc_text};
use crate::session::{self, Matching, PickerContext, SearchPlace, SessionRecipe, no_session, with_session};
use crate::source::{Candidate, Category, Source, collect};

#[derive(Clone)]
pub struct Export {
    pub prompt: Arc<str>,
    /// Picker name, falling back to the prompt label.
    pub source: Arc<str>,
    /// Includes the filter joined by [`input::joined`].
    pub input: Arc<str>,
    pub dir: PathBuf,
    /// Where the session searched, when its directory does not say it ([`session::SessionSpec::place`]).
    pub place: Option<SearchPlace>,
    pub category: Category,
    /// Every candidate that matches now, in the shown order (not only the visible rows).
    pub candidates: Vec<Candidate>,
    pub recipe: Option<SessionRecipe>,
}

impl Export {
    pub fn place(&self) -> Place<'_> {
        self.place
            .as_ref()
            .map_or(Place::Dir(&self.dir), SearchPlace::as_place)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ExportKey {
    Picker(Arc<str>),
    Category(Category),
}

pub trait Exporter {
    fn export(&self, cx: &mut Cx<'_>, export: Export) -> Result<BufferId, CmdError>;

    /// A directory exporter can read the paths directly on its listing worker.
    fn export_files(
        &self,
        cx: &mut Cx<'_>,
        mut export: Export,
        files: FileSelection,
    ) -> Result<BufferId, CmdError> {
        export.candidates = files.candidates(&CancelToken::quit_scoped(&cx.services().interrupt.quit))?;
        self.export(cx, export)
    }
}

type Registered = (UnitId, Rc<dyn Exporter>);

#[derive(Default)]
struct Exporters(HashMap<ExportKey, Vec<Registered>>);

/// The newest registration wins while its unit lives.
pub fn define_exporter(
    reg: &mut Registrar<'_>,
    key: ExportKey,
    exporter: Rc<dyn Exporter>,
) -> Result<(), RegisterError> {
    if matches!(&key, ExportKey::Picker(name) if name.is_empty()) {
        return Err(RegisterError::Invalid(Arc::from(
            "an exporter's picker needs a name",
        )));
    }
    let unit = reg.unit();
    let ed = reg.editor();
    ed.ext
        .get_or_default::<Exporters>()
        .0
        .entry(key.clone())
        .or_default()
        .push((unit, exporter));
    ed.units.record(
        unit,
        Box::new(move |cx| {
            if let Some(list) = cx
                .editor()
                .ext
                .get_mut::<Exporters>()
                .and_then(|e| e.0.get_mut(&key))
            {
                list.retain(|(owner, _)| *owner != unit);
            }
        }),
    );
    Ok(())
}

fn exporter(ed: &Editor, key: &ExportKey) -> Option<Rc<dyn Exporter>> {
    ed.ext
        .get::<Exporters>()?
        .0
        .get(key)?
        .iter()
        .rev()
        .find(|(unit, _)| ed.units.is_open(*unit))
        .map(|(_, e)| Rc::clone(e))
}

/// Expand `… more` rows so exported sections are complete.
fn whole(source: &dyn Source, candidates: Vec<Candidate>) -> Vec<Candidate> {
    if !source.titles_sections() {
        return candidates;
    }
    candidates
        .into_iter()
        .flat_map(|c| source.more_rows(&c).unwrap_or_else(|| vec![c]))
        .collect()
}

/// Synchronous callers can only use a settled, complete result.
pub fn export(cx: &mut Cx<'_>, prompt: PromptId) -> Result<BufferId, CmdError> {
    let id = session::of_prompt(cx.editor(), prompt).ok_or_else(no_session)?;
    let answer = with_session(cx, id, |cx, s| {
        s.follow_input(cx);
        s.settled_answer()
    })
    .ok_or_else(no_session)??;
    export_rows(cx, prompt, answer)
}

/// Lua may be running outside a task. Finish an expanded file search when its last batch arrives.
pub(crate) fn export_session(cx: &mut Cx<'_>, prompt: PromptId) -> CmdResult {
    let id = session::of_prompt(cx.editor(), prompt).ok_or_else(no_session)?;
    let wait = with_session(cx, id, |cx, s| {
        s.follow_input(cx);
        s.export_needs_wait()
            .then(|| (s.input_revision(), s.when_settled(cx)))
    })
    .ok_or_else(no_session)?;
    let Some((revision, answer)) = wait else {
        return export(cx, prompt).map(drop);
    };
    cx.spawn(TaskScope::QuitScoped, "prompt.export", move |core| {
        Box::pin(async move {
            let Ok(settled) = answer.await else { return };
            let _ = core.update(|cx| {
                if with_session(cx, id, |cx, s| s.export_current(cx, revision)) == Some(true)
                    && let Err(err) = settled.and_then(|rows| export_rows(cx, prompt, rows))
                {
                    cx.editor().report_error("prompt.export", &err);
                }
            });
        })
    });
    Ok(())
}

fn export_rows(cx: &mut Cx<'_>, prompt: PromptId, answer: session::Settled) -> Result<BufferId, CmdError> {
    let id = session::of_prompt(cx.editor(), prompt).ok_or_else(no_session)?;
    let (candidates, files) = match answer.rows {
        Matching::Candidates(rows) => (rows, None),
        Matching::Files(files) => (Vec::new(), Some(files)),
    };
    let (mut export, own) = with_session(cx, id, |cx, s| {
        let typed = ned_core::prompt::buffer::input(cx.editor(), prompt).unwrap_or_default();
        let input: Arc<str> = Arc::from(s.whole_input(&typed));
        let prompt = Arc::clone(&s.spec().prompt);
        let export = Export {
            source: s
                .picker()
                .map_or_else(|| Arc::from(prompt.trim_end_matches([':', ' '])), Arc::clone),
            prompt,
            recipe: s.picker().map(|picker| SessionRecipe {
                picker: Arc::clone(picker),
                input: Arc::clone(&input),
                searched: s.spec().source.searched_buffers(),
                dir: s.dir().to_path_buf(),
                dirs: match &s.spec().place {
                    Some(SearchPlace::Dirs(dirs)) if dirs.len() > 1 => dirs.clone(),
                    _ => Vec::new(),
                },
            }),
            input,
            dir: s.dir().to_path_buf(),
            place: s.spec().place.clone(),
            category: s.category().clone(),
            candidates: whole(&*s.spec().source, candidates),
        };
        let own = Own {
            source: Rc::clone(&s.spec().source),
            context: s.picker().map(|_| s.export_context()),
            narrow: s.narrow(),
            commands: s.command_context(cx.editor()).cloned(),
        };
        (export, own)
    })
    .ok_or_else(no_session)?;
    if answer.cut && export.category == Category::File {
        return Err(CmdError::user("The file listing is incomplete"));
    }
    if files.is_none() && export.candidates.is_empty() {
        return Err(CmdError::user("Nothing to export"));
    }
    let ed = cx.editor();
    let chosen = export
        .recipe
        .as_ref()
        .and_then(|r| exporter(ed, &ExportKey::Picker(Arc::clone(&r.picker))))
        .or_else(|| exporter(ed, &ExportKey::Category(export.category.clone())));
    let buffer = match (chosen, files) {
        (Some(exporter), Some(files)) => exporter.export_files(cx, export, files)?,
        (Some(exporter), None) => exporter.export(cx, export)?,
        (None, files) => {
            if let Some(files) = files {
                export.candidates =
                    files.candidates(&CancelToken::quit_scoped(&cx.services().interrupt.quit))?;
            }
            default_export(cx, export, Some(own))?
        }
    };
    // The prompt goes without an answer so the command that opened it ends quietly.
    if let Some(prompt_buffer) = cx.editor().prompts.get(prompt).map(|p| p.buffer) {
        cx.editor().kill_buffer(prompt_buffer);
    }
    display_buffer(cx, buffer, DisplayAction::BottomPopup, DisplayParams::POPUP);
    Ok(buffer)
}

/// Bypass the picker exporter when it delegates to another category, as for `rg -l`.
pub fn export_category(cx: &mut Cx<'_>, export: Export) -> Result<BufferId, CmdError> {
    match exporter(cx.editor(), &ExportKey::Category(export.category.clone())) {
        Some(exporter) => exporter.export(cx, export),
        None => export_list(cx, export),
    }
}

/// Preserve the source's row text and targets even for categories with a custom listing.
pub fn export_list(cx: &mut Cx<'_>, export: Export) -> Result<BufferId, CmdError> {
    default_export(cx, export, None)
}

/// Opens the native list for a search that is still producing rows. A registered
/// category exporter receives the whole answer once the search finishes.
pub fn begin_category_search(
    cx: &mut Cx<'_>,
    export: &Export,
) -> Result<(BufferId, Option<Rc<dyn Exporter>>), CmdError> {
    let custom = exporter(cx.editor(), &ExportKey::Category(export.category.clone()));
    let kind = ListKind::of(&export.category, &export.candidates);
    let shown = input::shown(&export.input);
    let buffer = export_buffer(cx, kind, &shown, export);
    let mut header = search_header(&export.source, &shown, export.place(), None);
    header.push_str("   Searching…\n");
    reset_list(cx, buffer, kind, &header)?;
    table::hide(cx.editor(), buffer);
    Ok((buffer, custom))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ListKind {
    Locations,
    Buffers,
    Help,
}

impl ListKind {
    fn of(category: &Category, candidates: &[Candidate]) -> ListKind {
        let help = |c: &Candidate| matches!(c.target, Some(Target::Help(_)));
        match category {
            Category::Buffer => ListKind::Buffers,
            _ if !candidates.is_empty() && candidates.iter().all(help) => ListKind::Help,
            _ => ListKind::Locations,
        }
    }

    fn mode(self) -> &'static str {
        match self {
            ListKind::Locations | ListKind::Help => ned_core::list::RESULTS_MODE,
            ListKind::Buffers => "buffer-list",
        }
    }

    fn item(self) -> ItemKind {
        match self {
            ListKind::Locations => ItemKind::Match,
            ListKind::Buffers | ListKind::Help => ItemKind::Entry,
        }
    }

    fn behavior(self) -> Option<&'static str> {
        match self {
            ListKind::Locations => Some(ned_core::list::LINES_BEHAVIOR),
            ListKind::Help => Some(ned_core::list::HELP_BEHAVIOR),
            ListKind::Buffers => None,
        }
    }
}

fn export_buffer(cx: &mut Cx<'_>, kind: ListKind, shown: &str, export: &Export) -> BufferId {
    let dir = &export.dir;
    let title = if shown.is_empty() { &*export.source } else { shown };
    let name = format!("{}: {title}", kind.mode());
    let ed = cx.editor();

    // Two unfiltered pickers can answer different questions, e.g. references to different symbols.
    let existing = if shown.is_empty() {
        None
    } else {
        ed.buffers
            .find_matching(&name, |b| &*b.props.kind == EXPORT_KIND && !is_editing(ed, b.id))
    };

    match existing {
        Some(b) => {
            // A location list and a list of help rows of the same input share the name.
            if let Some(buffer) = ed.buffers.get_mut(b) {
                buffer.dir = dir.to_owned();
                buffer.provider = None;
                buffer.ext.remove::<CancelOnDrop>();
            }
            behave(ed, b, kind);
            b
        }
        None => {
            let spec = BufferSpec::new(&name, BufferKind::Special)
                .tool(EXPORT_KIND)
                .in_dir(dir.to_owned())
                .with_flags(BufferFlags::READ_ONLY);
            let b = ed.create_buffer(spec);
            activate(cx, b, kind);
            b
        }
    }
}

fn default_export(cx: &mut Cx<'_>, mut export: Export, own: Option<Own>) -> Result<BufferId, CmdError> {
    let kind = ListKind::of(&export.category, &export.candidates);
    let shown = input::shown(&export.input);
    let buffer = export_buffer(cx, kind, &shown, &export);
    let candidates = std::mem::take(&mut export.candidates);
    let heading = Heading {
        source: &export.source,
        input: &shown,
        place: export.place(),
        category: &export.category,
    };
    fill(cx, buffer, kind, &heading, candidates, None)?;
    let dirs = export.recipe.as_ref().map(|r| r.dirs.clone()).unwrap_or_default();
    let search = match (export.recipe, own) {
        (Some(recipe), own) => Some(Search::Picker(recipe.picker, own)),
        (None, Some(own)) => Some(Search::Own(own)),
        (None, None) => None,
    };
    if let Some(search) = search
        && let Some(b) = cx.editor().buffers.get_mut(buffer)
    {
        b.provider = Some(Rc::new(Rerun {
            source: export.source,
            input: export.input,
            dir: export.dir,
            place: export.place,
            dirs,
            search,
            kind,
            category: export.category,
        }));
    }
    Ok(buffer)
}

struct Heading<'a> {
    source: &'a str,
    input: &'a str,
    place: Place<'a>,
    category: &'a Category,
}

impl Heading<'_> {
    fn line(&self, count: usize) -> String {
        let noun = match self.category {
            Category::File => Noun::FILE,
            Category::Directory => Noun::DIRECTORY,
            Category::Buffer => Noun::BUFFER,
            Category::Location => Noun::MATCH,
            _ => Noun::ITEM,
        };
        let found = Count::new(count, noun);
        let mut header = search_header(self.source, self.input, self.place, Some(found));
        header.push('\n');
        header
    }
}

fn behave(ed: &mut Editor, buffer: BufferId, kind: ListKind) -> bool {
    let behavior = kind
        .behavior()
        .and_then(|name| ned_core::list::named_behavior(ed, name));
    let named = behavior.is_some();
    if let Some(b) = ed.buffers.get_mut(buffer) {
        b.items.behavior = behavior;
    }
    named
}

fn activate(cx: &mut Cx<'_>, buffer: BufferId, kind: ListKind) {
    let ed = cx.editor();
    let results = behave(ed, buffer, kind);
    let mode = ned_core::mode::named(ed, kind.mode()).or_else(|| ned_core::mode::named(ed, "list"));
    if let Some(mode) = mode
        && let Err(err) = ned_core::mode::activate::set_major(cx, buffer, mode)
    {
        tracing::warn!(target: "ned_complete", "an export cannot enter its list mode: {err}");
    }
    // Help rows share the location buffer's alignment even without `FILE:LINE:` prefixes.
    if results && let Some(b) = cx.editor().buffers.get_mut(buffer) {
        ned_core::list::align::enable(b, ned_core::list::align::RowShape::Lines);
    }
}

pub const EXPORT_KIND: &str = "export";

/// Bound the work of each append even when the stream merges batches.
const FILL_LINES: usize = 1024;

/// Item ranges are relative to the batch start.
#[derive(Default)]
struct Lines {
    text: String,
    items: Vec<(Range<usize>, Item)>,
}

impl Merge for Lines {
    fn merge(&mut self, later: Self) {
        let shift = self.text.len();
        self.text.push_str(&later.text);
        self.items.extend(
            later
                .items
                .into_iter()
                .map(|(range, item)| (range.start + shift..range.end + shift, item)),
        );
    }

    fn weight(&self) -> usize {
        self.items.len()
    }
}

fn reset_list(cx: &mut Cx<'_>, buffer: BufferId, kind: ListKind, header: &str) -> Result<(), CmdError> {
    let ed = cx.editor();
    ed.flush(buffer);
    let len = ed
        .buffers
        .get(buffer)
        .map(|b| b.text().len())
        .ok_or_else(|| CmdError::user("The list is gone"))?;
    cx.edit_with(buffer, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
        .and_then(|mut tx| tx.replace(0..len, header))
        .map_err(|err| CmdError::user(err.to_string()))?;
    let ed = cx.editor();
    ed.flush(buffer);
    if let Some(b) = ed.buffers.get_mut(buffer) {
        let derived = b.derived();
        derived.items.clear();
        derived.items.set_locus(kind != ListKind::Buffers);
        align::reset(b);
    }
    Ok(())
}

fn fill(
    cx: &mut Cx<'_>,
    buffer: BufferId,
    kind: ListKind,
    heading: &Heading<'_>,
    candidates: Vec<Candidate>,
    done: Option<oneshot::Sender<()>>,
) -> Result<(), CmdError> {
    // Synchronous buffer lists also need a generation for the next refresh.
    let generation = CancelToken::detached();
    cx.editor()
        .buffers
        .get_mut(buffer)
        .ok_or(CmdError::Cancelled)?
        .ext
        .insert(CancelOnDrop(generation.clone()));

    if kind == ListKind::Buffers {
        fill_buffers(cx, buffer, heading, &candidates)?;
        if let Some(done) = done {
            let _ = done.send(());
        }
        return Ok(());
    }

    // Stopping the stream for a list edit must leave the next refresh usable.
    let cancel = generation.child();
    let header = heading.line(candidates.len());
    reset_list(cx, buffer, kind, &header)?;
    let ed = cx.editor();
    if kind == ListKind::Help || candidates.iter().any(|c| c.icon.is_some()) {
        table::show(ed, buffer);
    } else {
        table::hide(ed, buffer);
    }
    let doc = ed.reg.faces.id(DOC_FACE);
    let core = cx.services().core.clone();
    let limits = BatchLimits {
        in_flight: 2,
        max_weight: FILL_LINES,
    };
    let (sink, apply) = BatchApply::new(&core, "complete.export", limits, park_lines);
    cx.attach_stream(FillStream {
        inner: apply,
        cancel: cancel.clone(),
        buffer,
        first: true,
        done,
    });
    let job = cx.services().cpu.run(Prio::Interactive, cancel, move |cancel| {
        list_lines(kind, &candidates, doc, |lines| {
            !cancel.is_cancelled() && sink.push_blocking(lines).is_ok()
        });
    });
    cx.spawn(TaskScope::Detached, "complete.export-lines", move |_| {
        Box::pin(async move {
            // The job closes the stream by dropping its sink, whatever happened to it.
            let _ = job.await;
        })
    });
    Ok(())
}

/// A restored buffer can appear both directly and through its placeholder. Include it once.
fn fill_buffers(
    cx: &mut Cx<'_>,
    buffer: BufferId,
    heading: &Heading<'_>,
    candidates: &[Candidate],
) -> Result<(), CmdError> {
    let ed = cx.editor();
    let grouped = table::grouped(ed, buffer);
    let mut listed = HashSet::new();
    let mut rows: Vec<Row> = candidates
        .iter()
        .filter_map(|candidate| {
            let Some(Target::Buffer(id)) = candidate.target else {
                return None;
            };
            let id = live(ed, id)
                .filter(|&id| ed.buffers.get(id).is_some_and(|b| !failed_placeholder(b)))
                .filter(|&id| listed.insert(id))?;
            let mut row = Row::of(ed, id, BufferId::default())?;
            if candidate.dir.is_some() {
                row.detail.clone_from(&candidate.dir);
            }
            Some(row)
        })
        .collect();
    if grouped {
        rows.sort_by_key(|row| Group::ALL.iter().position(|&g| g == row.group));
    }
    let header = heading.line(rows.len());
    let (text, items) = buffers::render(&rows, grouped);
    let len = ed
        .buffers
        .get(buffer)
        .map(|b| b.text().len())
        .ok_or_else(|| CmdError::user("The list is gone"))?;
    cx.edit_with(buffer, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
        .and_then(|mut tx| tx.replace(0..len, &format!("{header}{text}")))
        .map_err(|err| CmdError::user(err.to_string()))?;
    let ed = cx.editor();
    ed.flush(buffer);
    if let Some(b) = ed.buffers.get_mut(buffer) {
        let shift = header.len();
        b.ext.insert(buffers::Export { header, rows });
        let derived = b.derived();
        derived.items.set_locus(false);
        derived.items.replace_all(
            items
                .into_iter()
                .map(|(range, item)| (range.start + shift..range.end + shift, item))
                .collect(),
        );
    }
    table::show(ed, buffer);
    Ok(())
}

fn list_lines(
    kind: ListKind,
    candidates: &[Candidate],
    doc: Option<FaceId>,
    mut send: impl FnMut(Lines) -> bool,
) {
    let mut lines = Lines::default();
    let mut group: Option<&str> = None;
    for candidate in candidates {
        if let Some(title) = candidate.group.as_deref()
            && group != Some(title)
        {
            lines.text.push_str(title);
            lines.text.push('\n');
            group = Some(title);
        }
        let start = lines.text.len();
        if candidate.text.contains('\n') {
            lines.text.push_str(&candidate.text.replace('\n', " "));
        } else {
            lines.text.push_str(&candidate.text);
        }
        let mut item = Item::new(kind.item());
        if let Some(target) = &candidate.target {
            item = item.with_target(target.clone());
        }
        let title = 0..lines.text.len() - start;
        if kind == ListKind::Help {
            item = item.with_payload(Arc::new(help_row(title, candidate, doc)));
        } else if let Some(icon) = candidate.icon {
            item = item.with_payload(Arc::new(table_row(icon, title, candidate)));
        }
        lines.items.push((start..lines.text.len(), item));
        lines.text.push('\n');
        if lines.items.len() == FILL_LINES && !send(std::mem::take(&mut lines)) {
            return;
        }
    }
    if !lines.text.is_empty() {
        send(lines);
    }
}

fn table_row(icon: Icon, title: Range<usize>, candidate: &Candidate) -> TableRow {
    TableRow {
        icon: Some(icon),
        title,
        detail: candidate.annotation.clone(),
        columns: candidate.place.clone(),
        ..TableRow::default()
    }
}

fn help_row(title: Range<usize>, candidate: &Candidate, doc: Option<FaceId>) -> TableRow {
    let fields = candidate.fields.as_deref().unwrap_or_default();
    let (keys, rest): (Vec<Field>, Vec<Field>) = fields.iter().cloned().partition(Field::is_key);
    let detail = match doc_text(candidate) {
        Some(docs) => Some(Arc::from(docs)),
        None if fields.is_empty() => candidate.annotation.clone(),
        None => Some(Arc::from(annotation::text(&rest))),
    };
    let key = keys.iter().map(|k| &*k.text).collect::<Vec<_>>().join("  ");
    TableRow {
        title,
        detail: detail.filter(|d| !d.is_empty()),
        doc_face: doc,
        columns: (!key.is_empty()).then(|| Arc::from(key)),
        ..TableRow::default()
    }
}

/// Only the stream step knows the destination buffer. Park one batch until then.
#[derive(Default)]
struct Parked(Option<Lines>);

fn park_lines(cx: &mut Cx<'_>, lines: &mut Lines) -> Progress {
    cx.editor().ext.get_or_default::<Parked>().0 = Some(std::mem::take(lines));
    Progress::Done
}

struct FillStream {
    inner: BatchApply<Lines>,
    cancel: CancelToken,
    buffer: BufferId,
    first: bool,
    done: Option<oneshot::Sender<()>>,
}

impl FillStream {
    fn append(&mut self, cx: &mut Cx<'_>, lines: Lines) {
        let ed = cx.editor();
        ed.flush(self.buffer);
        let Some(end) = ed.buffers.get(self.buffer).map(|b| b.text().len()) else {
            return;
        };
        let written = cx
            .edit_with(self.buffer, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
            .and_then(|mut tx| tx.replace(end..end, &lines.text));
        if let Err(err) = written {
            tracing::warn!(target: "ned_complete", "an export cannot write its list: {err}");
            return;
        }
        let ed = cx.editor();
        ed.flush(self.buffer);
        let first = lines.items.first().map_or(end, |(range, _)| end + range.start);
        if let Some(b) = ed.buffers.get_mut(self.buffer) {
            let shifted = lines
                .items
                .into_iter()
                .map(|(range, item)| (end + range.start..end + range.end, item))
                .collect();
            b.derived().items.extend(shifted);
            align::widen_rows(b, end..end + lines.text.len());
        }
        if std::mem::take(&mut self.first) {
            // A group heading before the first item has no target.
            let buffer = self.buffer;
            for view in ed.views.values_mut().filter(|v| v.buffer == buffer) {
                let primary = view.sels.primary_index();
                view.sels.set(primary, Selection::at(first));
            }
        }
    }
}

impl StreamStep for FillStream {
    fn id(&self) -> u64 {
        self.inner.id()
    }

    fn origin(&self) -> &'static str {
        "complete.export"
    }

    fn step(&mut self, cx: &mut Cx<'_>) -> Progress {
        // Editing fixes the set of fields. Later rows would be outside that set.
        if is_editing(cx.editor(), self.buffer) {
            self.cancel.cancel();
        }
        if self.cancel.is_cancelled() {
            return Progress::Done;
        }

        let progress = self.inner.step(cx);
        if let Some(lines) = cx.editor().ext.get_mut::<Parked>().and_then(|p| p.0.take()) {
            self.append(cx, lines);
        }
        if self.inner.is_finished()
            && let Some(done) = self.done.take()
        {
            // A newer refresh may have dropped the receiver.
            let _ = done.send(());
        }
        progress
    }

    fn is_idle(&self) -> bool {
        self.inner.is_idle()
    }

    /// Wait for `step` to notify the refresh before reporting completion.
    fn is_finished(&self) -> bool {
        self.cancel.is_cancelled() || (self.inner.is_finished() && self.done.is_none())
    }
}

#[derive(Clone)]
struct Rerun {
    source: Arc<str>,
    input: Arc<str>,
    dir: PathBuf,
    place: Option<SearchPlace>,
    dirs: Vec<PathBuf>,
    search: Search,
    kind: ListKind,
    category: Category,
}

/// Refresh must keep the session's narrowing even when the picker rebuilds the source.
#[derive(Clone)]
struct Own {
    source: Rc<dyn Source>,
    context: Option<PickerContext>,
    narrow: Option<char>,
    commands: Option<ned_core::command::CommandContext>,
}

#[derive(Clone)]
enum Search {
    /// Fall back to the saved source if the picker cannot rebuild it.
    Picker(Arc<str>, Option<Own>),
    /// Some sources depend on data supplied by the command, such as a help index.
    Own(Own),
}

impl Rerun {
    fn source_again(&self, cx: &mut Cx<'_>) -> Result<Own, CmdError> {
        match &self.search {
            Search::Picker(picker, Some(own)) => {
                let mut own = own.clone();
                if let Some(context) = &mut own.context
                    && let Some(buffer) = live(cx.editor(), context.buffer)
                {
                    context.buffer = buffer;
                    cx.editor().flush(buffer);
                    if let Ok(source) = session::picker_source_in(cx, picker, context, &self.dirs) {
                        own.source = source;
                    }
                }
                Ok(own)
            }
            Search::Picker(picker, None) => {
                let source = session::picker_source(cx, picker, &self.dir, &self.dirs)?;
                Ok(Own {
                    source,
                    context: None,
                    narrow: None,
                    commands: None,
                })
            }
            Search::Own(own) => Ok(own.clone()),
        }
    }
}

struct CancelOnDrop(CancelToken);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

impl BufferProvider for Rerun {
    fn refresh(
        &self,
        cx: AsyncCx,
        buf: BufferId,
        _why: Refresh,
    ) -> LocalBoxFuture<'static, Result<(), CmdError>> {
        let rerun = self.clone();
        Box::pin(async move {
            let cancel = CancelOnDrop(CancelToken::detached());
            let (source, finished, failure, previous) = cx.update(|cx| {
                let previous = cx
                    .editor()
                    .buffers
                    .get(buf)
                    .and_then(|b| b.ext.get::<CancelOnDrop>())
                    .map(|guard| guard.0.clone())
                    .ok_or(CmdError::Cancelled)?;
                let source = rerun.source_again(cx)?;
                let (sink, finished) = collect::start(cx, "complete.rerun", false);
                let (input, dir) = (&rerun.input, &rerun.dir);
                let failure = session::run_source(
                    cx,
                    &source.source,
                    input,
                    dir,
                    source.narrow,
                    sink,
                    cancel.0.clone(),
                )?;
                Ok::<_, CmdError>((source, finished, failure, previous))
            })??;
            let rows = finished.await.map_err(|_| CmdError::Cancelled)?;
            if let Some(why) = failure.get() {
                return Err(CmdError::user(why.clone()));
            }
            let mut candidates = whole(&*source.source, rows);
            if let Some(here) = &source.commands {
                cx.read(|r| crate::pickers::mx::filter(r.editor(), here, &mut candidates))?;
            }
            let (filled, whole) = oneshot::channel();
            let shown = input::shown(&rerun.input);
            let heading = Heading {
                source: &rerun.source,
                input: &shown,
                place: rerun
                    .place
                    .as_ref()
                    .map_or(Place::Dir(&rerun.dir), SearchPlace::as_place),
                category: &rerun.category,
            };
            cx.update(|cx| {
                previous.check()?;
                if is_editing(cx.editor(), buf) {
                    return Err(CmdError::user("Finish editing the results before refreshing"));
                }
                fill(cx, buf, rerun.kind, &heading, candidates, Some(filled))
            })??;
            // Killing the list also ends the wait.
            let _ = whole.await;
            drop(cancel);
            Ok(())
        })
    }

    fn describe(&self) -> Cow<'static, str> {
        Cow::Owned(format!(
            "the {} search, input {}",
            self.source,
            input::shown(&self.input)
        ))
    }
}

/// Wait for the complete selection, including any remaining path matches.
fn export_command(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (prompt, id, revision, mut answer) = core.update(|cx| {
            let prompt = session::prompt_of(cx.editor(), &inv).ok_or_else(no_session)?;
            let id = session::of_prompt(cx.editor(), prompt).ok_or_else(no_session)?;
            with_session(cx, id, |cx, s| {
                s.follow_input(cx);
                (prompt, id, s.input_revision(), s.when_settled(cx))
            })
            .ok_or_else(no_session)
        })??;
        let settled = match answer.try_recv() {
            Ok(result) => result?,
            Err(_) => {
                let activity = ned_core::redisplay::modeline::RunningActivity::begin(
                    &core,
                    "prompt.export",
                    "Waiting for results".to_owned(),
                )?;
                activity
                    .wait(&inv, answer)
                    .await?
                    .map_err(|_| CmdError::Cancelled)??
            }
        };
        inv.cancel.check()?;
        core.update(|cx| {
            if with_session(cx, id, |cx, s| s.export_current(cx, revision)) != Some(true) {
                return Err(CmdError::Cancelled);
            }
            export_rows(cx, prompt, settled).map(drop)
        })?
    })
}

/// A file prompt's entries have targets. A source that lists file names as text can omit them.
fn candidate_files(candidates: &[Candidate], dir: &Path, file_prompt: bool) -> Vec<PathBuf> {
    candidates
        .iter()
        .filter_map(|c| match &c.target {
            Some(Target::Location {
                file: FileRef::Path(path),
                ..
            }) => Some(normalize(&dir.join(path))),
            None if !file_prompt && !c.text.ends_with('/') => Some(normalize(&dir.join(c.completion_text()))),
            _ => None,
        })
        .collect()
}

fn index_files_command(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (prompt, id, revision, dir, file_prompt, answer) = core.update(|cx| {
            let prompt = session::prompt_of(cx.editor(), &inv).ok_or_else(no_session)?;
            let id = session::of_prompt(cx.editor(), prompt).ok_or_else(no_session)?;
            with_session(cx, id, |cx, s| {
                if !matches!(s.category(), Category::File) {
                    return Err(CmdError::user("The candidates are not files"));
                }
                s.follow_input(cx);
                Ok((
                    prompt,
                    id,
                    s.input_revision(),
                    s.dir().to_path_buf(),
                    s.is_file_prompt(),
                    s.when_settled(cx),
                ))
            })
            .ok_or_else(no_session)?
        })??;
        core.update(|cx| {
            cx.editor()
                .message("Indexing files… \\[keyboard.quit_dwim] stops indexing")
        })?;
        let _activity = ned_core::redisplay::modeline::running(&core, "index.files", "Index")?;
        let settled = ned_core::command::args::cancellable(&inv.cancel, answer)
            .await?
            .map_err(|_| CmdError::user("The file selection changed"))??;
        if settled.cut {
            return Err(CmdError::user("The file listing is incomplete"));
        }
        let files = match settled.rows {
            Matching::Candidates(rows) => candidate_files(&rows, &dir, file_prompt),
            Matching::Files(files) => {
                let root = dir.clone();
                core.services()
                    .cpu
                    .run(Prio::Interactive, inv.cancel.clone(), move |cancel| {
                        files.paths(cancel, |path| normalize(&root.join(path)))
                    })
                    .await??
            }
        };
        if files.is_empty() {
            return Err(CmdError::user("No files to index"));
        }
        inv.cancel.check()?;
        let command = core.update(|cx| {
            let current = with_session(cx, id, |cx, s| {
                s.follow_input(cx);
                s.input_revision()
            });
            if current != Some(revision) {
                return Err(CmdError::user("The file selection changed"));
            }
            cx.editor()
                .reg
                .commands
                .id("index.files")
                .ok_or_else(|| CmdError::user("index.files is not available"))
        })??;
        let text = |s: &Path| Value::Str(Arc::from(ned_platform::path::shown(s).as_ref()));
        let table: BTreeMap<Arc<str>, Value> = [
            ("paths", Value::List(files.iter().map(|f| text(f)).collect())),
            ("dir", text(&dir)),
        ]
        .into_iter()
        .map(|(key, value)| (Arc::from(key), value))
        .collect();
        let args = Args(smallvec![ArgValue::Value(Value::Map(Rc::new(table)))]);
        run_nested(&core, &inv, command, InvokeOrigin::Lua, Some(args)).await?;
        core.update(|cx| {
            if let Some(buffer) = cx.editor().prompts.get(prompt).map(|p| p.buffer) {
                cx.editor().kill_buffer(buffer);
            }
        })?;
        Ok(())
    })
}

fn picking(key: &KeyCtx<'_>) -> bool {
    let ed = key.editor();
    key.view()
        .and_then(|view| ned_core::prompt::buffer::of_view(ed, view))
        .is_some_and(|prompt| session::of_prompt(ed, prompt).is_some())
}

fn picking_files(key: &KeyCtx<'_>) -> bool {
    let ed = key.editor();
    key.view()
        .and_then(|view| ned_core::prompt::buffer::of_view(ed, view))
        .and_then(|prompt| session::session_for_prompt(ed, prompt))
        .is_some_and(|s| matches!(s.category(), Category::File))
}

const PICKING: &str = "prompt.picking";
const PICKING_FILES: &str = "prompt.picking_files";

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.command(CommandDef::at(
        StaticPlace::States(&[PICKING]),
        "prompt.export",
        "Open the current picker results in a separate buffer.",
        Handler::Async(export_command),
    ))?;
    reg.command(CommandDef::at(
        StaticPlace::States(&[PICKING_FILES]),
        "prompt.index_files",
        "Use the files in the current picker results for the project's symbol index.",
        Handler::Async(index_files_command),
    ))?;
    map::define_predicate(reg, PICKING, Predicate::Key(picking))?;
    map::define_predicate(reg, PICKING_FILES, Predicate::Key(picking_files))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indexing_a_directory_row_never_uses_its_label_as_a_file() {
        let dir = Path::new("root");
        let rows = [
            Candidate::new("widget.rs/").with_target(Target::Dir(dir.join("sub/widget.rs"))),
            Candidate::new("ssh:"),
        ];
        assert!(candidate_files(&rows, dir, true).is_empty());
    }

    #[test]
    fn a_failed_refresh_preserves_the_last_good_rows() {
        struct Broken;
        impl Source for Broken {
            fn name(&self) -> &str {
                "broken"
            }
            fn category(&self) -> Category {
                Category::Location
            }
            fn start(
                &self,
                cx: &mut Cx<'_>,
                req: crate::source::SourceRequest,
                sink: crate::source::CandidateSink,
            ) -> CmdResult {
                let partial = crate::source::CandidateBatch(vec![Candidate::new("partial")]);
                assert!(sink.try_push(partial).is_ok());
                req.failed(&cx.services().core, "listing failed".into());
                sink.close();
                Ok(())
            }
        }
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        let list = h.update(|cx| {
            default_export(
                cx,
                Export {
                    source: "broken".into(),
                    prompt: "Find: ".into(),
                    input: "x".into(),
                    dir: PathBuf::from("/project"),
                    place: None,
                    category: Category::Location,
                    recipe: None,
                    candidates: vec![Candidate::new("previous")],
                },
                Some(Own {
                    source: Rc::new(Broken),
                    context: None,
                    narrow: None,
                    commands: None,
                }),
            )
            .expect("export")
        });
        let previous = h.buffer("results: x");
        assert!(previous.contains("previous"));
        let answer = h.run("test.refresh", move |core| async move {
            ned_core::list::provider::refresh(&core, list, Refresh::User).await
        });
        assert!(matches!(answer, Some(Err(_))), "{answer:?}");
        assert_eq!(h.buffer("results: x"), previous);
    }
}
