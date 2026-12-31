// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Streaming commit logs and reflogs. A visible log switches tips on the first batch.
//! A returning log keeps its old rows until the replacement is complete.

use std::ffi::OsString;
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::pin::pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};

use futures_util::future::{Either, select};
use ned_base::clock::Clock;
use ned_base::{BatchLimits, BufferId, CancelToken, FaceId, Generation, InvocationId, Pos, Prio, ViewId};
use ned_core::command::{Args, StaticPlace, cancellable};
use ned_core::compare::model::{self, Model, Side};
use ned_core::face::{ColorRef, FaceSpec};
use ned_core::files::encoding::FileForm;
use ned_core::keymap::map::{Predicate, define_predicate};
use ned_core::list::index::Visit;
use ned_core::menu;
use ned_core::mode::ModeDef;
use ned_core::option::{OptType, opt};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::TaskScope;
use ned_core::section::{SectionSpec, SectionState, SectionWriter, section_at};
use ned_core::value::Value;
use ned_core::{AsyncCx, CmdError, CmdResult, CommandDef, Cx, Editor, Handler, Invocation};
use ned_git::cli::Invocation as GitInvocation;
use ned_git::ops::{DiffQuery, LogQuery};
use ned_git::parse::diff::{FileDiff, FileStatus};
use ned_git::parse::log::{GraphRow, LogBatch, LogEntry};
use ned_git::parse::quoted_path::RepoPath;
use ned_git::repo::ReadQuery;
use ned_git::{RepoHandle, RepoSnapshot, Scopes};
use ned_text::{Selection, Text};
use parking_lot::{Mutex, RwLock};
use rustc_hash::FxHashMap;
use tokio::sync::{oneshot, watch};

pub(crate) use ned_git::cli::display::{cells, clip};

use crate::AsyncRun;
use crate::SyncRun;
use crate::branch::branch_rev;
use crate::commit;
use crate::diff_buffer::{self, Read, Reads, follow, generation_of};
use crate::log_look;
use crate::revision;
use crate::sections::{self, GIT_MODE, GitView, SectionData, What, mode_def};
use crate::status::{self, Sections};

pub const LOG_MODE: &str = "git-log";

pub const FILE_LOG_MODE: &str = "git-log-file";

pub const REFLOG_MODE: &str = "git-reflog";

pub const LOG_SELECT_MODE: &str = "git-log-select";

pub const LOG_MENU: &str = "git.log_menu";

pub const LOG_REFRESH_MENU: &str = "git.log_refresh";

pub(crate) const DOUBLE_LIMIT: &str = "git.log_double_limit";

pub const LIMIT: u32 = 1024;

pub(crate) const DEFAULT_COUNT: &str = "--max-count=1024";

/// The log menu's default arguments from `commit.lua`, for logs opened before the menu is defined.
pub(crate) const DEFAULT_ARGS: &[&str] = &[DEFAULT_COUNT, "--follow"];

pub const REFLOG_LIMIT: u32 = 256;

const SHORT_LIMIT: u32 = 256;

pub(crate) const SUBJECT_WIDTH: usize = 56;

pub(crate) const AUTHOR_WIDTH: usize = 18;

ned_core::option_enum! {
    /// Date formats offered by `git.margin_cycle_style`.
    #[derive(Hash)]
    pub enum DateStyle {
        /// Local date and time in year-month-day and 24-hour clock format.
        Absolute = "absolute",
        /// The age, `3 days`.
        Age = "age",
        /// The age abbreviated, `3d`.
        AgeAbbreviated = "age_abbreviated",
    }
}

ned_core::declare_options! {
    /// Maximum width of the commit graph in cells. A greater-than sign marks lanes beyond this column.
    pub LOG_GRAPH_MAX_WIDTH: u32 = "git.log_graph_max_width", default 20, scopes GLOBAL,
        type OptType::Int { min: 1, max: 1024 }, apply log_look::width_changed;
    /// How the margin shows commit and stash dates. Use `absolute` for the date and time
    /// (`2026-10-20 08:59`), `age` for the time since then (`3 days`) or `age_abbreviated`
    /// for a short age (`3d`). Use `git.margin_cycle_style` to change one buffer.
    pub LOG_DATE: DateStyle = "git.log_date", default DateStyle::Absolute, scopes GLOBAL,
        example DateStyle::Age, apply date_changed;
}

impl DateStyle {
    fn next(self) -> DateStyle {
        match self {
            DateStyle::Absolute => DateStyle::Age,
            DateStyle::Age => DateStyle::AgeAbbreviated,
            DateStyle::AgeAbbreviated => DateStyle::Absolute,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Margin {
    pub shown: bool,
    pub style: DateStyle,
    /// Whether it shows the author.
    pub details: bool,
    /// Shortstat counts replace both author and date.
    pub shortstat: bool,
}

impl Default for Margin {
    fn default() -> Margin {
        Margin {
            shown: true,
            style: DateStyle::Absolute,
            details: true,
            shortstat: false,
        }
    }
}

impl Margin {
    fn new(ed: &Editor, shown: bool) -> Self {
        Self {
            shown,
            style: opt(ed, LOG_DATE, BufferId::default(), ViewId::default()),
            ..Self::default()
        }
    }

    fn write_author_date(
        &self,
        w: &mut SectionWriter,
        faces: &MarginFaces,
        author: &str,
        time: i64,
        now: i64,
    ) {
        if self.details {
            w.insert(&author_column(author), Some(faces.author));
            w.insert(" ", None);
        }
        let when = match self.style {
            DateStyle::Absolute => date(time),
            DateStyle::Age => age(time, now, false),
            DateStyle::AgeAbbreviated => age(time, now, true),
        };
        w.insert(&when, Some(faces.date));
    }
}

/// Status and stash views need no margin settings until the first margin command or menu.
#[derive(Default)]
pub(crate) struct ListMargin {
    display: OnceLock<(Mutex<Margin>, MarginFaces)>,
}

impl ListMargin {
    pub(crate) fn settings(&self, ed: &Editor) -> Option<&Mutex<Margin>> {
        let faces = ed.ext.get::<MarginFaces>()?;
        let (settings, _) = self
            .display
            .get_or_init(|| (Mutex::new(Margin::new(ed, false)), *faces));
        Some(settings)
    }

    pub(crate) fn rows(&self) -> Option<AuthorDate<'_>> {
        let (settings, faces) = self.display.get()?;
        let margin = *settings.lock();
        margin.shown.then(|| AuthorDate {
            margin,
            faces,
            now: now(),
        })
    }
}

#[derive(Clone, Copy)]
pub(crate) struct AuthorDate<'a> {
    margin: Margin,
    faces: &'a MarginFaces,
    now: i64,
}

impl AuthorDate<'_> {
    pub(crate) fn write(&self, w: &mut SectionWriter, used: usize, author: &str, time: i64) {
        // Align stash selectors and commit hashes without cutting off a long subject.
        let width = status::LABEL_WIDTH + SUBJECT_WIDTH;
        w.insert(&" ".repeat(width.saturating_sub(used) + 1), None);
        self.margin
            .write_author_date(w, self.faces, author, time, self.now);
    }
}

/// Largest unit first, durations in seconds.
const AGE_UNITS: [(char, &str, &str, i64); 7] = [
    ('Y', "year", "years", 31_556_952),
    ('M', "month", "months", 2_629_746),
    ('w', "week", "weeks", 604_800),
    ('d', "day", "days", 86_400),
    ('h', "hour", "hours", 3_600),
    ('m', "minute", "minutes", 60),
    ('s', "second", "seconds", 1),
];

pub fn age(secs: i64, now: i64, abbreviated: bool) -> String {
    let elapsed = now.abs_diff(secs) as f64;
    let (abbrev, one, many, unit) = AGE_UNITS
        .iter()
        .copied()
        .find(|&(.., unit)| elapsed >= unit as f64)
        .unwrap_or(('s', "second", "seconds", 1));
    let count = (elapsed / unit as f64).round_ties_even() as i64;
    match (abbreviated, count) {
        (true, _) => format!("{count}{abbrev}"),
        (false, 1) => format!("1 {one}"),
        (false, _) => format!("{count} {many}"),
    }
}

fn now() -> i64 {
    seconds(std::time::SystemTime::now())
}

