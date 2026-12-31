// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Bisect commands and status sections. `BISECT_LOG` also detects bisects started outside ned.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ned_base::CancelToken;
use ned_core::command::{ArgSpec, ArgValue, Args, Initial};
use ned_core::prompt::{Asker, SHELL_MAP, ask, ask_with_map};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::TaskScope;
use ned_core::section::{SectionSpec, SectionWriter};
use ned_core::{AsyncCx, CmdError, CmdResult, Editor, Invocation};
use ned_git::cli::Invocation as GitInvocation;
use ned_git::parse::log::LogEntry;
use ned_git::parse::sequencer::SequenceKind;
use ned_git::repo::class::Classes;
use ned_git::{NetworkOp, RepoHandle, RepoSnapshot, WriteOutcome};
use ned_platform::fs::RemoveOpts;
use ned_proc::ChildContext;
use parking_lot::Mutex;
use rustc_hash::FxHashMap;
use tokio_util::bytes::Bytes;

use crate::extras::child_var;
use crate::menus::{self, args_of, confirm, read_git, repository, run_git};
use crate::sections::{self, Faces, SectionData, What};
use crate::suffixes::{arg_value, region_commits, register};
use crate::{remote, revision, status};

const MENU: &str = "git.bisect";

/// A step can check out commits and move `refs/bisect/*`.
const BISECT: Classes = Classes::INDEX.union(Classes::WORKTREE).union(Classes::REFS);

const OUTPUT_FILE: &str = "BISECT_CMD_OUTPUT";

const RUN_HISTORY: &str = "git-bisect-run";

