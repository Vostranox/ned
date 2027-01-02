// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Sources stream candidates into a bounded sink. The session sends their text to the
//! matcher and keeps the remaining data by item id.

pub mod builtin;
pub(crate) mod collect;
pub(crate) mod feed;
pub mod fixed;
pub mod inproc;
pub(crate) mod joined;
pub(crate) mod modes;
pub mod multi;
pub(crate) mod partial;
pub mod process;
pub(crate) mod relay;

use std::borrow::Cow;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use ned_base::{BatchSink, CancelToken, FaceId, Merge, TryPushError};
use ned_core::list::index::Target;
use ned_core::prompt::annotation::{self, Field};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::{Progress, TaskScope};
use ned_core::{CmdError, Cx};
use ned_display::Icon;
use ned_search::walk::IgnoreMode;
use smallvec::SmallVec;

/// The category determines default previews, exports and annotations.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Category {
    Text,
    /// Files (relative to the session's directory unless absolute).
    File,
    Directory,
    Buffer,
    Command,
    Location,
    KillRing,
    Bookmark,
    Repository,
    Custom(Arc<str>),
}

/// Keep candidates `Send` so process and CPU workers can build rows off the core.
#[derive(Clone)]
pub struct Candidate {
    /// The source's display bucket in store order. Rows without a reserved place use `u32::MAX`.
    pub bucket: u32,
    /// Publishing the same key again updates the row in place.
    pub key: Option<Arc<str>>,
    pub text: Arc<str>,
    /// Bytes at the start of `text` that are searchable but left out of completions, e.g. Git status.
    pub prefix_len: u8,
    /// The location typed when this candidate was accepted.
    pub location: Option<ned_base::FileLocation>,
    pub annotation: Option<Arc<str>>,
    /// Layouts position fields separately. `annotation` holds their combined text for matching.
    pub fields: Option<Arc<[Field]>>,
    /// The matcher tries the directory with the name only if the name alone fails.
    /// These matches rank lower. Completion omits the directory.
    pub dir: Option<Arc<str>>,
    /// A display title in place of the matched and returned text, for example a pin's label.
    pub title: Option<Arc<str>>,
    /// Treat this row as a path even in a mixed source.
    pub path: bool,
    /// The source matched only the full path. Name matches rank first.
    pub by_path: bool,
    pub menu: Option<&'static str>,
    pub group: Option<Arc<str>>,
    /// Preview, export and navigation share this target.
    pub target: Option<Target>,
    /// Native grep shares the searched file's disk baseline across its rows for editable exports.
    pub grep_stat: Option<Arc<ned_platform::fs::Stat>>,
    /// The outline that supplied a symbol's position, for checking the jump on acceptance.
    pub symbol: Option<crate::pickers::symbols::SymbolPick>,
    pub narrow: Option<char>,
    /// An alias ranks behind original names when neither has history.
    pub alias: bool,
    /// Show the name dimmed, even when it matches the entire query.
    pub dimmed: bool,
    /// Source matches in byte ranges of `text`, shown alongside local filter matches.
    pub highlights: SmallVec<[Range<u32>; 2]>,
    /// Byte ranges in `text` painted beneath match highlights.
    pub styles: SmallVec<[(Range<u32>, FaceId); 2]>,
    pub icon: Option<Icon>,
    pub icon_face: Option<FaceId>,
    /// The place an exported list's table shows at the right edge (a pin's file and line).
    pub place: Option<Arc<str>>,
    /// Display only. Marks are excluded from matching and completion.
    pub marks: SmallVec<[(Cow<'static, str>, FaceId); 2]>,
}

impl Candidate {
    pub fn new(text: impl Into<Arc<str>>) -> Candidate {
        Candidate {
            bucket: u32::MAX,
            key: None,
            text: text.into(),
            prefix_len: 0,
            location: None,
            annotation: None,
            fields: None,
            dir: None,
            title: None,
            path: false,
            by_path: false,
            menu: None,
            group: None,
            target: None,
            grep_stat: None,
            symbol: None,
            narrow: None,
            alias: false,
            dimmed: false,
            highlights: SmallVec::new(),
            styles: SmallVec::new(),
            icon: None,
            icon_face: None,
            place: None,
            marks: SmallVec::new(),
        }
    }

    pub fn completion_text(&self) -> &str {
        self.text
            .get(usize::from(self.prefix_len)..)
            .unwrap_or(&self.text)
    }

    #[must_use]
    pub fn with_key(mut self, key: impl Into<Arc<str>>) -> Candidate {
        self.key = Some(key.into());
        self
    }

    #[must_use]
    pub fn with_marks(mut self, marks: SmallVec<[(Cow<'static, str>, FaceId); 2]>) -> Candidate {
        self.marks = marks;
        self
    }

    #[must_use]
    pub fn as_alias(mut self) -> Candidate {
        self.alias = true;
        self
    }

    #[must_use]
    pub fn with_annotation(mut self, annotation: impl Into<Arc<str>>) -> Candidate {
        self.annotation = Some(annotation.into());
        self
    }

    #[must_use]
    pub fn with_fields(mut self, fields: Arc<[Field]>) -> Candidate {
        let text = annotation::text(&fields);
        self.annotation = (!text.is_empty()).then(|| Arc::from(text));
        self.fields = self.annotation.is_some().then_some(fields);
        self
    }

    #[must_use]
    pub fn with_dir(mut self, dir: impl Into<Arc<str>>) -> Candidate {
        self.dir = Some(dir.into());
        self
    }

    #[must_use]
    pub fn with_title(mut self, title: impl Into<Arc<str>>) -> Candidate {
        self.title = Some(title.into());
        self
    }

    #[must_use]
    pub fn as_path(mut self) -> Candidate {
        self.path = true;
        self
    }

    #[must_use]
    pub fn matched_by_path(mut self) -> Candidate {
        self.by_path = true;
        self
    }

    #[must_use]
    pub fn with_group(mut self, group: impl Into<Arc<str>>) -> Candidate {
        self.group = Some(group.into());
        self
    }

    #[must_use]
    pub fn with_target(mut self, target: Target) -> Candidate {
        self.target = Some(target);
        self
    }

    #[must_use]
    pub fn with_icon(mut self, icon: Icon) -> Candidate {
        self.icon = Some(icon);
        self
    }

    #[must_use]
    pub fn with_styles(mut self, styles: SmallVec<[(Range<u32>, FaceId); 2]>) -> Candidate {
        self.styles = styles;
        self
    }

    #[must_use]
    pub fn with_icon_face(mut self, face: FaceId) -> Candidate {
        self.icon_face = Some(face);
        self
    }

    #[must_use]
    pub fn with_place(mut self, place: impl Into<Arc<str>>) -> Candidate {
        self.place = Some(place.into());
        self
    }

    #[must_use]
    pub fn with_highlights(mut self, highlights: SmallVec<[Range<u32>; 2]>) -> Candidate {
        self.highlights = highlights;
        self
    }
}

#[derive(Clone, Default)]
pub struct CandidateBatch(pub Vec<Candidate>);

impl CandidateBatch {
    pub(crate) fn append_to(
        self,
        rows: &mut Vec<Candidate>,
        keys: &mut rustc_hash::FxHashMap<Arc<str>, usize>,
    ) {
        for candidate in self.0 {
            if let Some(key) = &candidate.key {
                let slot = *keys.entry(key.clone()).or_insert(rows.len());
                if slot < rows.len() {
                    rows[slot] = candidate;
                    continue;
                }
            }
            rows.push(candidate);
        }
    }
}

impl Merge for CandidateBatch {
    fn merge(&mut self, later: Self) {
        self.0.extend(later.0);
    }

    fn weight(&self) -> usize {
        self.0.len()
    }
}

pub type CandidateSink = BatchSink<CandidateBatch>;

#[derive(Clone)]
pub struct SourceRequest {
    /// Filters and exports need every match, even if typing normally shows a first page.
    pub(crate) all_files: bool,
    /// A detached consumer reads any failure after the candidate stream closes.
    pub(crate) failure: Option<Arc<std::sync::OnceLock<String>>>,
    pub(crate) pending_files: Option<feed::PendingFiles>,
    pub picker: Option<ned_base::PickerId>,
    /// The query without options or the local filter for async sources, the typed directory
    /// for file prompts, and empty otherwise.
    pub input: Arc<str>,
    /// Tool arguments from the first ` -` up to `--`.
    pub options: Arc<[Arc<str>]>,
    pub dir: PathBuf,
    /// `dir` comes first. A multi-directory pivot passes its paths when building the picker.
    pub paths: Arc<[PathBuf]>,
    pub ignore: IgnoreMode,
    /// Cancelled when the session ends or the asynchronous input changes.
    pub cancel: CancelToken,
}

impl SourceRequest {
    /// Record failures before closing the stream so exports can read them without a live session.
    pub fn failed(&self, core: &ned_core::runtime::CoreSender, message: String) {
        if let Some(failure) = &self.failure {
            let _ = failure.set(message);
        } else {
            crate::session::report(core, &self.cancel, crate::session::SearchReport::Failed(message));
        }
    }

    pub fn search_paths(&self) -> &[PathBuf] {
        if self.paths.is_empty() {
            std::slice::from_ref(&self.dir)
        } else {
            &self.paths
        }
    }
}

pub struct StreamingSource<F> {
    name: &'static str,
    reading: &'static str,
    category: Category,
    produce: F,
}

impl<F> StreamingSource<F> {
    pub fn new(name: &'static str, reading: &'static str, category: Category, produce: F) -> Self {
        Self {
            name,
            reading,
            category,
            produce,
        }
    }
}

impl<F, Fut> Source for StreamingSource<F>
where
    F: Fn(SourceRequest, CandidateSink, ned_core::AsyncCx) -> Fut + Clone + 'static,
    Fut: std::future::Future<Output = ()> + 'static,
{
    fn name(&self) -> &str {
        self.name
    }
    fn reading(&self) -> Option<&'static str> {
        Some(self.reading)
    }
    fn category(&self) -> Category {
        self.category.clone()
    }
    fn start(&self, cx: &mut Cx<'_>, req: SourceRequest, sink: CandidateSink) -> Result<(), CmdError> {
        let produce = self.produce.clone();
        cx.spawn(TaskScope::Detached, self.name, move |core| {
            Box::pin(async move {
                let cancel = req.cancel.clone();
                let _ = ned_core::command::args::cancellable(&cancel, produce(req, sink, core)).await;
            })
        });
        Ok(())
    }
}

pub trait Source {
    fn name(&self) -> &str;

    fn category(&self) -> Category;

    /// Originals for mapping the current run's exported locations through later edits.
    fn searched_buffers(&self) -> Option<ned_core::list::line_targets::Searched> {
        None
    }

    /// Number of choices in a fixed menu, known before the source starts.
    fn choice_count(&self) -> Option<usize> {
        None
    }

    /// Where the value ends when searchable text includes a description.
    fn description_delimiter(&self) -> Option<char> {
        None
    }

    /// The value used for exact matches, insertion and submission.
    fn completion<'a>(&self, candidate: &'a Candidate) -> &'a str {
        let text = candidate.completion_text();
        self.description_delimiter()
            .and_then(|delimiter| text.split_once(delimiter))
            .map_or(text, |(value, _)| value)
    }

    /// Whether `picker.resume` can find the same row by key after its label changes.
    fn has_stable_keys(&self) -> bool {
        false
    }

    /// The end of any prefix to preserve while completing the last field.
    fn field_start(&self, _input: &str) -> usize {
        0
    }

    /// Whether the first result answers an untouched prompt even before inline rows are revealed.
    fn first_is_default(&self) -> bool {
        false
    }

    /// Page sections keep their titles even when `prompt.group_titles` is off or only one is visible.
    fn titles_sections(&self) -> bool {
        false
    }

    fn footer(&self, _ed: &ned_core::Editor, _current: Option<&Candidate>) -> Vec<Arc<str>> {
        Vec::new()
    }

    /// If the narrowing key is a space, typing it on empty input selects this source.
    fn narrow_key(&self) -> Option<char> {
        None
    }

    fn narrowing(&self) -> Vec<(char, Arc<str>)> {
        self.narrow_key()
            .map(|key| vec![(key, Arc::from(self.name()))])
            .unwrap_or_default()
    }

    /// The work this source can still be doing after it offers its first usable rows.
    fn reading(&self) -> Option<&'static str> {
        None
    }