fn seconds(time: std::time::SystemTime) -> i64 {
    time.duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

pub(crate) fn wall(clock: &dyn Clock) -> i64 {
    seconds(clock.wall())
}

/// Keep the object name separate from the reflog position, which can move.
pub const REFLOG_FORMAT: &str = "--format=%h%x00%H%x00%gd%x00%gs%x00";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogSpec {
    pub revs: Vec<String>,
    pub args: Vec<String>,
    pub files: Vec<RepoPath>,
    /// A file log returns to its original path when the menu filter is cleared.
    base_files: Vec<RepoPath>,
    pub limit: u32,
    pub reflog: bool,
    /// The full ref for the current branch. The title keeps its short name.
    branch: Option<String>,
    /// Range and commit whose line numbers it uses. The title keeps the branch name.
    trace: Option<(OsString, String)>,
}

impl LogSpec {
    pub fn new(revs: Vec<String>, args: Vec<String>, files: Vec<RepoPath>) -> LogSpec {
        let (flags, filter) = menu::spec::split_files(&args);
        let (limit, args) = limit_of(flags.to_vec(), LIMIT);
        let base_files = files;
        let files = if filter.is_empty() || !base_files.is_empty() {
            base_files.clone()
        } else {
            filter.iter().map(|s| RepoPath::from_label(s)).collect()
        };
        LogSpec {
            revs,
            args,
            files,
            base_files,
            limit,
            reflog: false,
            branch: None,
            trace: None,
        }
    }

    pub fn reflog(rev: &str) -> LogSpec {
        LogSpec {
            revs: vec![rev.to_owned()],
            args: Vec::new(),
            files: Vec::new(),
            base_files: Vec::new(),
            limit: REFLOG_LIMIT,
            reflog: true,
            branch: None,
            trace: None,
        }
    }

    fn query(&self) -> LogQuery {
        LogQuery::new(self.argv(self.limit))
    }

    // Git interprets non-numeric and negative counts itself. Don't shadow one with a page size.
    fn has_raw_count(&self) -> bool {
        self.args.iter().any(|a| count_arg(a).is_some())
    }

    fn argv(&self, count: u32) -> Vec<OsString> {
        let mut argv: Vec<OsString> = Vec::new();
        if !self.has_raw_count() {
            argv.push(format!("-n{count}").into());
        }
        argv.extend(self.git_args().into_iter().map(OsString::from));
        if let Some((range, oid)) = &self.trace {
            argv.extend([range.clone(), oid.into()]);
        } else if let Some(branch) = &self.branch {
            argv.push(branch.into());
            argv.extend(self.revs.iter().skip(1).map(OsString::from));
        } else {
            argv.extend(self.revs.iter().map(OsString::from));
        }
        argv.push("--".into());
        argv.extend(self.files.iter().map(RepoPath::to_os_string));
        argv
    }

    /// Git always decorates. The buffer decides whether to show refs.
    /// The graph needs colour to distinguish lanes.
    /// Saved arguments can include `--color` before the menu is defined.
    /// Git accepts `--follow` only for a single file.
    pub fn git_args(&self) -> Vec<String> {
        // Both the file summary and the hunks come from the same parsed patch.
        // Git's own --stat would add an extra NUL field between them.
        let mut args: Vec<String> = self
            .args
            .iter()
            .filter(|arg| match arg.as_str() {
                "--decorate" | "--graph" | "--color" | "--stat" => false,
                "--follow" => self.files.len() == 1,
                _ => true,
            })
            .cloned()
            .collect();
        if self.has("--stat") && !self.has("--patch") {
            args.push("--patch".to_owned());
        }
        if self.graph() {
            args.push("--graph".to_owned());
        }
        // Colouring the graph also inserts ANSI escapes into patch lines.
        if !self.has("--no-color") {
            if self.show_patch() || self.has("--stat") {
                args.push("--no-color".to_owned());
            } else if self.graph() {
                args.push("--color=always".to_owned());
            }
        }
        args
    }

    fn has(&self, flag: &str) -> bool {
        self.args.iter().any(|a| a == flag)
    }

    fn show_patch(&self) -> bool {
        self.trace.is_some() || self.has("--patch") || self.args.iter().any(|a| a.starts_with("-L"))
    }

    pub fn graph(&self) -> bool {
        self.has("--graph")
    }

    pub fn decorate(&self) -> bool {
        self.has("--decorate")
    }

    pub fn menu_args(&self) -> Vec<Arc<str>> {
        let count = (!self.has_raw_count()).then(|| format!("--max-count={}", self.limit));
        let mut args: Vec<_> = count
            .into_iter()
            .chain(self.args.iter().cloned())
            .map(Arc::from)
            .collect();
        if self.files != self.base_files {
            args.push(Arc::from("--"));
            args.extend(self.files.iter().map(|p| Arc::from(p.label().as_ref())));
        }
        args
    }

    pub fn refreshed(&self, refresh: &[Arc<str>]) -> LogSpec {
        let set_by_refresh = |a: &str| {
            matches!(
                a,
                "--graph"
                    | "--follow"
                    | "--decorate"
                    | "--first-parent"
                    | "--simplify-by-decoration"
                    | "--no-merges"
                    | "--merges"
                    | "--topo-order"
                    | "--author-date-order"
                    | "--date-order"
                    | "--reverse"
                    | "--no-color"
                    | "--patch"
                    | "--stat"
                    | "--regexp-ignore-case"
                    | "--invert-grep"
                    | "--sparse"
                    | "--dense"
                    | "--ancestry-path"
                    | "--full-history"
                    | "--simplify-merges"
            ) || count_arg(a).is_some()
                || [
                    "--author=",
                    "--since=",
                    "--until=",
                    "--grep=",
                    "--graph-lane-limit=",
                    "-G",
                    "-S",
                    "-L",
                ]
                .iter()
                .any(|prefix| a.starts_with(prefix))
        };
        let (flags, filter) = menu::spec::split_files(refresh);
        let files = if filter.is_empty() {
            self.base_files.clone()
        } else {
            filter.iter().map(|s| RepoPath::from_label(s)).collect()
        };
        let given: Vec<String> = flags.iter().map(ToString::to_string).collect();
        let (limit, given) = limit_of(given, if self.reflog { REFLOG_LIMIT } else { LIMIT });
        let mut args: Vec<String> = self.args.iter().filter(|a| !set_by_refresh(a)).cloned().collect();
        args.extend(given);
        LogSpec {
            args,
            files,
            limit,
            ..self.clone()
        }
    }

    fn title(&self) -> String {
        let revs = self.revs.join(" ");
        let what = if self.reflog { "Reflog for" } else { "Commits in" };
        match self.files.as_slice() {
            [] => format!("{what} {revs}"),
            files => format!(
                "{what} {revs} touching {}",
                files.iter().map(RepoPath::label).collect::<Vec<_>>().join(" ")
            ),
        }
    }
}

fn count_arg(arg: &str) -> Option<&str> {
    arg.strip_prefix("--max-count=")
        .or_else(|| arg.strip_prefix("-n"))
}

fn limit_of(args: Vec<String>, mut limit: u32) -> (u32, Vec<String>) {
    let rest = args
        .into_iter()
        .filter(|arg| {
            let count = count_arg(arg);
            match count.and_then(|n| n.parse().ok()) {
                Some(n) => {
                    limit = n;
                    false
                }
                None => true,
            }
        })
        .collect();
    (limit, rest)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReflogEntry {
    pub short: String,
    pub oid: String,
    pub selector: String,
    pub action: String,
    pub message: String,
}

pub fn parse_reflog(out: &str) -> Vec<ReflogEntry> {
    let fields: Vec<&str> = out.split('\0').collect();
    fields
        .chunks(4)
        .filter(|record| record.len() == 4)
        .map(|record| {
            let subject = record[3];
            let (action, message) = subject.split_once(": ").unwrap_or((subject, ""));
            ReflogEntry {
                short: record[0].trim_start_matches('\n').to_owned(),
                oid: record[1].to_owned(),
                selector: record[2].to_owned(),
                action: action.to_owned(),
                message: message.to_owned(),
            }
        })
        .collect()
}

#[derive(Debug, Default)]
enum Lines {
    #[default]
    None,
    Commits(Commits),
    Reflog(Vec<ReflogEntry>),
}

/// Commits by short hash for the look, and by full hash for visits that follow renames.
#[derive(Debug, Default)]
pub(crate) struct Commits {
    pub(crate) widths: crate::graph::Widths,
    pub(crate) max_graph_after: usize,
    list: Vec<LogEntry>,
    at: FxHashMap<String, usize>,
}

impl Commits {
    fn extend(&mut self, entries: Vec<LogEntry>) {
        self.at.reserve(entries.len());
        for entry in entries {
            self.widths.include(&entry);
            self.max_graph_after = self.max_graph_after.max(entry.graph_after.len());
            self.at.insert(entry.short.clone(), self.list.len());
            if entry.file.is_some() {
                self.at.insert(entry.oid.clone(), self.list.len());
            }
            self.list.push(entry);
        }
    }

    pub(crate) fn get(&self, hash: &str) -> Option<&LogEntry> {
        self.list.get(*self.at.get(hash)?)
    }
}

pub(crate) struct LogRead {
    spec: LogSpec,
    generation: Generation,
    lines: RwLock<Lines>,
    done: AtomicBool,
    more: AtomicBool,
    error: Mutex<Option<Arc<str>>>,
    /// Ticks with each batch and at the end.
    progress: watch::Sender<u64>,
    /// Stops git when the read is dropped.
    cancel: CancelToken,
}

impl Drop for LogRead {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl LogRead {
    fn new(spec: LogSpec, generation: Generation) -> Arc<LogRead> {
        Arc::new(LogRead {
            spec,
            generation,
            lines: RwLock::default(),
            done: AtomicBool::new(false),
            more: AtomicBool::new(false),
            error: Mutex::new(None),
            progress: watch::Sender::new(0),
            cancel: CancelToken::detached(),
        })
    }

    fn extends(&self, older: &LogRead) -> bool {
        self.spec.limit > older.spec.limit && self.spec.args == older.spec.args && self.same_history(older)
    }

    fn same_history(&self, older: &LogRead) -> bool {
        self.spec.revs == older.spec.revs
            && self.spec.branch == older.spec.branch
            && self.spec.trace == older.spec.trace
            && self.spec.files == older.spec.files
            && self.spec.reflog == older.spec.reflog
    }

    fn has_prefix(&self, shown: &LogRead) -> bool {
        match (&*self.lines.read(), &*shown.lines.read()) {
            (Lines::None, _) => false,
            (_, Lines::None) => true,
            (Lines::Commits(new), Lines::Commits(old)) => {
                new.list.len() >= old.list.len()
                    && new.list.iter().zip(&old.list).all(|(a, b)| a.oid == b.oid)
            }
            (Lines::Reflog(new), Lines::Reflog(old)) => {
                new.len() >= old.len() && new.iter().zip(old).all(|(a, b)| a.oid == b.oid)
            }
            _ => false,
        }
    }

    fn ready_to_show(&self, shown: Option<&LogRead>) -> bool {
        if self.complete() {
            return shown.is_none() || self.error.lock().is_none();
        }
        if let Some(old) = shown
            && self.extends(old)
        {
            return self.has_prefix(old);
        }
        *self.progress.borrow() > 0
    }

    fn end(&self, error: Option<String>) {
        *self.error.lock() = error.map(Arc::from);
        self.done.store(true, Ordering::Release);
        self.progress.send_modify(|n| *n += 1);
    }
}

/// Searching for one more match can walk the whole repository. Finish the requested
/// page first, then count just the record separators without retaining the read.
fn check_more(repo: RepoHandle, read: &Arc<LogRead>, ticks: watch::Sender<u64>) {
    let count = match &*read.lines.read() {
        Lines::None => 0,
        Lines::Commits(commits) => commits.list.len(),
        Lines::Reflog(moves) => moves.len(),
    };
    if count == 0 || count != read.spec.limit as usize {
        return;
    }
    let command = if read.spec.reflog { "reflog" } else { "log" };
    let mut args = vec![OsString::from(command)];
    if read.spec.reflog {
        args.push("show".into());
    } else {
        args.push("--use-mailmap".into());
    }
    args.extend(["--format=%x00", "--no-patch"].map(OsString::from));
    let mut page = read.spec.argv(read.spec.limit.saturating_add(1));
    if let Some(at) = page
        .iter()
        .take_while(|a| *a != "--")
        .position(|a| a == "--patch")
    {
        page.remove(at);
    }
    args.extend(page);
    let cancel = read.cancel.clone();
    let weak = Arc::downgrade(read);
    tokio::spawn(async move {
        let out = repo.run(GitInvocation::read(args), cancel).await;
        if let Ok(bytes) = out.and_then(|out| out.complete_stdout(command))
            && bytes.iter().filter(|&&b| b == 0).count() > count
            && let Some(read) = weak.upgrade()
        {
            read.more.store(true, Ordering::Release);
            ticks.send_modify(|n| *n += 1);
        }
    });
}

fn start(repo: &RepoHandle, read: &Arc<LogRead>, ticks: watch::Sender<u64>) {
    let weak = Arc::downgrade(read);
    let repo = repo.clone();
    if read.spec.reflog {
        let argv: Vec<OsString> = ["reflog", "show", REFLOG_FORMAT]
            .into_iter()
            .map(OsString::from)
            .chain(read.spec.argv(read.spec.limit))
            .collect();
        let cancel = read.cancel.clone();
        tokio::spawn(async move {
            let out = repo.run(GitInvocation::read(argv), cancel).await;
            let Some(read) = weak.upgrade() else {
                return;
            };
            match out.and_then(|out| out.checked("reflog")) {
                Ok(out) => {
                    let entries = parse_reflog(&String::from_utf8_lossy(&out.stdout));
                    *read.lines.write() = Lines::Reflog(entries);
                    read.end(None);
                    check_more(repo, &read, ticks);
                }
                Err(err) => read.end(Some(err.to_string())),
            }
        });
        return;
    }
    let (sink, mut batches) = ned_base::batch_reader::<LogBatch>(BatchLimits::ITEMS);
    let handle = repo.stream(read.spec.query(), sink, read.cancel.clone());
    tokio::spawn(async move {
        while let Some(batch) = batches.recv().await {
            let Some(read) = weak.upgrade() else {
                return;
            };
            {
                let mut lines = read.lines.write();
                match &mut *lines {
                    Lines::Commits(commits) => commits.extend(batch.0),
                    other => {
                        let mut commits = Commits::default();
                        commits.extend(batch.0);
                        *other = Lines::Commits(commits);
                    }
                }
            }
            read.progress.send_modify(|n| *n += 1);
        }
        let ended = handle.finished().await;
        if let Some(read) = weak.upgrade() {
            let ok = ended.is_ok();
            read.end(ended.err().map(|e| e.to_string()));
            if ok {
                check_more(repo, &read, ticks);
            }
        }
    });
}

#[derive(Default)]
struct LogReads {
    shown: Option<Arc<LogRead>>,
    loading: Option<Arc<LogRead>>,
    returning: bool,
}

pub(crate) struct LogState {
    spec: Mutex<LogSpec>,
    margin: Mutex<Margin>,
    reads: Mutex<LogReads>,
    /// Ticks when a newer read starts, so the follower watches it.
    ticks: watch::Sender<u64>,
    builds: AtomicU64,
    rt: tokio::runtime::Handle,
}

impl LogState {
    fn read(&self, repo: &RepoHandle, snapshot: &RepoSnapshot) -> Arc<LogRead> {
        let spec = self.spec.lock().clone();
        let generation = generation_of(snapshot, Scopes::HEAD | Scopes::REFS);
        let mut reads = self.reads.lock();
        let newest = reads.loading.as_ref().or(reads.shown.as_ref());
        let same = newest.is_some_and(|r| r.spec == spec);
        if !same || newest.is_some_and(|r| r.generation < generation) {
            let read = LogRead::new(spec, generation);
            let _guard = self.rt.enter();
            start(repo, &read, self.ticks.clone());
            if !same && reads.shown.as_ref().is_some_and(|old| !read.same_history(old)) {
                reads.shown = None;
            }
            reads.loading = Some(read);
            self.ticks.send_modify(|n| *n += 1);
        }
        if reads
            .loading
            .as_ref()
            .is_some_and(|r| (!reads.returning || r.complete()) && r.ready_to_show(reads.shown.as_deref()))
        {
            reads.shown = reads.loading.take();
        }
        let shown = reads.shown.clone().or_else(|| reads.loading.clone());
        shown.unwrap_or_else(|| LogRead::new(self.spec.lock().clone(), generation))
    }

    fn current(&self) -> Option<Arc<LogRead>> {
        let reads = self.reads.lock();
        reads.shown.clone().or_else(|| reads.loading.clone())
    }

    /// Reads one snapshot of the streamed entries while laying out a line and its graph neighbours.
    pub(crate) fn with_commits<R>(&self, f: impl FnOnce(&Commits, &LogSpec) -> R) -> Option<R> {
        let read = self.current()?;
        let lines = read.lines.read_recursive();
        match &*lines {
            Lines::Commits(commits) => Some(f(commits, &read.spec)),
            _ => None,
        }
    }

    /// The inputs to the visible lines' decoration cache.
    pub(crate) fn epoch(&self, graph_cap: usize) -> u64 {
        let read = self.current();
        let builds = self.builds.load(Ordering::Acquire);
        let mut h = rustc_hash::FxHasher::default();
        (read.as_ref().map(Arc::as_ptr), builds, graph_cap, self.margin()).hash(&mut h);
        h.finish()
    }

    pub(crate) fn margin(&self) -> Margin {
        *self.margin.lock()
    }

    /// Full hashes from the newest read, even before it replaces the displayed log.
    pub(crate) fn commits(&self) -> Vec<String> {
        // A shortstat toggle can also change the query. Wait for its rows before counting.
        self.loading()
            .filter(|(read, _)| read.spec == *self.spec.lock())
            .map(|(read, _)| read.commits())
            .unwrap_or_default()
    }
}

impl Reads for LogState {
    type Read = LogRead;

    fn ticks(&self) -> watch::Receiver<u64> {
        self.ticks.subscribe()
    }

    fn loading(&self) -> Option<(Arc<LogRead>, bool)> {
        let reads = self.reads.lock();
        let newest = reads.loading.clone().or_else(|| reads.shown.clone())?;
        Some((
            newest,
            reads.returning && reads.loading.is_some() && reads.shown.is_some(),
        ))
    }
}

impl LogRead {
    fn commits(&self) -> Vec<String> {
        match &*self.lines.read_recursive() {
            Lines::Commits(commits) => commits.list.iter().map(|e| e.oid.clone()).collect(),
            _ => Vec::new(),
        }
    }
}

impl Read for LogRead {
    type Tick = u64;

    fn changes(&self) -> watch::Receiver<u64> {
        self.progress.subscribe()
    }

    fn complete(&self) -> bool {
        self.done.load(Ordering::Acquire)
    }
}

struct LogBuffer(Arc<LogState>);
struct LogName(String);

struct LogView {
    sections: Sections,
    more_hint: Mutex<String>,
    margin: MarginFaces,
    mode: &'static str,
    state: Arc<LogState>,
    shortstats: Arc<crate::extras::Shortstats>,
}

impl LogView {
    fn heading(&self, w: &mut SectionWriter, read: &LogRead) {
        // Omit the heading so point starts on the newest commit.
        if self.mode != LOG_SELECT_MODE {
            w.line(&read.spec.title(), Some(self.sections.faces().heading));
            w.line("", None);
        }
    }
}

impl GitView for LogView {
    fn margin(&self, _ed: &Editor) -> Option<&Mutex<Margin>> {
        (self.mode != REFLOG_MODE).then_some(&self.state.margin)
    }

    fn prepare(&self, ed: &Editor, buffer: BufferId) {
        self.state.reads.lock().returning = sections::ui_buffer(ed, buffer).is_some_and(|m| m.returning);
        let key = ned_core::keymap::describe::KeyNames::new(ed, buffer).key(DOUBLE_LIMIT);
        *self.more_hint.lock() = format!("Type {key} to show more history");
    }

    fn mode(&self) -> &str {
        self.mode
    }

    fn cancel_open(&self, ed: &mut Editor, b: BufferId) {
        let shown = document(ed, b).map(|doc| Arc::clone(&doc.read));
        if let Some(old) = &shown {
            let mut spec = self.state.spec.lock();
            if *spec != old.spec {
                menu::engine::discard_drafts(ed, b);
                *spec = old.spec.clone();
            }
        }
        *self.state.reads.lock() = LogReads {
            shown,
            ..LogReads::default()
        };
        self.state.ticks.send_modify(|t| *t += 1);
        if let Some(buffer) = ed.buffers.get_mut(b) {
            buffer.ext.remove::<Showing>();
            buffer.ext.remove::<LogName>();
        }
    }

    fn rendered(&self, cx: &mut Cx<'_>, b: BufferId) {
        let ed = cx.editor();
        let more = document(ed, b).and_then(|doc| doc.more.clone());
        let ns = ned_core::decor::namespace(ed, "git-log-more");
        let Some(buffer) = ed.buffers.get_mut(b) else {
            return;
        };
        let buttons = more.into_iter().map(log_look::more_button).collect();
        buffer.derived().decor.replace(ns, None, buttons);
        let name = buffer.ext.remove::<LogName>();
        crate::extras::BufferLock::refresh(ed, b, name.map(|n| n.0));
        if self.mode == LOG_SELECT_MODE {
            showing(cx, b);
        } else {
            preselect(cx.editor(), b);
        }
    }

    fn scopes(&self) -> Scopes {
        Scopes::HEAD | Scopes::REFS
    }

    fn query_error(&self) -> Option<Arc<str>> {
        let (read, _) = self.state.loading()?;
        read.error.lock().clone()
    }

    fn awaiting_replacement(&self) -> bool {
        let reads = self.state.reads.lock();
        reads.shown.is_some() && reads.loading.as_ref().is_some_and(|r| r.error.lock().is_none())
    }

    fn readiness(&self, repo: &RepoHandle, snapshot: &RepoSnapshot) -> sections::Readiness {
        sections::Readiness::when(self.state.read(repo, snapshot).ready_to_show(None))
    }

    fn build(
        &self,
        repo: &RepoHandle,
        snapshot: &Arc<RepoSnapshot>,
        w: &mut SectionWriter,
    ) -> Result<(), CmdError> {
        let s = &self.sections;
        s.error(w, snapshot);
        let read = self.state.read(repo, snapshot);
        self.state.builds.fetch_add(1, Ordering::AcqRel);
        // Check first so a late final batch can't make a partial render look complete.
        let whole = read.done.load(Ordering::Acquire) && self.state.reads.lock().loading.is_none();
        self.heading(w, &read);
        let faces = &self.margin;
        let line = CommitLine {
            margin: *self.state.margin.lock(),
            decorate: read.spec.decorate(),
            graph: read.spec.graph(),
            patch: read.spec.show_patch(),
            stat: read.spec.has("--stat"),
            now: now(),
        };
        match &*read.lines.read() {
            Lines::None => {}
            Lines::Commits(commits) => {
                for entry in &commits.list {
                    commit_line(w, s, faces, snapshot, entry, line, &self.shortstats);
                }
            }
            Lines::Reflog(moves) => {
                for entry in moves {
                    reflog_line(w, s, faces, snapshot, entry);
                }
            }
        }
        let error = self
            .state
            .reads
            .lock()
            .loading
            .as_ref()
            .and_then(|r| r.error.lock().clone())
            .or_else(|| read.error.lock().clone());
        let mut more = None;
        if let Some(error) = &error {
            w.line(&format!("git failed: {error}"), Some(s.faces().error));
        } else if whole && read.more.load(Ordering::Acquire) {
            let hint = self.more_hint.lock();
            more = Some(w.pos()..w.pos() + hint.len());
            w.line(&hint, Some(s.faces().dimmed));
        }
        w.data(Arc::new(LogDocument {
            read: Arc::clone(&read),
            snapshot: Arc::clone(snapshot),
            oldest_first: read.spec.args.iter().any(|a| a == "--reverse"),
            complete: whole || error.is_some(),
            more,
        }));
        Ok(())
    }
}

#[derive(Clone, Copy, Debug)]
struct CommitLine {
    margin: Margin,
    decorate: bool,
    graph: bool,
    patch: bool,
    stat: bool,
    now: i64,
}

pub(crate) fn subject_and_pad(subject: &str, used: usize, width: usize) -> (String, usize) {
    let room = width.saturating_sub(used);
    if room == 0 {
        return (String::new(), (width + 1).saturating_sub(used));
    }
    let subject = clip(subject, room);
    let pad = room - cells(&subject) + 1;
    (subject, pad)
}

pub(crate) fn refs_width<'a>(names: impl IntoIterator<Item = &'a str>) -> usize {
    names.into_iter().map(|name| cells(name) + 1).sum()
}

fn commit_line(
    w: &mut SectionWriter,
    s: &Sections,
    faces: &MarginFaces,
    snapshot: &Arc<RepoSnapshot>,
    entry: &LogEntry,
    line: CommitLine,
    shortstats: &crate::extras::Shortstats,
) {
    let rev: Arc<str> = Arc::from(entry.oid.as_str());
    let spec = SectionSpec::new("commit", &entry.oid).item(SectionData::item(snapshot, What::Commit(rev)));
    // Keep intervening graph rows in the heading so they don't form a foldable body.
    let end_heading = |w: &mut SectionWriter| {
        for row in entry.graph_after.iter().filter(|_| line.graph) {
            w.line("", None);
            w.insert(&" ".repeat(entry.short.len() + 1), None);
            write_graph(w, row, faces);
        }
        w.heading("", None);
    };
    w.section_with(spec, |w| {
        w.insert(&entry.short, Some(s.faces().hash));
        w.insert(" ", None);
        let mut width = 0;
        if line.graph {
            write_graph(w, &entry.graph, faces);
            width += entry.graph.text.len();
        }
        if line.decorate {
            let labels = status::decorations(entry, s.faces());
            for &(name, face) in &labels {
                w.insert(name, Some(face));
                w.insert(" ", None);
            }
            width += refs_width(labels.iter().map(|&(name, _)| name));
        }
        let margin = line.margin;
        if !margin.shown {
            status::write_subject(w, &entry.subject, s.faces());
            end_heading(w);
            write_patch(w, s, entry, line);
            return;
        }
        let (subject, pad) = subject_and_pad(&entry.subject, width, SUBJECT_WIDTH);
        status::write_subject(w, &subject, s.faces());
        w.insert(&" ".repeat(pad), None);
        if margin.shortstat {
            write_shortstat(w, shortstats.get(&entry.oid), faces);
            end_heading(w);
            write_patch(w, s, entry, line);
            return;
        }
        margin.write_author_date(w, faces, &entry.author, entry.time, line.now);
        end_heading(w);
        write_patch(w, s, entry, line);
    });
}

fn write_graph(w: &mut SectionWriter, row: &GraphRow, faces: &MarginFaces) {
    let text = row.text.as_str();
    let mut start = 0;
    while start < text.len() {
        let color = row.colors.get(start).copied().unwrap_or(0);
        let end = (start..text.len())
            .find(|&i| row.colors.get(i).copied().unwrap_or(0) != color)
            .unwrap_or(text.len());
        let face = if color == 0 {
            faces.graph
        } else {
            faces.lane(color)
        };
        w.insert(&text[start..end], Some(face));
        start = end;
    }
}

fn write_patch(w: &mut SectionWriter, s: &Sections, entry: &LogEntry, line: CommitLine) {
    if entry.patch.is_empty() {
        return;
    }
    let diff = Arc::new(ned_git::parse::diff::parse(&entry.patch));
    if line.stat {
        diff_buffer::write_log_stats(w, s, &diff);
    }
    if line.patch {
        diff_buffer::write_diff(w, s.faces(), s.hunk_map(), &diff, true);
    }
}

fn reflog_line(
    w: &mut SectionWriter,
    s: &Sections,
    faces: &MarginFaces,
    snapshot: &Arc<RepoSnapshot>,
    entry: &ReflogEntry,
) {
    let rev: Arc<str> = Arc::from(entry.oid.as_str());
    let spec = SectionSpec::new("commit", &entry.oid).item(SectionData::item(snapshot, What::Commit(rev)));
    let selector = entry.selector.trim_end_matches('}');
    let index = selector.rsplit_once("@{").map_or(selector, |(_, n)| n);
    w.section_with(spec, |w| {
        w.insert(&entry.short, Some(s.faces().hash));
        w.insert(&format!(" {index:<2} "), None);
        w.insert(
            &format!("{:<16}", entry.action),
            Some(faces.action(&entry.action)),
        );
        w.insert(" ", None);
        w.heading(&entry.message, None);
    });
}

pub(crate) fn author_column(author: &str) -> String {
    let name = clip(author, AUTHOR_WIDTH);
    let pad = AUTHOR_WIDTH.saturating_sub(cells(&name));
    format!("{name}{}", " ".repeat(pad))
}

pub fn date(secs: i64) -> String {
    let zone = ned_platform::time::local().unwrap_or(&ned_platform::time::UTC);
    let local = secs + i64::from(zone.offset_at(secs));
    let (y, m, d) = ned_platform::time::civil_from_days(local.div_euclid(86_400));
    let minutes = local.rem_euclid(86_400) / 60;
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02}", minutes / 60, minutes % 60)
}

pub fn open_log(
    cx: &mut Cx<'_>,
    repo: &RepoHandle,
    mode: &'static str,
    name: &str,
    spec: LogSpec,
) -> Result<BufferId, CmdError> {
    let existing = sections::find_view(cx.editor(), repo, mode);
    let state = match existing.and_then(|b| state_of(cx.editor(), b)) {
        Some(state) => state,
        None => Arc::new(LogState {
            spec: Mutex::new(spec.clone()),
            margin: Mutex::new(Margin::new(cx.editor(), true)),
            reads: Mutex::default(),
            ticks: watch::Sender::new(0),
            builds: AtomicU64::new(0),
            rt: cx.services().rt.clone(),
        }),
    };
    let changed = {
        let mut current = state.spec.lock();
        let changed = *current != spec;
        *current = spec;
        changed
    };
    let margin = cx
        .editor()
        .ext
        .get::<MarginFaces>()
        .copied()
        .ok_or_else(|| CmdError::user("git is not set up"))?;
    let view = LogView {
        sections: Sections::new(cx.editor(), repo)?,
        more_hint: Mutex::default(),
        margin,
        mode,
        state: Arc::clone(&state),
        shortstats: crate::extras::shortstats_of(cx.editor(), repo),
    };
    // Start Git before the first render so it can show the first batch.
    state.read(repo, &repo.snapshot());
    let b = sections::view_buffer(cx, repo, name, Arc::new(view))?;
    let ed = cx.editor();
    if existing.is_none() {
        if let Some(buffer) = ed.buffers.get_mut(b) {
            buffer.ext.insert(LogBuffer(Arc::clone(&state)));
            buffer.ext.insert(Preselect::Newest);
        }
        log_look::attach(cx, b, &state);
        follow(cx, b, &state, "git-log-follow");
        follow_shortstats(cx, b, &state);
    } else {
        let rename = ed.buffers.get(b).is_some_and(|buffer| &**buffer.name() != name);
        if let Some(buffer) = ed.buffers.get_mut(b) {
            buffer.ext.remove::<LogName>();
            if rename {
                buffer.ext.insert(LogName(name.to_owned()));
            }
        }
        if changed {
            menu::engine::discard_drafts(ed, b);
        }
        if changed || rename {
            sections::request_render(ed, b);
        }
    }
    if mode != LOG_SELECT_MODE {
        sections::show_read(cx, b, Visit::Here)?;
    }
    Ok(b)
}

fn write_shortstat(w: &mut SectionWriter, stat: Option<crate::extras::Shortstat>, faces: &MarginFaces) {
    let Some(stat) = stat else {
        w.insert(&" ".repeat(crate::extras::SHORTSTAT_WIDTH), None);
        return;
    };
    let [add, del, files] = stat.parts();
    let mut padded = |text: &str, width: usize, face: Option<FaceId>| {
        w.insert(&" ".repeat(width.saturating_sub(text.len())), None);
        w.insert(text, face);
    };
    padded(&add, 5, Some(faces.diffstat_added));
    padded("", 1, None);
    padded(&del, 5, Some(faces.diffstat_removed));
    padded(&files, 4, None);
}

/// Weak references let a superseded read stop while the follower waits.
/// Fetch counts even when the shortstat margin is hidden.
fn follow_shortstats(cx: &mut Cx<'_>, b: BufferId, state: &Arc<LogState>) {
    let mut ticks = state.ticks.subscribe();
    let state = Arc::downgrade(state);
    cx.spawn(TaskScope::Detached, "git-log-shortstats", move |core| {
        Box::pin(async move {
            loop {
                ticks.borrow_and_update();
                let read = state
                    .upgrade()
                    .and_then(|s| s.loading())
                    .map(|(read, _)| Arc::downgrade(&read));
                if let Some(read) = read
                    && !completed(&read, &mut ticks).await
                {
                    continue;
                }
                if state.upgrade().is_some_and(|s| s.margin().shortstat) {
                    // A failed read leaves the counts blank; the next read of the log tries again.
                    let _ = crate::extras::read_missing_shortstats(&core, b).await;
                }
                if ticks.changed().await.is_err() {
                    return;
                }
            }
        })
    });
}

async fn completed(read: &Weak<LogRead>, ticks: &mut watch::Receiver<u64>) -> bool {
    let Some(mut progress) = read.upgrade().map(|r| r.changes()) else {
        return false;
    };
    loop {
        progress.borrow_and_update();
        match read.upgrade() {
            Some(r) if r.complete() => return true,
            Some(_) => {}
            None => return false,
        }
        let batch = pin!(progress.changed());
        let newer = pin!(ticks.changed());
        match select(batch, newer).await {
            Either::Left((Ok(()), _)) => {}
            Either::Left((Err(_), _)) => return read.upgrade().is_some_and(|r| r.complete()),
            Either::Right(_) => return false,
        }
    }
}

pub fn shortstat_shown(ed: &Editor, b: BufferId) -> bool {
    state_of(ed, b).is_some_and(|s| s.margin().shortstat)
}

pub(crate) fn state_of(ed: &Editor, b: BufferId) -> Option<Arc<LogState>> {
    Some(Arc::clone(&ed.buffers.get(b)?.ext.get::<LogBuffer>()?.0))
}

/// A listed parent saves a Git read. Its absence can also mean a shallow clone.
pub(crate) fn lists_parent(ed: &Editor, b: BufferId, snapshot: &RepoSnapshot, rev: &str) -> bool {
    if let Some(log) = state_of(ed, b) {
        return log
            .with_commits(|rows, _| {
                // Git can use a different abbreviation from ours.
                rows.get(ned_core::compare::base::short_rev(rev))
                    .filter(|row| row.oid == rev)
                    .or_else(|| rows.list.iter().find(|row| row.oid == rev))
                    .is_some_and(|row| !row.parents.is_empty())
            })
            .unwrap_or(false);
    }
    let logs = &snapshot.logs;
    [
        &logs.recent,
        &logs.unmerged,
        &logs.unpulled,
        &logs.unpushed,
        &logs.unpulled_push,
    ]
    .into_iter()
    .flat_map(|log| log.entries.iter())
    .any(|row| row.oid == rev && !row.parents.is_empty())
}

pub(crate) fn lock_value(ed: &Editor, b: BufferId) -> Option<String> {
    let spec = &document(ed, b)?.read.spec;
    Some(match &spec.trace {
        Some((range, oid)) => format!(
            "{} {oid}",
            RepoPath::from_bytes(range.as_encoded_bytes()).heading()
        ),
        None => spec.title(),
    })
}

pub(crate) fn files_of(ed: &Editor, b: BufferId) -> Option<&[RepoPath]> {
    let files = &document(ed, b)?.read.spec.files;
    (!files.is_empty()).then_some(files)
}

/// The log's file filter as it was named at the visited commit.
pub(crate) fn files_at(ed: &Editor, b: BufferId, rev: &str) -> Vec<RepoPath> {
    let Some(state) = state_of(ed, b) else {
        return Vec::new();
    };
    state
        .with_commits(|commits, spec| {
            if let Some(entry) = commits.get(rev) {
                if let Some(path) = &entry.file {
                    return vec![path.clone()];
                }
                // --patch replaces --name-only. Follow the path in that commit's patch.
                if spec.files.len() == 1
                    && spec.has("--follow")
                    && !entry.patch.is_empty()
                    && let Some(file) = ned_git::parse::diff::parse(&entry.patch).files.first()
                {
                    return vec![file.path.clone()];
                }
            }
            spec.files.clone()
        })
        .unwrap_or_default()
}

pub(crate) fn oldest_first(ed: &Editor, b: BufferId) -> bool {
    document(ed, b).is_some_and(|doc| doc.oldest_first)
}

fn menu_args(core: &AsyncCx, inv: &Invocation) -> Result<Vec<String>, CmdError> {
    Ok(match commit::menu_value(core, inv, LOG_MENU)? {
        Some(args) => args.iter().map(ToString::to_string).collect(),
        None => DEFAULT_ARGS.iter().map(|a| (*a).to_owned()).collect(),
    })
}

fn current(snapshot: &RepoSnapshot) -> String {
    let branch = snapshot.head.branch.as_deref();
    branch.map_or_else(|| "HEAD".to_owned(), |name| branch_rev(name).into_owned())
}

async fn log_of(core: &AsyncCx, inv: &Invocation, choice: Revisions) -> CmdResult {
    let repo = diff_buffer::repo_here(core, inv).await?;
    let spec = choice.spec(&repo.snapshot(), menu_args(core, inv)?);
    show_log(core, &repo, spec)
}

fn log_with(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    revs: Vec<String>,
    extra: Vec<String>,
) -> CmdResult {
    let mut spec = LogSpec::new(revs, menu_args(core, inv)?, Vec::new());
    for arg in extra {
        if !spec.args.contains(&arg) {
            spec.args.push(arg);
        }
    }
    show_log(core, repo, spec)
}

fn show_log(core: &AsyncCx, repo: &RepoHandle, spec: LogSpec) -> CmdResult {
    core.update(|cx| {
        let name = format!("log: {}", status::repo_name(repo));
        open_log(cx, repo, LOG_MODE, &name, spec).map(drop)
    })?
}

/// Keep the preview and command in sync when resolving branches and detached HEAD.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Revisions {
    Current,
    Related,
    Branches,
    AllBranches,
    All,
}