const NO_OUTPUT: [&str; 4] = [
    "Bisecting: (no saved bisect output)",
    "It appears you have invoked \"git bisect\" from a shell.",
    "There is nothing wrong with that, we just cannot display",
    "anything useful here.  Consult the shell output instead.",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestCommit {
    pub hash: String,
    /// Its refs, as `--decorate=full` names them.
    pub refs: Vec<String>,
    pub subject: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogStep {
    pub heading: String,
    /// The marked commits: hash, `bad:`/`good:`/`skip:`, subject.
    pub marks: Vec<(String, String, String)>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BisectRead {
    pub output: Vec<String>,
    pub rest: Vec<RestCommit>,
    pub log: Vec<LogStep>,
}

#[derive(Clone, Default)]
pub struct BisectSections(Arc<Mutex<Shown>>);

#[derive(Clone, Default)]
struct Shown {
    /// Whether `BISECT_LOG` existed when it was last looked for.
    logged: bool,
    read: Option<Arc<BisectRead>>,
    unsaved: Option<Bytes>,
    begun: u64,
    shown: u64,
}

/// The sections and `--first-parent` flag are keyed by Git directory.
#[derive(Default)]
struct Bisects(FxHashMap<PathBuf, (BisectSections, bool)>);

pub fn sections_of(ed: &mut Editor, repo: &RepoHandle) -> BisectSections {
    let git_dir = repo.paths().git_dir.clone();
    ed.ext
        .get_or_default::<Bisects>()
        .0
        .entry(git_dir)
        .or_default()
        .0
        .clone()
}

/// Another sequence can mask a running bisect in the snapshot. `BISECT_LOG` settles that case.
fn bisecting(snapshot: &RepoSnapshot, logged: bool) -> bool {
    match snapshot.sequence.as_ref().as_ref().map(|s| s.kind) {
        Some(SequenceKind::Bisect) => true,
        Some(_) => logged,
        None => false,
    }
}

impl BisectSections {
    pub fn write(&self, w: &mut SectionWriter, faces: &Faces, snapshot: &Arc<RepoSnapshot>) {
        let (logged, read) = {
            let shown = self.0.lock();
            (shown.logged, shown.read.clone())
        };
        if !bisecting(snapshot, logged) {
            return;
        }
        if let Some(read) = read {
            write_output(w, faces, snapshot, &read.output);
            write_rest(w, faces, snapshot, &read.rest);
            write_log(w, faces, snapshot, &read.log);
        } else {
            w.line("Bisecting", Some(faces.heading));
            w.line("", None);
        }
    }

    /// When the bisect ends, invalidate reads still in flight.
    fn set_logged(&self, logged: bool) -> bool {
        let mut shown = self.0.lock();
        let changed = shown.logged != logged || (!logged && shown.read.is_some());
        shown.logged = logged;
        if !logged {
            shown.read = None;
            shown.unsaved = None;
            shown.begun += 1;
            shown.shown = shown.begun;
        }
        changed
    }

    fn begin_read(&self) -> u64 {
        let mut shown = self.0.lock();
        shown.begun += 1;
        shown.begun
    }

    /// An older read may finish after newer output is already visible.
    fn set_read(&self, number: u64, read: BisectRead) -> bool {
        let mut shown = self.0.lock();
        if number < shown.shown {
            return false;
        }
        shown.shown = number;
        shown.logged = true;
        shown.read = Some(Arc::new(read));
        true
    }

    fn set_unsaved(&self, output: Option<Bytes>) {
        self.0.lock().unsaved = output;
    }

    fn unsaved(&self) -> Option<Bytes> {
        self.0.lock().unsaved.clone()
    }
}

/// Newer Git quotes the term, which can also be a custom name.
fn first_bad(line: &str) -> Option<&str> {
    let (hash, term) = line.split_once(" is the first ")?;
    let term = term.strip_suffix(" commit")?;
    (!term.is_empty() && is_full_hash(hash)).then_some(hash)
}

fn is_full_hash(hash: &str) -> bool {
    hash.len() >= 40 && hash.bytes().all(|b| b.is_ascii_hexdigit())
}

fn log_first_bad(line: &str) -> Option<String> {
    let (term, rest) = line.strip_prefix("# first ")?.split_once(" commit: [")?;
    let (hash, _) = rest.split_once(']')?;
    is_full_hash(hash).then(|| format!("{hash} is the first {term} commit"))
}

fn commit_section(
    w: &mut SectionWriter,
    snapshot: &Arc<RepoSnapshot>,
    hash: &str,
    line: impl FnOnce(&mut SectionWriter),
) {
    let rev: Arc<str> = Arc::from(hash);
    let spec = SectionSpec::new("commit", hash).item(SectionData::item(snapshot, What::Commit(rev)));
    w.section_with(spec, line);
}

fn write_output(w: &mut SectionWriter, faces: &Faces, snapshot: &Arc<RepoSnapshot>, output: &[String]) {
    let lines: Vec<&str> = if output.is_empty() {
        NO_OUTPUT.to_vec()
    } else {
        output.iter().map(String::as_str).collect()
    };
    let bad = lines
        .iter()
        .enumerate()
        .find_map(|(i, &line)| first_bad(line).map(|hash| (i, hash)));
    let body = |w: &mut SectionWriter, skip: Option<usize>| {
        for (i, line) in lines.iter().enumerate() {
            if Some(i) != skip {
                w.line(line, None);
            }
        }
    };
    match bad {
        Some((i, hash)) => commit_section(w, snapshot, hash, |w| {
            w.heading(lines[i], Some(faces.heading));
            body(w, Some(i));
        }),
        None => {
            w.section("bisect-output", "", |w| {
                w.heading(lines[0], Some(faces.heading));
                body(w, Some(0));
            });
        }
    }
    w.line("", None);
}

fn write_rest(w: &mut SectionWriter, faces: &Faces, snapshot: &Arc<RepoSnapshot>, rest: &[RestCommit]) {
    w.section("bisect-view", "", |w| {
        sections::counted_heading(w, faces, "Bisect Rest", rest.len());
        for commit in rest {
            let entry = LogEntry {
                refs: commit.refs.clone(),
                ..LogEntry::default()
            };
            commit_section(w, snapshot, &commit.hash, |w| {
                w.insert(&commit.hash, Some(faces.hash));
                for (name, face) in status::decorations(&entry, faces) {
                    w.insert(" ", None);
                    w.insert(name, Some(face));
                }
                w.insert(" ", None);
                status::write_subject(w, &commit.subject, faces);
                w.heading("", None);
            });
        }
    });
}

fn write_log(w: &mut SectionWriter, faces: &Faces, snapshot: &Arc<RepoSnapshot>, log: &[LogStep]) {
    w.section("bisect-log", "", |w| {
        sections::counted_heading(w, faces, "Bisect Log", log.len());
        for step in log {
            w.section("bisect-item", &step.heading, |w| {
                w.heading(&step.heading, Some(faces.keyword));
                for (hash, mark, subject) in &step.marks {
                    let short = status::short_oid(hash);
                    commit_section(w, snapshot, hash, |w| {
                        w.insert(short, Some(faces.hash));
                        w.insert(" ", None);
                        w.insert(mark, Some(faces.keyword));
                        w.insert(" ", None);
                        w.heading(subject, None);
                    });
                }
                if !step.marks.is_empty() {
                    w.line("", None);
                }
            });
        }
        w.line("", None);
    });
}

/// The commits of `git bisect visualize git log --format=%h%x00%D%x00%s --decorate=full`.
pub fn parse_rest(out: &str) -> Vec<RestCommit> {
    out.lines()
        .filter_map(|line| {
            let mut fields = line.splitn(3, '\0');
            let hash = fields.next()?.trim();
            let refs = fields.next()?;
            let subject = fields.next().unwrap_or_default();
            (!hash.is_empty()).then(|| RestCommit {
                hash: hash.to_owned(),
                refs: refs
                    .split(", ")
                    .filter(|r| !r.is_empty())
                    .map(str::to_owned)
                    .collect(),
                subject: subject.to_owned(),
            })
        })
        .collect()
}

fn mark(line: &str) -> Option<(String, String, String)> {
    let rest = line.strip_prefix("# ")?;
    let (label, rest) = rest.split_once(' ')?;
    if !label.ends_with(':') {
        return None;
    }
    let rest = rest.strip_prefix('[')?;
    let (hash, subject) = rest.split_once("] ")?;
    Some((hash.to_owned(), label.to_owned(), subject.to_owned()))
}

/// Git lists the marked commits before the command that marked them.
pub fn parse_log(out: &str) -> Vec<LogStep> {
    let mut steps = Vec::new();
    let mut marks = Vec::new();
    for line in out.lines() {
        if line.starts_with("git bisect ") {
            steps.push(LogStep {
                heading: line.to_owned(),
                marks: std::mem::take(&mut marks),
            });
        } else if let Some(heading) = log_first_bad(line) {
            steps.push(LogStep {
                heading,
                marks: Vec::new(),
            });
        } else if !line.starts_with("# status:")
            && let Some(m) = mark(line)
        {
            marks.push(m);
        }
    }
    steps
}

async fn in_progress(core: &AsyncCx, repo: &RepoHandle) -> bool {
    let vfs = Arc::clone(&core.services().vfs);
    vfs.stat(&repo.paths().git_dir.join("BISECT_LOG")).await.is_ok()
}

fn first_parent(ed: &Editor, repo: &RepoHandle) -> bool {
    ed.ext
        .get::<Bisects>()
        .and_then(|b| b.0.get(&repo.paths().git_dir))
        .is_some_and(|(_, first)| *first)
}

async fn look(core: &AsyncCx, repo: &RepoHandle) -> Result<(bool, bool), CmdError> {
    let logged = in_progress(core, repo).await;
    let changed = core.update(|cx| sections_of(cx.editor(), repo).set_logged(logged))?;
    Ok((logged, changed))
}

async fn refresh(core: &AsyncCx, repo: &RepoHandle, latest: Option<Bytes>) -> CmdResult {
    let (logged, changed) = look(core, repo).await?;
    if !logged {
        if changed {
            core.update(|cx| sections::request_renders(cx.editor(), repo))?;
        }
        return Ok(());
    }
    let shown = core.update(|cx| sections_of(cx.editor(), repo))?;
    let number = shown.begin_read();
    let bytes = match latest.or_else(|| shown.unsaved()) {
        Some(bytes) => bytes,
        None => core
            .services()
            .vfs
            .read(&repo.paths().git_dir.join(OUTPUT_FILE))
            .await
            .unwrap_or_default(),
    };
    let output = String::from_utf8_lossy(&bytes)
        .lines()
        .map(str::to_owned)
        .collect();
    let first = core.read(|r| first_parent(r.editor(), repo))?;
    let mut visualize = vec![
        "bisect",
        "visualize",
        "git",
        "log",
        "--format=%h%x00%D%x00%s",
        "--decorate=full",
    ];
    if first {
        visualize.push("--first-parent");
    }
    let rest = read_git(repo, &visualize).await.unwrap_or_default();
    let log = read_git(repo, &["bisect", "log"]).await.unwrap_or_default();
    let read = BisectRead {
        output,
        rest: parse_rest(&rest),
        log: parse_log(&log),
    };
    core.update(|cx| {
        if shown.set_read(number, read) {
            sections::request_renders(cx.editor(), repo);
        }
    })?;
    Ok(())
}

fn set_first_parent(ed: &mut Editor, repo: &RepoHandle, first: bool) {
    let git_dir = repo.paths().git_dir.clone();
    ed.ext.get_or_default::<Bisects>().0.entry(git_dir).or_default().1 = first;
}

async fn keep_output(core: &AsyncCx, repo: &RepoHandle, output: Bytes) -> CmdResult {
    let vfs = Arc::clone(&core.services().vfs);
    let file = repo.paths().git_dir.join(OUTPUT_FILE);
    let request = ned_core::files::save::request(core, ned_platform::fs::Expect::Any)?;
    vfs.save(&file, output, &request)
        .await
        .map(drop)
        .map_err(|err| CmdError::user(format!("Cannot keep the bisect output: {err}")))
}

async fn bisect(core: &AsyncCx, repo: &RepoHandle, args: &[String]) -> CmdResult {
    core.update(|cx| cx.editor().message("Bisecting..."))?;
    let mut argv = vec!["bisect".to_owned()];
    argv.extend(args.iter().cloned());
    let ran = run_git(core, repo, BISECT, &argv).await;
    finish(core, repo, ran).await?;
    core.update(|cx| cx.editor().message("Bisecting...done"))?;
    Ok(())
}

/// The network job lets the user stop the script and its children. Git may check out commits.
async fn bisect_script(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    shell: &str,
    line: &str,
) -> CmdResult {
    core.update(|cx| cx.editor().message("Bisecting..."))?;
    let argv = ["bisect", "run", shell, "-c", line].map(OsString::from).to_vec();
    let ran = remote::network_outcome(core, inv, repo, NetworkOp::user_command(BISECT, argv)).await;
    finish(core, repo, ran).await
}

/// Git may have advanced even when saving its output fails, so the sections show the latest
/// output from memory, now and on later reads until a save succeeds.
async fn finish(core: &AsyncCx, repo: &RepoHandle, ran: Result<WriteOutcome, CmdError>) -> CmdResult {
    let (latest, result) = match ran {
        Ok(outcome) => {
            let output = whole_output(&outcome);
            let saved = keep_output(core, repo, output.clone()).await;
            let unsaved = saved.is_err().then(|| output.clone());
            core.update(|cx| sections_of(cx.editor(), repo).set_unsaved(unsaved))?;
            (Some(output), saved)
        }
        Err(err) => (None, Err(err)),
    };
    refresh(core, repo, latest).await?;
    result
}

fn whole_output(outcome: &WriteOutcome) -> Bytes {
    let mut output = outcome.output.stdout.to_vec();
    output.extend_from_slice(&outcome.output.stderr);
    Bytes::from(output)
}

async fn step(core: &AsyncCx, inv: &Invocation, args: &[String]) -> CmdResult {
    let repo = repository(core, inv).await?;
    if !in_progress(core, &repo).await {
        return Err(CmdError::user("Not bisecting"));
    }
    bisect(core, &repo, args).await
}

/// The bisect's terms: the new (bad) and the old (good) one.
async fn terms(core: &AsyncCx, repo: &RepoHandle) -> (String, String) {
    let vfs = Arc::clone(&core.services().vfs);
    let read = vfs.read(&repo.paths().git_dir.join("BISECT_TERMS")).await;
    let text = read
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default();
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let new = lines.next().unwrap_or("bad").to_owned();
    let old = lines.next().unwrap_or("good").to_owned();
    (new, old)
}

async fn is_ancestor(repo: &RepoHandle, a: &str, b: &str, cancel: &CancelToken) -> Result<bool, CmdError> {
    menus::git_test(repo, &["merge-base", "--is-ancestor", a, b], cancel).await
}

async fn start_args(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
) -> Result<(String, String, Vec<String>), CmdError> {
    let args = args_of(core, inv, MENU)?;
    let region = core.update(|cx| region_commits(cx, inv))?;
    if let (Some(first), Some(last)) = (region.first(), region.last())
        && region.len() > 1
    {
        if is_ancestor(repo, first, last, &inv.cancel).await? {
            return Ok((last.to_string(), first.to_string(), args));
        }
        if is_ancestor(repo, last, first, &inv.cancel).await? {
            return Ok((first.to_string(), last.to_string(), args));
        }
    }
    let default = repo.snapshot().head.full_name();
    let new_term = arg_value(&args, "--term-new=").unwrap_or("bad");
    let prompt = format!("Start bisect with {new_term} revision: ");
    let bad = revision::read_rev(core, inv, repo, &prompt, default.as_deref()).await?;
    let old_term = arg_value(&args, "--term-old=").unwrap_or("Good");
    let good = revision::read_rev(core, inv, repo, &format!("{old_term} revision: "), None).await?;
    Ok((bad.to_string(), good.to_string(), args))
}

async fn assert_startable(
    repo: &RepoHandle,
    bad: &str,
    good: &str,
    args: &[String],
    cancel: &CancelToken,
) -> CmdResult {
    let base = repo
        .run(GitInvocation::read(["merge-base", bad, good]), cancel.clone())
        .await
        .map_err(sections::git_error)?;
    if !base.success() {
        let old = arg_value(args, "--term-old=").unwrap_or("Good");
        let new = arg_value(args, "--term-new=").unwrap_or("bad");
        return Err(CmdError::user(format!(
            "{old} `{good}' or merge-base has to be an ancestor of {new} `{bad}'"
        )));
    }
    if args.iter().any(|a| a == "--no-checkout") {
        return Ok(());
    }
    if !menus::git_test(repo, &["diff", "--cached", "--quiet", "HEAD", "--"], cancel).await?
        || crate::safety::has_unstaged(repo, cancel).await?
    {
        return Err(CmdError::user("Cannot bisect with uncommitted changes"));
    }
    Ok(())
}

fn start_argv(args: &[String], bad: &str, good: &str) -> Vec<String> {
    let mut argv = vec!["start".to_owned()];
    argv.extend(args.iter().cloned());
    argv.push(bad.to_owned());
    argv.push(good.to_owned());
    argv
}

async fn bisect_menu(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let (logged, _) = look(&core, &repo).await?;
    if logged {
        let reader = core.clone();
        core.spawn(TaskScope::Detached, "git-bisect-read", async move {
            // Keep the last sections on failure. The next step reads again.
            drop(refresh(&reader, &repo, None).await);
        });
    }
    menus::open(&core, &inv, MENU).await
}

async fn bisect_start(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    if in_progress(&core, &repo).await {
        return Err(CmdError::user("Already bisecting"));
    }
    let (bad, good, args) = start_args(&core, &inv, &repo).await?;
    assert_startable(&repo, &bad, &good, &args, &inv.cancel).await?;
    let first = args.iter().any(|a| a == "--first-parent");
    core.update(|cx| set_first_parent(cx.editor(), &repo, first))?;
    bisect(&core, &repo, &start_argv(&args, &bad, &good)).await
}

async fn bisect_bad(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let (new, _) = terms(&core, &repo).await;
    step(&core, &inv, &[new]).await
}

async fn bisect_good(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let (_, old) = terms(&core, &repo).await;
    step(&core, &inv, &[old]).await
}

async fn bisect_mark(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let ((new, old), candidate) = futures_util::join!(
        terms(&core, &repo),
        crate::safety::commit_with_cancel(&repo, "BISECT_HEAD", &inv.cancel)
    );
    let candidate = candidate?;
    let target = match &candidate {
        Some(oid) => format!("BISECT_HEAD ({})", ned_core::compare::base::short_rev(oid)),
        None => "HEAD".to_owned(),
    };
    let prompt = format!("Mark {target} as {new} ([n]ew) or {old} ([o]ld) ");
    let term = match ask(&core, Asker::of(&inv), &ArgSpec::Char, Some(&prompt)).await? {
        ArgValue::Char('n') => new,
        ArgValue::Char('o') => old,
        _ => return Err(CmdError::user("Abort")),
    };
    let mut args = vec![term];
    args.extend(candidate);
    step(&core, &inv, &args).await
}

async fn bisect_skip(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    step(&core, &inv, &["skip".to_owned()]).await
}

async fn bisect_reset(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    if !confirm(&core, &inv, "Reset bisect? ").await? {
        return Err(CmdError::user("Abort"));
    }
    run_git(&core, &repo, BISECT, &["bisect", "reset"]).await?;
    let vfs = Arc::clone(&core.services().vfs);
    // A missing output file is not an error.
    drop(
        vfs.remove(&repo.paths().git_dir.join(OUTPUT_FILE), RemoveOpts::default())
            .await,
    );
    core.update(|cx| set_first_parent(cx.editor(), &repo, false))?;
    refresh(&core, &repo, None).await
}

fn shell(top: &Path, local: impl FnOnce() -> Option<OsString>) -> OsString {
    // The local SHELL path may not exist on the remote host.
    if ned_git::remote::is_remote(top) {
        return "/bin/sh".into();
    }
    local().unwrap_or_else(|| OsString::from("/bin/sh"))
}

async fn bisect_run(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let start = if in_progress(&core, &repo).await {
        None
    } else {
        Some(start_args(&core, &inv, &repo).await?)
    };
    let spec = ArgSpec::Text {
        prompt: Arc::from("Bisect shell command: "),
        history: Some(Arc::from(RUN_HISTORY)),
        initial: Initial::Empty,
    };
    let line = match ask_with_map(&core, Asker::of(&inv), &spec, None, SHELL_MAP).await? {
        ArgValue::Text(text) => text.to_string(),
        _ => String::new(),
    };
    if line.trim().is_empty() {
        return Err(CmdError::user("No command given"));
    }
    if let Some((bad, good, args)) = start {
        assert_startable(&repo, &bad, &good, &args, &inv.cancel).await?;
        let first = args.iter().any(|a| a == "--first-parent");
        core.update(|cx| set_first_parent(cx.editor(), &repo, first))?;
        bisect(&core, &repo, &start_argv(&args, &bad, &good)).await?;
    }
    let shell = shell(&repo.paths().worktree, || {
        child_var(&core, ChildContext::Git, "SHELL")
    });
    bisect_script(&core, &inv, &repo, &shell.to_string_lossy(), &line).await
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    register(
        reg,
        &[
            (
                "git.bisect",
                "Show the bisect menu: find the commit that introduced a bug.",
                |c, i, a| Box::pin(bisect_menu(c, i, a)),
            ),
            (
                "git.bisect_start",
                "Start a bisect from a bad and a good revision. The revision defaults to the ref or commit at point.",
                |c, i, a| Box::pin(bisect_start(c, i, a)),
            ),
            (
                "git.bisect_run",
                "Bisect by running a shell command on each commit; starts the bisect first when none runs.",
                |c, i, a| Box::pin(bisect_run(c, i, a)),
            ),
            (
                "git.bisect_bad",
                "Mark the current commit as bad (it has the bug).",
                |c, i, a| Box::pin(bisect_bad(c, i, a)),
            ),
            (
                "git.bisect_good",
                "Mark the current commit as good (it has not the bug).",
                |c, i, a| Box::pin(bisect_good(c, i, a)),
            ),
            (
                "git.bisect_mark",
                "Mark the current commit with one of the bisect's terms.",
                |c, i, a| Box::pin(bisect_mark(c, i, a)),
            ),
            (
                "git.bisect_skip",
                "Skip the current commit: let git choose another one to test.",
                |c, i, a| Box::pin(bisect_skip(c, i, a)),
            ),
            (
                "git.bisect_reset",
                "End the bisect after asking, returning to where it started.",
                |c, i, a| Box::pin(bisect_reset(c, i, a)),
            ),
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bisect_only_uses_the_local_shell_in_a_local_worktree() {
        let local = || Some(OsString::from("/opt/bin/fish"));
        assert_eq!(shell(Path::new("/ssh:h:/repo"), local), "/bin/sh");
        assert_eq!(shell(Path::new("/repo"), local), "/opt/bin/fish");
        assert_eq!(shell(Path::new("/repo"), || None), "/bin/sh");
    }

    #[test]
    fn a_read_begun_before_the_bisect_ended_is_dropped() {
        let read = BisectRead {
            output: vec!["the ended bisect's step".to_owned()],
            rest: Vec::new(),
            log: Vec::new(),
        };
        let sections = BisectSections::default();
        sections.set_logged(true);
        let before = sections.begin_read();
        sections.set_logged(false);
        assert!(!sections.set_read(before, read.clone()));
        let shown = sections.0.lock().clone();
        assert!(!shown.logged && shown.read.is_none());
        let next = sections.begin_read();
        assert!(sections.set_read(next, read), "a read begun after it shows");
    }
}