    /// A query change can restart an async source. Local filter changes reuse the run.
    fn is_async(&self) -> bool {
        self.literal_query()
    }

    /// Whether later batches can add names that change the best file match.
    fn streams_rows(&self) -> bool {
        false
    }

    /// Accept the query verbatim, including empty input, without splitting off tool options.
    fn literal_query(&self) -> bool {
        false
    }

    /// Cached searches can use `Duration::ZERO` to restart on every query edit.
    fn debounce(&self) -> Duration {
        crate::session::ASYNC_DEBOUNCE
    }

    /// Allow options alone to bypass the minimum pattern length, as with `fd -e rs`.
    fn runs_on_options(&self, options: &[Arc<str>]) -> bool {
        let _ = options;
        false
    }

    /// Files discovered by a directory walk still in progress, including before the first query.
    fn listing_files(&self) -> Option<usize> {
        None
    }

    /// Expand a `… more` row on the next run and return the first new row to select.
    /// `None` accepts the candidate normally.
    fn more(&self, candidate: &Candidate) -> Option<Arc<str>> {
        let _ = candidate;
        None
    }

    /// Exclude `… more` rows from the candidate count.
    fn is_more(&self, candidate: &Candidate) -> bool {
        let _ = candidate;
        false
    }

    /// Export these rows in place of the `… more` row.
    fn more_rows(&self, candidate: &Candidate) -> Option<Vec<Candidate>> {
        let _ = candidate;
        None
    }