impl Revisions {
    fn of(name: &str) -> Option<Revisions> {
        Some(match name {
            "git.log_current" => Revisions::Current,
            "git.log_related" => Revisions::Related,
            "git.log_branches" => Revisions::Branches,
            "git.log_all_branches" => Revisions::AllBranches,
            "git.log_all" => Revisions::All,
            _ => return None,
        })
    }

    /// Use the branch's full ref for Git even when a tag has the same name.
    fn spec(self, snapshot: &RepoSnapshot, args: Vec<String>) -> LogSpec {
        let detached = snapshot.head.branch.is_none();
        let revs = match self {
            Revisions::Current => vec![current(snapshot)],
            Revisions::Related => {
                let mut revs = vec![current(snapshot)];
                let head = &snapshot.head;
                // A configured tracking ref may already have been deleted.
                for name in [
                    snapshot.refs.upstream.as_ref().and(head.upstream.as_ref()),
                    snapshot.refs.push.as_ref().and(head.push.as_ref()),
                ]
                .into_iter()
                .flatten()
                {
                    if !revs.contains(name) {
                        revs.push(name.clone());
                    }
                }
                revs
            }
            Revisions::Branches if detached => vec!["--branches".to_owned(), "HEAD".to_owned()],
            Revisions::Branches => vec!["--branches".to_owned()],
            Revisions::AllBranches => vec!["--branches".to_owned(), "--remotes".to_owned()],
            Revisions::All => vec!["--all".to_owned()],
        };
        let mut spec = LogSpec::new(revs, args, Vec::new());
        if matches!(self, Self::Current | Self::Related) {
            spec.branch = snapshot.head.full_name();
        }
        spec
    }
}

pub(crate) fn preview(name: &str, args: &[String], snapshot: Option<&RepoSnapshot>) -> Option<Vec<OsString>> {
    let spec = if name == "git.log_other" {
        LogSpec::new(vec!["<revs>".to_owned()], args.to_vec(), Vec::new())
    } else {
        Revisions::of(name)?.spec(snapshot?, args.to_vec())
    };
    Some(spec.query().invocation().args().to_vec())
}

async fn log_current(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    log_of(&core, &inv, Revisions::Current).await
}

async fn log_branches(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    log_of(&core, &inv, Revisions::Branches).await
}

async fn log_all_branches(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    log_of(&core, &inv, Revisions::AllBranches).await
}

async fn log_all(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    log_of(&core, &inv, Revisions::All).await
}

async fn log_related(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    log_of(&core, &inv, Revisions::Related).await
}

async fn log_other(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = diff_buffer::repo_here(&core, &inv).await?;
    let revs = crate::revision::read_rev(&core, &inv, &repo, "Log rev,s: ", None).await?;
    let revs: Vec<String> = revs.split_whitespace().map(str::to_owned).collect();
    revs.iter().try_for_each(|rev| crate::menus::check_rev(rev))?;
    log_with(&core, &inv, &repo, revs, Vec::new())
}