    /// Called on the core. Move work beyond a few hundred microseconds to the CPU pool or a job.
    /// Close the sink when production ends.
    fn start(&self, cx: &mut Cx<'_>, req: SourceRequest, sink: CandidateSink) -> Result<(), CmdError>;
}

/// If the sink is full, wait in a task to avoid blocking the core.
pub fn deliver(cx: &mut Cx<'_>, sink: CandidateSink, batch: CandidateBatch) {
    match sink.try_push(batch) {
        Ok(()) | Err(TryPushError::Closed(_)) => sink.close(),
        Err(TryPushError::Full(batch)) => {
            cx.spawn(TaskScope::Detached, "complete.deliver", move |_| {
                Box::pin(async move {
                    let _ = sink.push(batch).await;
                    sink.close();
                })
            });
        }
    }
}

/// The applier cannot capture its session. Each stream step takes its one batch
/// from `Editor::ext` immediately after the applier runs.
#[derive(Default)]
struct Handover(Option<CandidateBatch>);

pub(crate) fn hand_over(cx: &mut Cx<'_>, batch: &mut CandidateBatch) -> Progress {
    cx.editor().ext.get_or_default::<Handover>().0 = Some(std::mem::take(batch));
    Progress::Done
}

pub(crate) fn take_handed(cx: &mut Cx<'_>) -> Option<CandidateBatch> {
    cx.editor().ext.get_mut::<Handover>()?.0.take()
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