async fn log_matching(core: &AsyncCx, inv: &Invocation, option: &str) -> CmdResult {
    let point = crate::point::AtPoint::read(core, inv)?;
    let full = point.full_ref();
    let default = point.reference.and_then(|(kind, name)| {
        let matches = match kind {
            status::RefKind::Local | status::RefKind::Head => option == "--branches",
            status::RefKind::Tag => option == "--tags",
            status::RefKind::Remote => false,
        };
        matches.then_some(name)
    });
    let (pattern, proposed) = crate::menus::read_literal_choice(
        core,
        inv,
        &format!("Log {option}= "),
        default,
        Some("git-log-pattern"),
    )
    .await?;
    // Git appends /* to a literal --branches or --tags pattern.
    let rev = full
        .filter(|_| proposed)
        .unwrap_or_else(|| format!("{option}={pattern}"));
    let repo = diff_buffer::repo_here(core, inv).await?;
    log_with(core, inv, &repo, vec!["HEAD".to_owned(), rev], Vec::new())
}

async fn log_matching_branches(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    log_matching(&core, &inv, "--branches").await
}

async fn log_matching_tags(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    log_matching(&core, &inv, "--tags").await
}

const MERGED_COUNT: usize = 20;

#[derive(Debug, PartialEq, Eq)]
enum WhenMerged {
    Merge(String),
    OnBranch,
    Failed(String),
}

impl WhenMerged {
    /// On failure `git when-merged -c` prints `<ref><spaces><message>` to stderr,
    /// even when the commit is directly on the branch.
    fn read(success: bool, stdout: &str, stderr: &str) -> WhenMerged {
        let first = |text: &str| {
            text.lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .map(str::to_owned)
        };
        if success {
            return match first(stdout) {
                Some(merge) => WhenMerged::Merge(merge),
                None => WhenMerged::Failed("no merge commit printed".to_owned()),
            };
        }
        let line = first(stderr).or_else(|| first(stdout)).unwrap_or_default();
        let message = line
            .split_once(' ')
            .map_or(line.as_str(), |(_, rest)| rest)
            .trim();
        if message == "Commit is directly on this branch." {
            WhenMerged::OnBranch
        } else {
            WhenMerged::Failed(message.to_owned())
        }
    }
}

async fn log_merged(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = diff_buffer::repo_here(&core, &inv).await?;
    if !crate::extras::have_tool(&core, &repo, "git-when-merged", &inv.cancel).await? {
        return Err(CmdError::user(
            "This command requires git-when-merged (https://github.com/mhagger/git-when-merged)",
        ));
    }

    let commit = crate::revision::read_rev(&core, &inv, &repo, "Log merge of commit", None).await?;
    let current = current(&repo.snapshot());
    let branch = crate::revision::read_rev(&core, &inv, &repo, "Merged into", Some(&current)).await?;
    inv.cancel.check()?;
    let out = repo
        .run(
            GitInvocation::read(["when-merged", "-c", &commit, &branch]),
            inv.cancel.clone(),
        )
        .await
        .map_err(sections::git_error)?;
    let when = WhenMerged::read(
        out.success(),
        &String::from_utf8_lossy(&out.stdout),
        &String::from_utf8_lossy(&out.stderr),
    );
    let (revs, extra) = match when {
        WhenMerged::Merge(merge) => (vec![format!("{merge}^1..{merge}")], Vec::new()),
        WhenMerged::OnBranch => (
            vec![around(&repo, &commit, &branch).await?],
            vec!["--first-parent".to_owned()],
        ),
        WhenMerged::Failed(why) => {
            return Err(CmdError::user(format!(
                "Could not find when {commit} was merged into {branch}: {why}"
            )));
        }
    };
    log_with(&core, &inv, &repo, revs, extra)
}

/// Centre the first-parent range on a commit that lies directly on the branch.
async fn around(repo: &RepoHandle, commit: &str, branch: &str) -> Result<String, CmdError> {
    let half = MERGED_COUNT / 2;
    let below = format!("{commit}~{half}");
    let from = match crate::menus::read_git(repo, &["rev-parse", "--verify", "--quiet", &below]).await {
        Ok(_) => below,
        Err(_) => crate::menus::read_git(repo, &["rev-list", "--max-parents=0", commit])
            .await?
            .lines()
            .next()
            .unwrap_or(commit)
            .to_owned(),
    };
    let counts = crate::menus::read_git(
        repo,
        &[
            "rev-list",
            "--count",
            "--left-right",
            "--first-parent",
            &format!("{branch}...{commit}"),
        ],
    )
    .await?;
    let above = counts
        .split_whitespace()
        .next()
        .and_then(|n| n.parse::<usize>().ok())
        .unwrap_or(0);
    let to = match above.checked_sub(half).filter(|&n| n > 0) {
        Some(n) => format!("{branch}~{n}"),
        None => branch.to_owned(),
    };
    Ok(format!("{from}..{to}"))
}

async fn log_buffer_file(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = diff_buffer::repo_here(&core, &inv).await?;
    let file = if core.read(|r| sections::ui_buffer(r.editor(), inv.buffer).is_some())? {
        crate::pickers::read_tracked_file(&core, &inv, &repo, "Log file").await?
    } else {
        crate::point::AtPoint::read(&core, &inv)?
            .relative_file(&repo.paths().worktree)
            .ok_or_else(|| CmdError::user("No repository file at point"))?
    };
    let snapshot = repo.snapshot();
    let rev = current(&snapshot);
    // Follow is a file-log default. Branch and reflog queries filter it out.
    commit::ensure_menus(&core)?;
    core.update(|cx| {
        let args = menu::engine::command_value(cx, LOG_MENU)
            .unwrap_or_default()
            .iter()
            .map(ToString::to_string)
            .collect();
        let mut spec = LogSpec::new(vec![rev.clone()], args, vec![file.clone()]);
        spec.branch = snapshot.head.full_name();
        let name = format!("log({rev} -- {file}): {}", status::repo_name(&repo));
        open_log(cx, &repo, FILE_LOG_MODE, &name, spec).map(drop)
    })?
}

async fn log_trace(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = diff_buffer::repo_here(&core, &inv).await?;
    let trace = trace(&core, &inv, &repo).await?;
    core.update(|cx| {
        let mut spec = LogSpec::new(vec![trace.label], Vec::new(), Vec::new());
        spec.trace = Some((trace.range, trace.oid));
        let name = format!("log: {}", status::repo_name(&repo));
        open_log(cx, &repo, LOG_MODE, &name, spec).map(drop)
    })?
}

/// The picker names the displayed line. Git needs its number in the starting commit.
pub(crate) struct Trace {
    pub file: RepoPath,
    pub first: u32,
    pub range: OsString,
    pub oid: String,
    label: String,
}

fn line_range(file: &RepoPath, first: u32, last: u32) -> OsString {
    let mut range = OsString::from(format!("-L{first},{last}:"));
    range.push(file.to_os_string());
    range
}

struct TraceSource {
    file: RepoPath,
    rev: Arc<str>,
    first: u32,
    last: u32,
    /// Only a visiting buffer holds the file text, including any unsaved edits.
    text: Option<Text>,
    form: FileForm,
    label: Option<String>,
    merge_base: Option<diff_buffer::Query>,
    blob: Option<String>,
    head: Option<String>,
}

fn trace_source(ed: &mut Editor, inv: &Invocation, repo: &RepoHandle) -> Result<TraceSource, CmdError> {
    ed.flush(inv.buffer);
    let no_line = || CmdError::user("No file line at point");
    let view = ed
        .views
        .get(inv.view)
        .filter(|v| v.buffer == inv.buffer)
        .ok_or_else(no_line)?;
    let buffer = ed.buffers.get(inv.buffer).ok_or(CmdError::Cancelled)?;
    let primary = view.sels.primary();
    // Exclude a final line if the region ends at its start.
    let (start, end) = ned_core::select::active_region(&view.sels, primary)
        .map_or((primary.head, primary.head), |r| (r.start, r.end - 1));
    if sections::ui_buffer(ed, inv.buffer).is_some() {
        let at = |p| sections::hunk_line_at(ed, inv.buffer, p).ok_or_else(no_line);
        let sections::HunkPosition {
            file,
            rev,
            line: first,
            blob,
            head,
        } = at(start)?;
        let last = if start == end {
            first
        } else {
            let other = at(end)?;
            if other.file != file
                || other.rev != rev
                || other.line < first
                || other.blob != blob
                || other.head != head
            {
                return Err(no_line());
            }
            other.line
        };
        let merge_base = if rev.starts_with(revision::MERGE_BASE) {
            Some(diff_buffer::query_of(ed, inv.buffer).ok_or_else(no_line)?)
        } else {
            None
        };
        return Ok(TraceSource {
            file,
            rev,
            first,
            last,
            text: None,
            form: FileForm::default(),
            label: None,
            merge_base,
            blob,
            head,
        });
    }
    let (file, rev, _) = revision::position_here(ed, inv, repo)
        .ok_or_else(|| CmdError::user("Buffer isn't visiting a file"))?;
    let text = buffer.text();
    Ok(TraceSource {
        file,
        rev,
        first: text.line_of(start) + 1,
        last: text.line_of(end) + 1,
        text: Some(text.clone()),
        form: buffer.form(),
        label: revision::blob_request(ed, inv.buffer).map(str::to_owned),
        merge_base: None,
        blob: None,
        head: None,
    })
}

pub(crate) async fn trace(core: &AsyncCx, inv: &Invocation, repo: &RepoHandle) -> Result<Trace, CmdError> {
    let source = core.update(|cx| trace_source(cx.editor(), inv, repo))??;
    crate::safety::checking(core, inv, trace_lines(core, inv, repo, source)).await
}

async fn trace_lines(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    mut source: TraceSource,
) -> Result<Trace, CmdError> {
    let local = matches!(source.rev.as_ref(), revision::WORKTREE | revision::INDEX);
    let oid = if let Some(query) = &source.merge_base {
        query.old_rev(core, repo, &inv.cancel).await?
    } else {
        let start = if local { "HEAD" } else { &source.rev };
        sections::commit_hash(repo, start, false, &inv.cancel).await?
    };
    let (from, to) = if local {
        let snapshot = repo
            .live_rows(Scopes::STAGED | Scopes::HEAD, &inv.cancel)
            .await
            .map_err(sections::git_error)?;
        if snapshot.head.oid.as_ref() != Some(&oid) || source.head.as_ref().is_some_and(|shown| shown != &oid)
        {
            return Err(crate::safety::file_changed(&source.file));
        }
        source.label = Some(current(&snapshot));
        // The staged rename provides the second pathspec Git needs to recognize the move.
        let orig = snapshot
            .staged
            .file(&source.file)
            .and_then(|(_, diff)| diff.orig.as_ref());
        if let Some(text) = source.text.take() {
            if let Some(orig) = orig {
                source.file = orig.clone();
            }
            let bytes = ned_git::blobs::BlobCache::shared(repo)
                .interactive()
                .get(
                    &oid,
                    &source.file.relative_in(&repo.paths().worktree),
                    inv.cancel.clone(),
                )
                .await
                .map_err(sections::git_error)?
                .ok_or_else(uncommitted)?;
            let TraceSource {
                form, first, last, ..
            } = source;
            core.services()
                .cpu
                .run(Prio::Interactive, inv.cancel.clone(), move |cancel| {
                    let base = ned_core::compare::base::decoded(&bytes, form).text;
                    let hunks = model::hunks(&base, &text, cancel).map_err(|_| CmdError::Cancelled)?;
                    let model = Model::new(hunks, base.line_count(), text.line_count());
                    Ok::<_, CmdError>((committed_line(&model, first)?, committed_line(&model, last)?))
                })
                .await
                .map_err(|_| CmdError::Cancelled)??
        } else {
            trace_patch(core, repo, &oid, &mut source, orig, &inv.cancel).await?
        }
    } else {
        if let Some(shown) = &source.blob
            && !revision::is_full_oid(&source.rev)
        {
            check_blob(repo, &oid, &source.file, shown, &inv.cancel).await?;
        }
        (source.first, source.last)
    };
    Ok(Trace {
        range: line_range(&source.file, from, to),
        file: source.file,
        first: source.first,
        oid,
        label: source.label.unwrap_or_else(|| source.rev.to_string()),
    })
}

/// A small change to a large file needs only the patch, never either blob body.
async fn trace_patch(
    core: &AsyncCx,
    repo: &RepoHandle,
    oid: &str,
    source: &mut TraceSource,
    orig: Option<&RepoPath>,
    cancel: &CancelToken,
) -> Result<(u32, u32), CmdError> {
    let file = &source.file;
    let shown = source
        .blob
        .as_deref()
        .ok_or_else(|| crate::safety::file_changed(file))?;
    let mut args: Vec<OsString> = ["diff", "--full-index", "--find-renames", "--unified=0"]
        .map(Into::into)
        .into();
    if &*source.rev == revision::INDEX {
        args.push("--cached".into());
    }
    args.extend([oid, "--"].map(OsString::from));
    args.extend(orig.into_iter().chain([file]).map(RepoPath::to_os_string));
    let diff = repo
        .read(DiffQuery::new(args), cancel.clone())
        .await
        .map_err(sections::git_error)?;
    if diff.truncated {
        return Err(CmdError::user(
            "The diff was cut short. Use git log -L on the committed lines in a terminal.",
        ));
    }
    let Some(patch) = diff.files.into_iter().find(|f| &f.path == file) else {
        check_blob(repo, oid, file, shown, cancel).await?;
        return Ok((source.first, source.last));
    };
    if patch.binary || patch.combined || patch.status == FileStatus::Deleted {
        return Err(crate::safety::file_changed(file));
    }
    if patch.status == FileStatus::New {
        return Err(uncommitted());
    }
    // The ID and offsets must come from the same patch. A refresh may still
    // be showing the old coordinates after the index or working file changed.
    if let Some((_, now)) = patch.blobs() {
        if !now.starts_with(shown) {
            return Err(crate::safety::file_changed(file));
        }
    } else {
        // A pure rename or mode change can omit the index line.
        check_blob(repo, oid, patch.orig.as_ref().unwrap_or(file), shown, cancel).await?;
    }
    if let Some(orig) = &patch.orig {
        source.file = orig.clone();
    }
    let (first, last) = (source.first, source.last);
    core.services()
        .cpu
        .run(Prio::Interactive, cancel.clone(), move |_| {
            let start = patch_line(&patch, first)?;
            let end = if first == last {
                start
            } else {
                patch_line(&patch, last)?
            };
            Ok::<_, CmdError>((start, end))
        })
        .await
        .map_err(|_| CmdError::Cancelled)?
}

async fn check_blob(
    repo: &RepoHandle,
    oid: &str,
    file: &RepoPath,
    shown: &str,
    cancel: &CancelToken,
) -> CmdResult {
    let mut object = OsString::from(format!("{oid}:"));
    object.push(file.to_os_string());
    let now = crate::safety::object_with_cancel(repo, &object, cancel).await?;
    if !now.is_some_and(|id| id.starts_with(shown)) {
        return Err(crate::safety::file_changed(file));
    }
    Ok(())
}

/// Match replacements by offset like committed_line, excluding any extra inserted lines.
fn patch_line(diff: &FileDiff, line: u32) -> Result<u32, CmdError> {
    let mut mapped = line;
    for (old, new) in diff.hunks.iter().flat_map(|h| diff.changes(h)) {
        if line < new.start {
            break;
        }
        if line < new.end {
            let offset = line - new.start;
            return (offset < old.end - old.start)
                .then(|| old.start + offset)
                .ok_or_else(uncommitted);
        }
        mapped = old.end + (line - new.end);
    }
    Ok(mapped)
}

fn uncommitted() -> CmdError {
    CmdError::user("These lines are not committed yet")
}

/// A replacement can be traced to its old line. Never clamp an insertion to a neighbour.
fn committed_line(model: &Model, line: u32) -> Result<u32, CmdError> {
    let line = line - 1;
    if line >= model.lines(Side::B) {
        return Err(uncommitted());
    }
    if let Some(i) = model.hunk_at(Side::B, line) {
        let hunk = &model.hunks()[i];
        if hunk.b.contains(&line) && line - hunk.b.start >= hunk.a.end - hunk.a.start {
            return Err(uncommitted());
        }
    }
    Ok(model.facing(Side::B, line) + 1)
}

fn reflog_of(core: &AsyncCx, inv: &Invocation, repo: &RepoHandle, mut spec: LogSpec) -> CmdResult {
    if let Some(args) = commit::menu_value(core, inv, LOG_MENU)? {
        spec = spec.refreshed(&args);
    }
    core.update(|cx| {
        let name = format!("reflog: {}", status::repo_name(repo));
        open_log(cx, repo, REFLOG_MODE, &name, spec).map(drop)
    })?
}

async fn reflog_current(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = diff_buffer::repo_here(&core, &inv).await?;
    let snapshot = repo.snapshot();
    let mut spec = LogSpec::reflog(&current(&snapshot));
    spec.branch = snapshot.head.full_name();
    reflog_of(&core, &inv, &repo, spec)
}

async fn reflog_head(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = diff_buffer::repo_here(&core, &inv).await?;
    reflog_of(&core, &inv, &repo, LogSpec::reflog("HEAD"))
}

async fn reflog_other(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = diff_buffer::repo_here(&core, &inv).await?;
    let rev = crate::revision::read_reflog(&core, &inv, &repo).await?;
    reflog_of(&core, &inv, &repo, LogSpec::reflog(&rev))
}

pub(crate) async fn refresh_menu(core: AsyncCx, inv: Invocation) -> CmdResult {
    crate::menus::open(&core, &inv, LOG_REFRESH_MENU).await?;
    let fallback = core.read(|r| {
        if menu::engine::has_override(r, LOG_REFRESH_MENU) {
            return None;
        }
        let (_, state) = log_at(r.editor(), &inv).ok()?;
        Some(state.spec.lock().menu_args())
    })?;
    if let Some(args) = fallback {
        core.update(|cx| commit::give_args(cx, &args, None))??;
    }
    Ok(())
}

pub(crate) fn focused_spec(ed: &Editor) -> Option<LogSpec> {
    let view = ed.focused_view(ed.focused_frame()?)?;
    let state = state_of(ed, ed.views.get(view)?.buffer)?;
    Some(state.spec.lock().clone())
}

fn log_at(ed: &Editor, inv: &Invocation) -> Result<(BufferId, Arc<LogState>), CmdError> {
    let b = ed
        .views
        .get(inv.view)
        .map(|v| v.buffer)
        .ok_or_else(|| CmdError::user("No window"))?;
    let state = state_of(ed, b).ok_or_else(|| CmdError::user("Not a log buffer"))?;
    Ok((b, state))
}

fn change_limit(cx: &mut Cx<'_>, inv: &Invocation, change: fn(u32) -> u32) -> CmdResult {
    let ed = cx.editor();
    let (b, state) = log_at(ed, inv)?;
    {
        let mut spec = state.spec.lock();
        spec.args.retain(|a| count_arg(a).is_none());
        spec.limit = change(spec.limit).max(1);
    }
    sections::request_render(ed, b);
    Ok(())
}

async fn log_menu(core: AsyncCx, _inv: Invocation, _args: Args) -> CmdResult {
    commit::open_menu(core, LOG_MENU).await
}

async fn refresh_with(core: AsyncCx, inv: Invocation, defaults: Option<bool>) -> CmdResult {
    let refresh = crate::menus::refresh_value(&core, &inv, LOG_REFRESH_MENU)?;
    if defaults.is_some() {
        commit::ensure_menus(&core)?;
    }
    core.update(|cx| {
        let ed = cx.editor();
        let (b, state) = log_at(ed, &inv)?;
        let spec = {
            let mut spec = state.spec.lock();
            if let Some(refresh) = &refresh {
                menu::engine::discard_drafts(ed, b);
                *spec = spec.refreshed(refresh);
            }
            spec.clone()
        };
        sections::request_render(ed, b);
        match defaults {
            Some(save) => {
                let mut args = spec.menu_args();
                if spec.files.len() != 1 {
                    let defaults = menu::engine::command_value(cx, LOG_MENU).unwrap_or_default();
                    let flags = menu::spec::split_files(&args).0;
                    let follow = flags.iter().position(|a| &**a == "--follow");
                    let saved = menu::spec::split_files(&defaults)
                        .0
                        .iter()
                        .any(|a| &**a == "--follow");
                    match (follow, saved) {
                        (Some(i), false) => {
                            args.remove(i);
                        }
                        (None, true) => args.insert(flags.len(), Arc::from("--follow")),
                        _ => {}
                    }
                }
                ned_core::menu::engine::set_defaults(cx, LOG_MENU, &args, save)
            }
            None => Ok(()),
        }
    })?
}

fn margin_of(ed: &Editor, b: BufferId) -> Option<&Mutex<Margin>> {
    sections::ui_buffer(ed, b)?.view().margin(ed)
}

fn date_changed(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    let ed = cx.editor();
    let buffers: Vec<BufferId> = ed.buffers.iter().map(|(b, _)| b).collect();
    for b in buffers {
        if let Some(margin) = margin_of(ed, b) {
            let mut settings = margin.lock();
            settings.style = opt(ed, LOG_DATE, b, ViewId::default());
            if settings.shown {
                drop(settings);
                sections::request_render(ed, b);
            }
        }
    }
    Ok(Value::Nil)
}

/// Saved defaults can differ from the displayed log even before the first edit.
pub(crate) fn close_unchanged_refresh(cx: &mut Cx<'_>) {
    if menu::top(cx.editor()).is_some_and(|m| &*m.spec.name == LOG_REFRESH_MENU && !m.args_changed()) {
        menu::close_all(cx);
    }
}

pub(crate) fn apply_view_args(ed: &mut Editor, inv: &Invocation, b: BufferId) {
    if let Some(call) = crate::menus::git_call(inv)
        && &*call.name == LOG_REFRESH_MENU
        && let Some(state) = state_of(ed, b)
    {
        let mut spec = state.spec.lock();
        let next = spec.refreshed(&call.args);
        if *spec != next {
            *spec = next;
            sections::request_render(ed, b);
        }
    }
}

pub(crate) fn change_margin(cx: &mut Cx<'_>, inv: &Invocation, change: fn(&mut Margin)) -> CmdResult {
    close_unchanged_refresh(cx);
    let ed = cx.editor();
    apply_view_args(ed, inv, inv.buffer);
    let margin = margin_of(ed, inv.buffer).ok_or_else(|| CmdError::user("This buffer has no log margin"))?;
    change(&mut margin.lock());
    sections::request_render(ed, inv.buffer);
    Ok(())
}

fn margin_toggle(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    change_margin(cx, inv, |m| m.shown = !m.shown)
}

fn margin_cycle_style(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    change_margin(cx, inv, |m| {
        m.shown = true;
        m.style = m.style.next();
    })
}

fn margin_toggle_details(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    change_margin(cx, inv, |m| {
        m.shown = true;
        m.details = !m.details;
    })
}

fn double_limit(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    change_limit(cx, inv, |n| n.saturating_mul(2))
}

fn half_limit(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    change_limit(cx, inv, |n| n / 2)
}

fn toggle_limit(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    change_limit(cx, inv, |n| if n == SHORT_LIMIT { LIMIT } else { SHORT_LIMIT })
}

#[derive(Clone, Copy, Debug)]
pub struct MarginFaces {
    pub author: FaceId,
    pub date: FaceId,
    pub commit: FaceId,
    pub amend: FaceId,
    pub checkout: FaceId,
    pub reset: FaceId,
    pub other: FaceId,
    pub graph: FaceId,
    pub diffstat_added: FaceId,
    pub diffstat_removed: FaceId,
    pub lanes: [FaceId; LANES],
}

pub const LANES: usize = 6;

const LANE_COLOURS: [&str; LANES] = ["niagara2", "green", "yellow", "wisteria", "red", "quartz1"];

impl MarginFaces {
    /// Map Git's first colour (red) to the first lane.
    pub fn lane(&self, color: u8) -> FaceId {
        self.lanes[(usize::from(color) + LANES - 2) % LANES]
    }

    fn action(&self, action: &str) -> FaceId {
        let kind = action.split([' ', '(']).next().unwrap_or(action);
        match kind {
            "commit" | "merge" | "cherry-pick" | "initial" | "autosave" => self.commit,
            "amend" | "rebase" | "rewritten" => self.amend,
            "checkout" | "branch" => self.checkout,
            "reset" | "restart" => self.reset,
            _ => self.other,
        }
    }

    fn register(reg: &mut Registrar<'_>) -> MarginFaces {
        let fg = |colour: &str| FaceSpec {
            fg: Some(ColorRef::Palette(Arc::from(colour))),
            ..FaceSpec::default()
        };
        let mut face = |name: &str, spec: FaceSpec| match reg.editor().reg.faces.id(name) {
            Some(id) => id,
            None => reg.face(name, spec),
        };
        MarginFaces {
            author: face("git-log-author", fg("red")),
            date: face("git-log-date", fg("quartz1")),
            commit: face("git-reflog-commit", fg("green")),
            amend: face("git-reflog-amend", fg("wisteria")),
            checkout: face("git-reflog-checkout", fg("niagara2")),
            reset: face("git-reflog-reset", fg("red")),
            other: face("git-reflog-other", fg("quartz1")),
            graph: face("git-log-graph", fg("bg3")),
            diffstat_added: face("git-diffstat-added", fg("green")),
            diffstat_removed: face("git-diffstat-removed", fg("red")),
            lanes: std::array::from_fn(|i| face(&format!("git-graph-lane-{}", i + 1), fg(LANE_COLOURS[i]))),
        }
    }
}

const SELECT_HELP: &str = "Type \\<git-log-select>\\[git.log_select_pick] to select commit at point, or \\[git.log_select_quit] to abort";

/// Dropping the buffer closes the channel and aborts the pick.
struct Selecting {
    owner: InvocationId,
    picked: oneshot::Sender<Arc<str>>,
}

enum Preselect {
    Newest,
    Commit(Arc<str>),
}

struct Showing(oneshot::Sender<()>, CancelToken);

/// A replacement can be pending or fail. Order and completion belong to the installed rows.
pub(crate) struct LogDocument {
    read: Arc<LogRead>,
    pub(crate) snapshot: Arc<RepoSnapshot>,
    oldest_first: bool,
    complete: bool,
    more: Option<Range<Pos>>,
}

fn document(ed: &Editor, b: BufferId) -> Option<&LogDocument> {
    ed.buffers
        .get(b)?
        .ext
        .get::<SectionState>()?
        .data()?
        .downcast_ref()
}

fn complete_log(ed: &Editor, b: BufferId) -> bool {
    document(ed, b).is_some_and(|doc| doc.complete)
}

fn commit_row(ed: &Editor, b: BufferId, oid: Option<&str>) -> Option<Pos> {
    let buffer = ed.buffers.get(b)?;
    buffer
        .items
        .iter()
        .filter_map(|(key, _, _)| {
            let start = buffer.items.range(key)?.start;
            let (_, section) = section_at(ed, b, start)?;
            let named = oid.is_none_or(|oid| section.value.as_str() == Some(oid));
            (&*section.ty == "commit" && named).then_some(start)
        })
        .min()
}

/// Open on the first usable batch. Hold queued navigation until the last batch.
fn showing(cx: &mut Cx<'_>, b: BufferId) {
    let ed = cx.editor();
    let Some(Showing(_, cancel)) = ed.buffers.get(b).and_then(|buf| buf.ext.get::<Showing>()) else {
        return;
    };
    if cancel.is_cancelled() {
        return;
    }
    if ed.view_showing(b).is_none() {
        let has_rows = commit_row(ed, b, None).is_some();
        if !has_rows && !complete_log(ed, b) {
            return;
        }
        if sections::show(cx, b).is_err() {
            cx.editor().kill_buffer(b);
            return;
        }
        if has_rows {
            cx.editor().message(SELECT_HELP);
        }
    }
    let ed = cx.editor();
    preselect(ed, b);
    if complete_log(ed, b)
        && let Some(Showing(sender, _)) = ed
            .buffers
            .get_mut(b)
            .and_then(|buffer| buffer.ext.remove::<Showing>())
        && ed.view_showing(b).is_some()
    {
        let _ = sender.send(());
    }
}

/// Leave point alone if the user already chose a commit. An empty result or error
/// also ends the wait for the newest commit so a later refresh won't move point.
fn preselect(ed: &mut Editor, b: BufferId) {
    let Some(oid) = ed
        .buffers
        .get(b)
        .and_then(|buffer| buffer.ext.get::<Preselect>())
        .map(|preselect| match preselect {
            Preselect::Newest => None,
            Preselect::Commit(oid) => Some(Arc::clone(oid)),
        })
    else {
        return;
    };
    let Some(at) = commit_row(ed, b, oid.as_deref()) else {
        if oid.is_none()
            && complete_log(ed, b)
            && let Some(buffer) = ed.buffers.get_mut(b)
        {
            buffer.ext.remove::<Preselect>();
        }
        return;
    };
    if let Some(buffer) = ed.buffers.get_mut(b) {
        buffer.ext.remove::<Preselect>();
    }
    let views: Vec<ViewId> = ed
        .views
        .iter()
        .filter(|(_, v)| v.buffer == b)
        .map(|(id, _)| id)
        .collect();
    for view in views {
        let head = ed.views.get(view).map(|v| v.sels.primary().head);
        let on_commit = head
            .and_then(|head| section_at(ed, b, head))
            .is_some_and(|(_, s)| &*s.ty == "commit");
        if oid.is_none() && on_commit {
            continue;
        }
        if let Some(v) = ed.views.get_mut(view) {
            let primary = v.sels.primary_index();
            v.sels.set(primary, Selection::at(at));
        }
    }
}

pub(crate) async fn read_commit(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    prompt: &str,
) -> Result<String, CmdError> {
    read_commit_from(core, inv, repo, prompt, std::future::ready(None)).await
}

pub(crate) async fn read_commit_from(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    prompt: &str,
    initial: impl Future<Output = Option<String>>,
) -> Result<String, CmdError> {
    will_select(core, inv)?;
    if crate::point::AtPoint::read(core, inv)?.revision().is_some() {
        return crate::revision::read_rev(core, inv, repo, prompt, None)
            .await
            .map(|rev| rev.to_string());
    }
    let initial = wait_for_git(inv, initial).await?;
    select_commit(core, inv, repo, initial.as_deref())
        .await
        .map(|rev| rev.to_string())
}

/// Point starts on `initial` (a full object name) when present, otherwise on the newest commit.
/// Aborting or losing the buffer returns `CmdError::Quit`. Interruption before display
/// returns `CmdError::Cancelled`.
pub(crate) async fn select_commit(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    initial: Option<&str>,
) -> Result<Arc<str>, CmdError> {
    will_select(core, inv)?;
    let (picked, pick) = oneshot::channel();
    let (shown, show) = oneshot::channel();
    let args = ["--graph", "-n256", "--decorate"].map(str::to_owned).to_vec();
    let spec = Revisions::Current.spec(&repo.snapshot(), args);
    let b = core.update(|cx| {
        let name = format!("git-log-select: {}", status::repo_name(repo));
        let b = open_log(cx, repo, LOG_SELECT_MODE, &name, spec)?;
        let ed = cx.editor();
        if let Some(buffer) = ed.buffers.get_mut(b) {
            // Replacing the sender aborts any earlier selection in this buffer.
            buffer.ext.insert(Selecting {
                owner: inv.id,
                picked,
            });
            buffer.ext.insert(Showing(shown, inv.cancel.clone()));
            buffer.ext.insert(match initial {
                Some(initial) => Preselect::Commit(Arc::from(initial)),
                None => Preselect::Newest,
            });
        }
        // A reused buffer may already have its commits.
        showing(cx, b);
        Ok::<_, CmdError>(b)
    })??;
    let answer = async {
        wait_for_git(inv, show).await?.map_err(|_| CmdError::Quit)?;
        core.update(|cx| cx.gate().prompt_opened(inv.id))?;
        let answer = core.interruptible(inv, pick).await;
        core.update(|cx| cx.gate().prompt_closed(inv.id))?;
        answer?.map_err(|_| CmdError::Quit)
    }
    .await;
    if answer.is_err() {
        core.update(|cx| {
            let ed = cx.editor();
            // Another command can reuse the log before this one wakes up.
            let selecting = ed.buffers.get(b).and_then(|buffer| buffer.ext.get::<Selecting>());
            if selecting.is_some_and(|s| s.owner == inv.id) {
                let view = ed.view_showing(b);
                close_selection(ed, b, view);
            }
        })?;
    }
    answer
}

/// [`CmdError::Cancelled`] on quit, even when Git answers at the same time.
pub(crate) async fn wait_for_git<T>(inv: &Invocation, read: impl Future<Output = T>) -> Result<T, CmdError> {
    let value = cancellable(&inv.cancel, read).await?;
    inv.cancel.check()?;
    Ok(value)
}

/// Call before the first await so keys typed while Git runs wait for the picker or prompt.
pub(crate) fn will_select(core: &AsyncCx, inv: &Invocation) -> Result<(), CmdError> {
    core.update(|cx| cx.gate().keep_until_prompt(inv.id))?;
    Ok(())
}

/// Release input held by [`will_select`] if the command skips the prompt.
pub(crate) fn wont_select(core: &AsyncCx, inv: &Invocation) -> Result<(), CmdError> {
    core.update(|cx| cx.gate().asks_nothing(inv.id))?;
    Ok(())
}

fn close_selection(ed: &mut Editor, b: BufferId, view: Option<ViewId>) {
    if let Some(view) = view
        && !sections::restore_saved(ed, b, view)
    {
        let _ = ned_core::view::ops::quit(ed, view);
    }
    ed.kill_buffer(b);
}

fn end_selection(cx: &mut Cx<'_>, inv: &Invocation, rev: Option<Arc<str>>) -> CmdResult {
    let (b, ed) = (inv.buffer, cx.editor());
    let sender = ed
        .buffers
        .get_mut(b)
        .and_then(|buffer| buffer.ext.remove::<Selecting>())
        .map(|selecting| selecting.picked);
    close_selection(ed, b, Some(inv.view));
    let sender = sender.ok_or_else(|| CmdError::user("No command is waiting for a commit"))?;
    if let Some(rev) = rev {
        let _ = sender.send(rev);
    }
    Ok(())
}

fn log_select_pick(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    ed.flush(inv.buffer);
    let head = ed
        .views
        .get(inv.view)
        .map(|view| view.sels.primary().head)
        .ok_or_else(|| CmdError::user("No commit at point"))?;
    let rev = sections::value_at(ed, inv.buffer, head)
        .filter(revision::is_commit)
        .and_then(|value| value.rev)
        .ok_or_else(|| CmdError::user("No commit at point"))?;
    end_selection(cx, inv, Some(rev))
}

fn log_select_quit(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    end_selection(cx, inv, None)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    define_predicate(
        reg,
        "git_no_log_margin",
        Predicate::Key(|ctx| margin_of(ctx.editor(), ctx.buffer()).is_none()),
    )?;
    let faces = MarginFaces::register(reg);
    reg.extension(faces);
    let git = ned_core::mode::named(reg.editor(), GIT_MODE)
        .ok_or_else(|| RegisterError::Invalid(Arc::from("the git-page mode is not defined")))?;
    let owner = reg.unit();
    reg.mode(ModeDef {
        lighter: Some(Arc::from("Log")),
        ..mode_def(LOG_MODE, git, owner, "A log of commits.")
    })?;
    let log = ned_core::mode::named(reg.editor(), LOG_MODE)
        .ok_or_else(|| RegisterError::Invalid(Arc::from("the log mode is not defined")))?;
    reg.mode(ModeDef {
        lighter: Some(Arc::from("Log")),
        ..mode_def(FILE_LOG_MODE, log, owner, "A file's log, a buffer of its own.")
    })?;
    reg.mode(ModeDef {
        lighter: Some(Arc::from("Reflog")),
        ..mode_def(REFLOG_MODE, log, owner, "A reflog.")
    })?;
    reg.mode(ModeDef {
        lighter: Some(Arc::from("Log-Select")),
        ..mode_def(
            LOG_SELECT_MODE,
            log,
            owner,
            "A log to pick a commit from for a waiting command.",
        )
    })?;
    let commands: [(&str, StaticPlace, &str, AsyncRun); 18] = [
        (
            "git.log_menu",
            StaticPlace::Anywhere,
            "Open the log menu.",
            |c, i, a| Box::pin(log_menu(c, i, a)),
        ),
        (
            "git.log_refresh_buffer",
            StaticPlace::Modes(&["git-log"]),
            "In a log buffer (`git.log_menu`): read the log again with the refresh menu's arguments.",
            |c, i, _| Box::pin(refresh_with(c, i, None)),
        ),
        (
            "git.log_set_defaults",
            StaticPlace::Modes(&["git-log"]),
            "In a log buffer (`git.log_menu`): read the log again with these arguments and make them the log \
             menu's for this session.",
            |c, i, _| Box::pin(refresh_with(c, i, Some(false))),
        ),
        (
            "git.log_save_defaults",
            StaticPlace::Modes(&["git-log"]),
            "In a log buffer (`git.log_menu`): read the log again with these arguments and save them as \
             the log menu's.",
            |c, i, _| Box::pin(refresh_with(c, i, Some(true))),
        ),
        (
            "git.log_current",
            StaticPlace::Anywhere,
            "Show the log of the current branch.",
            |c, i, a| Box::pin(log_current(c, i, a)),
        ),
        (
            "git.log_other",
            StaticPlace::Anywhere,
            "Show the log of revisions read from the user. The revision defaults to the ref or commit at point.",
            |c, i, a| Box::pin(log_other(c, i, a)),
        ),
        (
            "git.log_related",
            StaticPlace::Anywhere,
            "Show the log of the current branch, its upstream and push target.",
            |c, i, a| Box::pin(log_related(c, i, a)),
        ),
        (
            "git.log_branches",
            StaticPlace::Anywhere,
            "Show the log of the local branches.",
            |c, i, a| Box::pin(log_branches(c, i, a)),
        ),
        (
            "git.log_all_branches",
            StaticPlace::Anywhere,
            "Show the log of local and remote branches.",
            |c, i, a| Box::pin(log_all_branches(c, i, a)),
        ),
        (
            "git.log_all",
            StaticPlace::Anywhere,
            "Show the log of every reference.",
            |c, i, a| Box::pin(log_all(c, i, a)),
        ),
        (
            "git.log_matching_branches",
            StaticPlace::Anywhere,
            "Show the log of HEAD and the branches matching a glob read. The branch defaults to the branch at point.",
            |c, i, a| Box::pin(log_matching_branches(c, i, a)),
        ),
        (
            "git.log_matching_tags",
            StaticPlace::Anywhere,
            "Show the log of HEAD and the tags matching a glob read. The tag defaults to the tag at point.",
            |c, i, a| Box::pin(log_matching_tags(c, i, a)),
        ),
        (
            "git.log_merged",
            StaticPlace::Anywhere,
            "Show the merge that brought a commit into a branch, as git-when-merged finds it. The revision \
             defaults to the ref or commit at point.",
            |c, i, a| Box::pin(log_merged(c, i, a)),
        ),
        (
            "git.log_buffer_file",
            StaticPlace::Anywhere,
            "Show the history of the visited file, following renames. The file defaults to the file at point.",
            |c, i, a| Box::pin(log_buffer_file(c, i, a)),
        ),
        (
            "git.log_trace",
            StaticPlace::Anywhere,
            "Show the history of the region's lines or of the current line (git log -L).",
            |c, i, a| Box::pin(log_trace(c, i, a)),
        ),
        (
            "git.reflog_current",
            StaticPlace::Anywhere,
            "Show the reflog of the current branch.",
            |c, i, a| Box::pin(reflog_current(c, i, a)),
        ),
        (
            "git.reflog_other",
            StaticPlace::Anywhere,
            "Show a ref's reflog. Default to the branch at point, the current branch or HEAD.",
            |c, i, a| Box::pin(reflog_other(c, i, a)),
        ),
        (
            "git.reflog_head",
            StaticPlace::Anywhere,
            "Show the reflog of HEAD.",
            |c, i, a| Box::pin(reflog_head(c, i, a)),
        ),
    ];
    for (name, place, doc, run) in commands {
        reg.command(CommandDef::at(place, name, doc, Handler::Async(run)))?;
    }
    let margin_modes = StaticPlace::Modes(&[
        LOG_MODE,
        status::STATUS_MODE,
        crate::stash::STASHES_MODE,
        crate::stash::STASH_MODE,
    ]);
    let sync: [(&str, StaticPlace, &str, SyncRun); 8] = [
        (
            "git.log_select_pick",
            StaticPlace::Modes(&["git-log-select"]),
            "In a log to pick a commit from (a command that asks for one, such as \
             `git.rebase_interactive`): pick the commit at point for the command waiting for it.",
            log_select_pick,
        ),
        (
            "git.log_select_quit",
            StaticPlace::Modes(&["git-log-select"]),
            "In a log to pick a commit from (a command that asks for one, such as \
             `git.rebase_interactive`): pick no commit: the command waiting for one quits.",
            log_select_quit,
        ),
        (
            "git.margin_toggle",
            margin_modes,
            "Show or hide the margin beside commits and stashes in a log, status or stash buffer.",
            margin_toggle,
        ),
        (
            "git.margin_cycle_style",
            margin_modes,
            "In a log, status or stash buffer, cycle the margin through dates, ages and abbreviated ages. \
             `git.log_date` sets the initial style.",
            margin_cycle_style,
        ),
        (
            "git.margin_toggle_details",
            margin_modes,
            "Show or hide authors in the margin of a log, status or stash buffer.",
            margin_toggle_details,
        ),
        (
            DOUBLE_LIMIT,
            StaticPlace::Modes(&["git-log"]),
            "In a log buffer (`git.log_menu`): show twice as many commits.",
            double_limit,
        ),
        (
            "git.log_half_limit",
            StaticPlace::Modes(&["git-log"]),
            "In a log buffer (`git.log_menu`): show half as many commits.",
            half_limit,
        ),
        (
            "git.log_toggle_limit",
            StaticPlace::Modes(&["git-log"]),
            "In a log buffer (`git.log_menu`): show 256 commits, or the usual limit again.",
            toggle_limit,
        ),
    ];
    for (name, place, doc, run) in sync {
        reg.command(CommandDef::at(place, name, doc, Handler::Sync(run)))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_corrected_limit_replaces_even_an_invalid_argument() {
        let bad = LogSpec::new(vec![], vec!["--max-count=abc".into()], vec![]);
        assert_eq!(bad.argv(1), ["--max-count=abc", "--"].map(OsString::from));
        let fixed = bad.refreshed(&["--max-count=2".into()]);
        assert_eq!(fixed.argv(fixed.limit), ["-n2", "--"].map(OsString::from));
        assert_eq!(fixed.argv(4), ["-n4", "--"].map(OsString::from));
    }

    #[test]
    fn refreshing_a_log_keeps_filenames_separate_from_switches() {
        let args = [
            "--max-count=2",
            "--reverse",
            "--since=yesterday",
            "--",
            "--follow",
            "--max-count=1",
            "--graph",
        ];
        let spec = LogSpec::new(vec![], args.map(str::to_owned).to_vec(), vec![]);
        let again = spec.refreshed(&spec.menu_args());
        assert_eq!(again.limit, 2);
        assert_eq!(again.git_args(), ["--reverse", "--since=yesterday"]);
        assert_eq!(again.menu_args(), args.map(Arc::from));
        let cleared = again.refreshed(&[]);
        assert!(cleared.files.is_empty() && cleared.git_args().is_empty());
        let file = LogSpec::new(vec![], vec![], vec!["original".into()]);
        let changed = file.refreshed(&["--".into(), "other".into()]);
        assert_eq!(changed.files, [RepoPath::from_label("other")]);
        assert_eq!(changed.refreshed(&[]).files, file.files);
    }

    #[test]
    fn graph_replaces_inherited_reverse_and_works_with_follow_and_trace() {
        let file = LogSpec::new(vec![], vec!["--reverse".into()], vec!["a".into()]);
        let selected = file.refreshed(&["--follow".into(), "--graph".into()]);
        assert_eq!(selected.git_args(), ["--follow", "--graph", "--color=always"]);
        let mut trace = LogSpec::new(vec![], vec!["--graph".into()], vec![]);
        trace.trace = Some(("-L2,2:a".into(), "abc".into()));
        assert_eq!(trace.git_args(), ["--graph", "--no-color"]);
    }

    #[test]
    fn graph_survives_change_searches() {
        for pattern in ["-Gmore", "-Smore"] {
            let args = vec!["--graph".into(), pattern.into()];
            let spec = LogSpec::new(vec![], args, vec![]);
            assert!(spec.git_args().iter().any(|arg| arg == "--graph"));
        }
    }

    #[test]
    fn the_first_read_stops_at_the_requested_limit_and_clearing_it_restores_the_default() {
        let spec = LogSpec::new(
            vec![],
            vec!["-n1".into(), "--reverse".into(), "-Gtip".into()],
            vec![],
        );
        assert!(spec.query().invocation().args().iter().any(|a| a == "-n1"));
        assert_eq!(spec.refreshed(&[]).limit, LIMIT);
        let one = LogSpec::reflog("HEAD").refreshed(&["--max-count=1".into()]);
        assert_eq!(one.refreshed(&[]).limit, REFLOG_LIMIT);
    }

    #[test]
    fn correcting_a_count_replaces_the_argument_git_rejected() {
        for bad in ["--max-count=bad", "-nbad"] {
            let spec = LogSpec::new(vec![], vec![bad.into()], vec![]);
            assert_eq!(spec.git_args(), [bad]);
            let fixed = spec.refreshed(&["--max-count=1".into()]);
            assert_eq!(fixed.limit, 1);
            assert!(fixed.git_args().is_empty());
        }
    }

    #[test]
    fn clearing_the_limit_restores_the_reflog_page_size() {
        let limited = LogSpec::reflog("HEAD").refreshed(&["--max-count=2".into()]);
        assert_eq!(limited.limit, 2);
        assert_eq!(limited.refreshed(&[]).limit, REFLOG_LIMIT);
    }

    #[test]
    fn a_trace_follows_both_ends_across_edits_and_rejects_added_lines() {
        let base = ned_text::Text::from("a\nb\nc\nd\ne\n");
        let shown = ned_text::Text::from("inserted\na\nb\ne\n");
        let hunks = model::hunks(&base, &shown, &CancelToken::detached()).unwrap();
        let model = Model::new(hunks, base.line_count(), shown.line_count());
        assert!(committed_line(&model, 1).is_err());
        assert_eq!(committed_line(&model, 2).unwrap(), 1);
        assert_eq!(committed_line(&model, 4).unwrap(), 5);
        assert!(committed_line(&model, 5).is_err());
    }

    #[test]
    fn patch_offsets_reject_insertions_and_follow_replacements() {
        let patch = ned_git::parse::diff::parse_file(tokio_util::bytes::Bytes::from_static(
            b"diff --git a a\nindex 1234567..89abcde 100644\n--- a\n+++ a\n@@ -0,0 +1 @@\n+new\n@@ -2 +3,2 @@\n-b\n+B\n+extra\n@@ -4 +5,0 @@\n-d\n",
        ));
        assert!(patch_line(&patch, 1).is_err());
        assert_eq!(patch_line(&patch, 2).unwrap(), 1);
        assert_eq!(patch_line(&patch, 3).unwrap(), 2);
        assert!(patch_line(&patch, 4).is_err());
        assert_eq!(patch_line(&patch, 6).unwrap(), 5);
    }

    #[test]
    fn the_shortstat_follower_lets_a_loading_read_go() {
        use std::task::{Context, Poll, Waker};
        let mut cx = Context::from_waker(Waker::noop());
        let spec = || LogSpec::new(Vec::new(), Vec::new(), Vec::new());

        let (_tick, mut ticks) = watch::channel(0u64);
        let read = LogRead::new(spec(), Generation::ZERO);
        let cancel = read.cancel.clone();
        let weak = Arc::downgrade(&read);
        let mut waiting = Box::pin(completed(&weak, &mut ticks));
        assert!(
            waiting.as_mut().poll(&mut cx).is_pending(),
            "it waits for the read"
        );
        drop(read);
        assert!(
            cancel.is_cancelled(),
            "nothing but the log's state holds a loading read: its git stops"
        );
        assert_eq!(
            waiting.as_mut().poll(&mut cx),
            Poll::Ready(false),
            "a read let go never completes"
        );

        let (tick, mut ticks) = watch::channel(0u64);
        let read = LogRead::new(spec(), Generation::ZERO);
        let weak = Arc::downgrade(&read);
        let mut waiting = Box::pin(completed(&weak, &mut ticks));
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
        tick.send_modify(|n| *n += 1);
        assert_eq!(
            waiting.as_mut().poll(&mut cx),
            Poll::Ready(false),
            "a newer read ends the wait"
        );

        let (_tick, mut ticks) = watch::channel(0u64);
        let mut waiting = Box::pin(completed(&weak, &mut ticks));
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
        read.end(None);
        assert_eq!(
            waiting.as_mut().poll(&mut cx),
            Poll::Ready(true),
            "a complete read is complete"
        );
    }
}
