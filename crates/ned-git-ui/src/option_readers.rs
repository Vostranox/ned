// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Completion for Git menu arguments. The prompt opens before any repository reads.
//! A missing tool, unborn branch or stale revision leaves the prompt usable as text.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::{OptionFuture, join, join_all, join3};
use ned_base::{BatchLimits, CancelToken, Prio};
use ned_complete::session::{PickerContext, PickerDef, SessionSpec, SortOrder, define_picker};
use ned_complete::source::fixed::StaticSource;
use ned_complete::source::{Candidate, CandidateBatch, CandidateSink, Category, Source, SourceRequest};
use ned_core::command::args::Initial;
use ned_core::command::{ArgSpec, ArgValue, MANY_SEPARATOR, SourceSpec};
use ned_core::menu;
use ned_core::prompt::{Asker, SHELL_MAP, ask_with_map, history};
use ned_core::redisplay::modeline::RunningActivity;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::PendingMenuInput;
use ned_core::value::Value;
use ned_core::{AsyncCx, CmdError, CmdResult, Cx, Editor, TaskScope};
use ned_git::RepoHandle;
use ned_git::cli::{Input, Invocation};
use ned_proc::{Capture, ChildContext, JobIo, JobSpec, KillPolicy, Owner, Session};
use tokio_util::bytes::Bytes;

use crate::stash::Untracked;
use crate::{listing::Listing, pickers, point::AtPoint, refs, revision, sections};

#[derive(Clone, Copy)]
enum Reader {
    People,
    Authors,
    Revisions,
    PatchBase,
    Range,
    Notes,
    Files,
    Mergetools,
    SigningKeys,
}

impl Reader {
    fn name(self) -> &'static str {
        match self {
            Self::People => pickers::PEOPLE,
            Self::Authors => "git-log-authors",
            Self::Revisions | Self::PatchBase | Self::Range => ned_core::compare::base::REVISIONS,
            Self::Notes => "git-notes",
            Self::Files => "git-files",
            Self::Mergetools => "git-mergetools",
            Self::SigningKeys => "git-signing-keys",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::People | Self::Authors => "Git authors",
            Self::Revisions | Self::PatchBase | Self::Range => "Git revisions",
            Self::Notes => "Git notes refs",
            Self::Files => "Git files",
            Self::Mergetools => "Git merge tools",
            Self::SigningKeys => "GPG signing keys",
        }
    }

    fn build(self, ed: &mut Editor, ctx: &PickerContext) -> SessionSpec {
        // Only a Git view identifies its repository. A file may be in an unopened nested worktree.
        let repo = sections::ui_buffer(ed, ctx.buffer).map(|ui| ui.repo().clone());
        let reader = if matches!(self, Self::Revisions) {
            match menu::top(ed).and_then(|m| m.reading()).map(|o| &*o.arg) {
                Some("--base=") => Self::PatchBase,
                Some("--range-diff=") => Self::Range,
                _ => self,
            }
        } else {
            self
        };
        let point = match self {
            Self::Revisions | Self::Files => AtPoint::in_view(ed, ctx.buffer, ctx.view),
            _ => AtPoint::default(),
        };
        let source = Options {
            reader,
            repo,
            point: Rc::new(point),
            untracked: menu::top(ed)
                .filter(|m| matches!(reader, Self::Files) && &*m.spec.name == "git.stash_push")
                .map(|m| Untracked::of(&m.args))
                .unwrap_or(Untracked::Skip),
        };
        let mut spec = SessionSpec {
            sort: SortOrder::Store,
            prefer_input: match reader {
                Reader::Revisions | Reader::PatchBase => Some(revision::commit_expression),
                // An omitted right endpoint means HEAD.
                Reader::Range => Some(|field| field.is_empty() || revision::commit_expression(field)),
                _ => None,
            },
            ..SessionSpec::new(format!("{}: ", self.label()), Rc::new(source))
        };
        if matches!(reader, Self::Authors)
            && let Some(menu) = menu::top(ed)
            && let Some(option) = menu.reading()
        {
            let values = option.values(&menu.args);
            let fields: Vec<_> = values.iter().map(|v| v.replace(',', r"\,")).collect();
            spec.initial = Initial::Text(fields.join(",").into());
        }
        spec
    }
}

pub(super) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    for reader in [
        Reader::People,
        Reader::Authors,
        Reader::Revisions,
        Reader::Notes,
        Reader::Files,
        Reader::Mergetools,
        Reader::SigningKeys,
    ] {
        define_picker(
            reg,
            PickerDef {
                name: Arc::from(reader.name()),
                build: Rc::new(move |cx, ctx| Ok(reader.build(cx.editor(), ctx))),
            },
        )?;
    }
    for (name, label, choices) in [
        (
            "git-ref-sort",
            "Sort",
            &["-committerdate", "-authordate", "committerdate", "authordate"][..],
        ),
        ("git-clone-filter", "Filter", &["blob:none", "tree:0"][..]),
        ("git-push-option", "Push option", &["skip-ci", "ci.skip"][..]),
    ] {
        define_picker(
            reg,
            PickerDef {
                name: Arc::from(name),
                build: Rc::new(move |_, _| {
                    let rows = choices.iter().copied().map(Candidate::new).collect();
                    let source = StaticSource::new(name, Category::Text, rows);
                    Ok(SessionSpec {
                        sort: SortOrder::Store,
                        ..SessionSpec::new(format!("{label}: "), Rc::new(source))
                    })
                }),
            },
        )?;
    }
    menu::engine::define_reader(reg, Reader::Authors.name(), |core, inv, prompt| {
        Box::pin(async move {
            let spec = ArgSpec::Choose {
                prompt,
                source: SourceSpec::Named(Reader::Authors.name().into()),
            };
            let answer = ned_core::prompt::ask(&core, Asker::of(&inv), &spec, None).await?;
            let ArgValue::Text(text) = answer else {
                return Ok(answer);
            };
            let mut start = 0;
            let mut values = Vec::new();
            for end in author_separators(&text).chain(std::iter::once(text.len())) {
                let field = text[start..end].trim();
                if !field.is_empty() {
                    values.push(Value::Str(field.replace(r"\,", ",").into()));
                }
                start = end + 1;
            }
            Ok(ArgValue::Value(Value::List(values.into())))
        })
    });
    menu::engine::define_reader(reg, "shell-command", |core, inv, prompt| {
        Box::pin(async move {
            let spec = ArgSpec::Text {
                prompt,
                history: Some(Arc::from("shell-command")),
                initial: Initial::Empty,
            };
            ask_with_map(&core, Asker::of(&inv), &spec, None, SHELL_MAP).await
        })
    });
    menu::engine::define_reader(reg, "git-prefixes", |core, inv, prompt| {
        Box::pin(async move {
            let input = core.update(|cx| PendingMenuInput::begin(cx, &inv))?;
            let repo = crate::menus::read_choices(
                &core,
                &inv,
                &input,
                "Finding the subtree repository".to_owned(),
                crate::menus::current_repository(&core, &inv),
            )
            .await?;
            input.opened();
            let prefix = crate::subtree::read_prefix(&core, &inv, &repo, &prompt).await?;
            Ok(ArgValue::Text(prefix.into()))
        })
    });
    menu::engine::define_reader(reg, "directory", |core, inv, prompt| {
        Box::pin(async move {
            crate::suffixes::read_path(&core, &inv, &prompt, false, true)
                .await
                .map(ArgValue::Path)
        })
    });
    menu::engine::define_reader(reg, "existing-directory", |core, inv, prompt| {
        Box::pin(async move {
            crate::suffixes::read_path(&core, &inv, &prompt, true, true)
                .await
                .map(ArgValue::Path)
        })
    });
    Ok(())
}

fn author_separators(input: &str) -> impl DoubleEndedIterator<Item = usize> {
    input
        .match_indices(MANY_SEPARATOR)
        .filter_map(|(at, _)| (!input[..at].ends_with('\\')).then_some(at))
}

// Only completed people are literals. Git takes typed author filters as basic regular expressions.
fn author_pattern(person: &str) -> String {
    let mut pattern = String::new();
    for c in person.chars() {
        if r"\.^$*[,".contains(c) {
            pattern.push('\\');
        }
        pattern.push(c);
    }
    pattern
}

#[derive(Clone)]
struct Options {
    reader: Reader,
    repo: Option<RepoHandle>,
    point: Rc<AtPoint>,
    untracked: Untracked,
}

impl Source for Options {
    fn name(&self) -> &str {
        self.reader.name()
    }

    fn category(&self) -> Category {
        match self.reader {
            Reader::Files => Category::File,
            _ => Category::Text,
        }
    }

    fn first_is_default(&self) -> bool {
        matches!(
            self.reader,
            Reader::Revisions | Reader::PatchBase | Reader::Range | Reader::Files
        )
    }

    fn description_delimiter(&self) -> Option<char> {
        matches!(
            self.reader,
            Reader::Revisions | Reader::PatchBase | Reader::Range | Reader::SigningKeys
        )
        .then_some(' ')
    }

    fn field_start(&self, input: &str) -> usize {
        if matches!(self.reader, Reader::Authors) {
            return author_separators(input).next_back().map_or(0, |at| at + 1);
        }
        if matches!(self.reader, Reader::Range) {
            // Searching from the right also consumes the third dot of a symmetric difference.
            return input.rfind("..").map_or(0, |at| at + 2);
        }
        0
    }

    fn streams_rows(&self) -> bool {
        matches!(
            self.reader,
            Reader::Revisions
                | Reader::PatchBase
                | Reader::Range
                | Reader::Files
                | Reader::People
                | Reader::Authors
                | Reader::Notes
        )
    }

    fn start(&self, cx: &mut Cx<'_>, req: SourceRequest, sink: CandidateSink) -> Result<(), CmdError> {
        let options = self.clone();
        cx.spawn(TaskScope::Detached, self.reader.name(), move |core| {
            Box::pin(async move {
                let _activity = req.picker.and_then(|_| {
                    let label = format!("Listing {}", options.reader.label());
                    RunningActivity::begin(&core, "git-options", label).ok()
                });
                options.list(&core, req, &sink).await;
                sink.close();
            })
        });
        Ok(())
    }
}

impl Options {
    async fn list(self, core: &AsyncCx, req: SourceRequest, sink: &CandidateSink) {
        let cancel = req.cancel;
        let repo = match self.repo {
            Some(repo) => repo,
            None => match ned_core::command::cancellable(&cancel, sections::repo(core, &req.dir)).await {
                Ok(Ok(repo)) => repo,
                _ => return,
            },
        };
        if cancel.is_cancelled() {
            return;
        }
        let reader = self.reader;
        let (args, separator): (&[&str], u8) = match reader {
            Reader::Revisions | Reader::PatchBase | Reader::Range => {
                if let Some(id) = req.picker {
                    let _ = core.update(|cx| {
                        let recent = targets_key(&repo);
                        ned_complete::session::set_history(cx, id, history_key(&repo), Some(recent));
                    });
                }
                let point = self
                    .point
                    .full_ref()
                    .or_else(|| self.point.revision().map(str::to_owned));
                revisions(
                    core,
                    &repo,
                    point,
                    matches!(reader, Reader::PatchBase),
                    cancel,
                    sink,
                )
                .await;
                return;
            }
            Reader::People | Reader::Authors => (&["shortlog", "-n", "-s", "-e", "HEAD"], b'\n'),
            Reader::Notes => (&["for-each-ref", "--format=%(refname)", "refs/notes"], b'\n'),
            Reader::Files => (
                &[
                    "diff-index",
                    "-z",
                    "--name-only",
                    "--submodule=short",
                    "HEAD",
                    "--",
                ],
                0,
            ),
            Reader::Mergetools | Reader::SigningKeys => {
                let output = match reader {
                    Reader::SigningKeys => {
                        let top = &repo.paths().worktree;
                        let Ok(format) =
                            crate::menus::config_in(core, top, "gpg.format", cancel.clone()).await
                        else {
                            return;
                        };
                        if format.is_some_and(|f| !f.eq_ignore_ascii_case("openpgp")) {
                            return;
                        }
                        secret_keys(core, top, &cancel).await
                    }
                    _ => git(&repo, Invocation::read(["mergetool", "--tool-help"]), &cancel).await,
                };
                let rows = core
                    .services()
                    .cpu
                    .run(Prio::Interactive, cancel.clone(), move |_| {
                        let text = String::from_utf8_lossy(&output);
                        if matches!(reader, Reader::SigningKeys) {
                            signing_keys(&text)
                        } else {
                            mergetools(&text)
                        }
                    })
                    .await
                    .unwrap_or_default();
                send_rows(sink, &cancel, rows).await;
                return;
            }
        };
        let file = self.point.relative_file(&repo.paths().worktree);
        if let Some(file) = &file
            && !send_rows(sink, &cancel, vec![pickers::file_candidate(file.clone())]).await
        {
            return;
        }
        // Both file listings can publish rows as they arrive, after the path at point.
        let list = |args: &[&str]| {
            let file = file.clone();
            let listing = Listing::new(&repo, args, separator, cancel.clone());
            listing.candidates(core, sink, &cancel, move |records| match reader {
                Reader::People | Reader::Authors => {
                    let mut rows = pickers::parse_people(&String::from_utf8_lossy(&records.join(&b'\n')));
                    if matches!(reader, Reader::Authors) {
                        for row in &mut rows {
                            row.title = Some(Arc::clone(&row.text));
                            row.text = author_pattern(&row.text).into();
                        }
                    }
                    rows
                }
                Reader::Files => pickers::file_rows(records, file.as_ref()),
                _ => records
                    .iter()
                    .map(|r| Candidate::new(String::from_utf8_lossy(r).as_ref()))
                    .collect(),
            })
        };
        let _ = join(list(args), OptionFuture::from(self.untracked.listing().map(list))).await;
    }
}

async fn send_rows(sink: &CandidateSink, cancel: &CancelToken, rows: Vec<Candidate>) -> bool {
    if rows.len() <= BatchLimits::ITEMS.max_weight {
        return !cancel.is_cancelled() && (rows.is_empty() || sink.push(CandidateBatch(rows)).await.is_ok());
    }
    let mut rows = rows.into_iter();
    while rows.len() > 0 {
        if cancel.is_cancelled() {
            return false;
        }
        let batch = rows.by_ref().take(BatchLimits::ITEMS.max_weight).collect();
        if sink.push(CandidateBatch(batch)).await.is_err() {
            return false;
        }
    }
    true
}

async fn git(repo: &RepoHandle, invocation: Invocation, cancel: &CancelToken) -> Bytes {
    repo.run(invocation, cancel.clone())
        .await
        .and_then(|out| out.complete_stdout("git"))
        .unwrap_or_default()
}

/// Prompt navigation recalls answers, while the listing also includes commands without a prompt.
pub(crate) fn history_key(repo: &RepoHandle) -> Arc<str> {
    Arc::from(format!("git-revision:{}", repo.paths().common_dir.display()))
}

pub(crate) fn remember(cx: &mut Cx<'_>, repo: &RepoHandle, rev: &str) {
    history::add_once(cx, &targets_key(repo), rev);
}

pub(crate) fn targets_key(repo: &RepoHandle) -> Arc<str> {
    Arc::from(format!(
        "git-recent-revisions:{}",
        repo.paths().common_dir.display()
    ))
}

const HISTORY_MAX: usize = 64;
const REFLOG_MAX: usize = 64;
const LOG_MAX: usize = 256;
const PSEUDO_REFS: [&str; 5] = [
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "ORIG_HEAD",
    "MERGE_HEAD",
    "REBASE_HEAD",
];

/// Resolve in one pass. A missing pseudo-ref or expired history entry must not spoil the others.
/// Only full object names from Git ever go on the log command line.
async fn resolve(repo: &RepoHandle, names: &[String], cancel: &CancelToken) -> Vec<String> {
    let mut input = String::new();
    for name in names {
        if !name.is_empty() && !name.contains(['\n', '\r', '\0']) {
            input.push_str(name);
            if !name.starts_with(":/") {
                input.push_str("^{commit}");
            }
            input.push('\n');
        }
    }
    let invocation =
        Invocation::read(["cat-file", "--batch-check=%(objectname)"]).input(Input::Bytes(input.into()));
    let out = git(repo, invocation, cancel).await;
    resolved_ids(&String::from_utf8_lossy(&out))
}

fn resolved_ids(out: &str) -> Vec<String> {
    out.lines()
        .filter(|oid| revision::is_full_oid(oid))
        .map(str::to_owned)
        .collect()
}

pub(crate) fn resolving_revisions(core: &AsyncCx) -> Result<RunningActivity, CmdError> {
    RunningActivity::begin(core, "git-options", "Resolving Git revisions".to_owned())
}

/// Freeze symbolic targets before the command changes HEAD or moves a branch.
pub(crate) async fn remember_targets(
    core: &AsyncCx,
    repo: &RepoHandle,
    targets: &[String],
    cancel: &CancelToken,
) -> CmdResult {
    let targets = &targets[targets.len().saturating_sub(HISTORY_MAX)..];
    let resolved;
    let names = if targets.iter().all(|name| revision::is_full_oid(name)) {
        targets
    } else {
        let _activity = resolving_revisions(core)?;
        resolved = if targets.iter().any(|name| name.contains("..")) {
            // Keep the newest commits in the range. Insert oldest first, as for a log selection.
            let count = format!("--max-count={HISTORY_MAX}");
            let args = ["rev-list", &count, "--reverse", "--end-of-options"]
                .into_iter()
                .chain(targets.iter().map(String::as_str))
                .chain(["--"]);
            let out = git(repo, Invocation::read(args), cancel).await;
            resolved_ids(&String::from_utf8_lossy(&out))
        } else {
            resolve(repo, targets, cancel).await
        };
        &resolved
    };
    if cancel.is_cancelled() {
        return Err(CmdError::Cancelled);
    }
    core.update(|cx| {
        for name in names {
            remember(cx, repo, name);
        }
    })?;
    Ok(())
}

const FORMAT: &str = "--format=%H%x00%h%x00%s";

async fn referenced(repo: &RepoHandle, names: &[String], cancel: &CancelToken) -> Bytes {
    let ids = resolve(repo, names, cancel).await;
    if ids.is_empty() {
        return Bytes::new();
    }
    let args = ["log", "--no-walk=unsorted", "--no-show-signature", FORMAT]
        .into_iter()
        .chain(ids.iter().map(String::as_str))
        .chain(["--"]);
    git(repo, Invocation::read(args), cancel).await
}

/// Resolve only the files in this worktree. A bare name also resolves an ordinary branch or tag.
async fn pseudo_refs(core: &AsyncCx, repo: &RepoHandle) -> Vec<String> {
    let vfs = &core.services().vfs;
    let reads = PSEUDO_REFS.map(|name| {
        let file = repo.paths().git_dir.join(name);
        async move {
            // A SHA-256 object name and CRLF. MERGE_HEAD can have many more lines.
            let (bytes, _) = vfs.read_head(&file, 64 + 2).await.ok()?;
            let line = bytes.split(|&b| b == b'\n').next()?;
            let oid = std::str::from_utf8(line).ok()?.trim_end_matches('\r');
            revision::is_full_oid(oid).then(|| oid.to_owned())
        }
    });
    join_all(reads).await.into_iter().flatten().collect()
}

fn revision_names<'a>(
    point: Option<String>,
    pseudo: Vec<String>,
    history: impl Iterator<Item = &'a str>,
) -> Vec<String> {
    point
        .into_iter()
        .chain(pseudo)
        .chain(history.take(HISTORY_MAX).map(str::to_owned))
        .collect()
}

async fn recent_commits(
    core: &AsyncCx,
    repo: &RepoHandle,
    point: Option<String>,
    cancel: &CancelToken,
) -> Bytes {
    let history = core.services().store.history(&targets_key(repo));
    let Ok(pseudo) = ned_core::command::cancellable(cancel, pseudo_refs(core, repo)).await else {
        return Bytes::new();
    };
    let names = revision_names(point, pseudo, history.iter().map(|h| &*h.value));
    if names.is_empty() {
        return Bytes::new();
    }
    referenced(repo, &names, cancel).await
}

async fn revisions(
    core: &AsyncCx,
    repo: &RepoHandle,
    point: Option<String>,
    base: bool,
    cancel: CancelToken,
    sink: &CandidateSink,
) {
    let reflog = Invocation::read([
        "reflog",
        "show",
        "--no-show-signature",
        FORMAT,
        &format!("--max-count={REFLOG_MAX}"),
    ]);
    let log = Invocation::read([
        "log",
        "--no-show-signature",
        FORMAT,
        &format!("--max-count={LOG_MAX}"),
        "HEAD",
        "--",
    ]);
    let has_point = point.is_some();
    let (recent, reflog, log) = join3(
        recent_commits(core, repo, point, &cancel),
        git(repo, reflog, &cancel),
        git(repo, log, &cancel),
    )
    .await;
    let Ok((first, rest)) = core
        .services()
        .cpu
        .run(Prio::Interactive, cancel.clone(), move |_| {
            commit_rows(
                base,
                has_point,
                &String::from_utf8_lossy(&recent),
                &String::from_utf8_lossy(&reflog),
                &String::from_utf8_lossy(&log),
            )
        })
        .await
    else {
        return;
    };
    if !send_rows(sink, &cancel, first).await || cancel.is_cancelled() {
        return;
    }
    let listing = Listing::new(
        repo,
        &[
            "for-each-ref",
            refs::FORMAT,
            "refs/heads",
            "refs/remotes",
            "refs/tags",
        ],
        b'\n',
        cancel.clone(),
    );
    let _ = listing
        .candidates(core, sink, &cancel, move |records| {
            ref_rows(base, &String::from_utf8_lossy(&records.join(&b'\n')))
        })
        .await;
    send_rows(sink, &cancel, rest).await;
}

/// The picker inserts refs between these batches. Deduplicate commits across both.
fn commit_rows(
    base: bool,
    has_point: bool,
    recent: &str,
    reflog: &str,
    log: &str,
) -> (Vec<Candidate>, Vec<Candidate>) {
    let mut first = Vec::new();
    let mut seen = HashSet::new();
    for line in recent.lines().chain(reflog.lines().take(REFLOG_MAX)) {
        push_commit(&mut first, &mut seen, line);
    }
    if base {
        let at = usize::from(has_point && !first.is_empty());
        first.insert(at, Candidate::new("auto"));
    }
    if let Some((_, subject)) = log.lines().next().and_then(|line| line.rsplit_once('\0')) {
        first.push(Candidate::new(format!("HEAD {subject}")));
    }
    let mut rest = Vec::new();
    for line in log.lines().take(LOG_MAX) {
        push_commit(&mut rest, &mut seen, line);
    }
    (first, rest)
}

/// Git disambiguates names across namespaces with %(refname:short).
fn ref_rows(base: bool, text: &str) -> Vec<Candidate> {
    let refs = refs::parse_refs(text, "", &[]);
    refs.local
        .into_iter()
        .chain(refs.remotes.into_iter().flat_map(|(_, r)| r))
        .chain(refs.tags)
        .filter(|branch| branch.name != "HEAD" && !(base && branch.name == "auto"))
        .map(|branch| Candidate::new(format!("{} {}", branch.name, branch.subject)))
        .collect()
}

fn push_commit<'a>(rows: &mut Vec<Candidate>, seen: &mut HashSet<&'a str>, line: &'a str) {
    if let Some((oid, rest)) = line.split_once('\0')
        && let Some((short, subject)) = rest.split_once('\0')
        && seen.insert(oid)
    {
        rows.push(Candidate::new(format!("{short} {subject}")));
    }
}

/// Git lists available tools in the first indented group and unavailable ones afterwards.
fn mergetools(text: &str) -> Vec<Candidate> {
    text.lines()
        .skip(1)
        .map_while(|line| line.strip_prefix("\t\t"))
        .filter_map(|line| line.split_whitespace().next())
        .map(Candidate::new)
        .collect()
}

async fn secret_keys(core: &AsyncCx, dir: &Path, cancel: &CancelToken) -> Bytes {
    let spec = JobSpec {
        program: core.services().jobs.program(OsStr::new("gpg")),
        args: ["--batch", "--with-colons", "--list-secret-keys"]
            .map(Into::into)
            .into(),
        cwd: dir.to_owned(),
        context: ChildContext::Job,
        extra_env: Vec::new(),
        io: JobIo::Pipes {
            stdin: false,
            stdout: Capture::Collect { limit: 1024 * 1024 },
            stderr: Capture::Discard,
        },
        input: None,
        label: "gpg --list-secret-keys".to_owned(),
        session: Session::Group,
        owner: Owner::Feature("git"),
        kill: KillPolicy::immediate(),
        cancel: cancel.clone(),
        query_on_exit: false,
    };
    core.services()
        .jobs
        .run(spec)
        .await
        .ok()
        .filter(|out| out.exit.success())
        .map(|out| out.stdout)
        .unwrap_or_default()
}

/// Uppercase S includes signing subkeys.
/// Pair the first usable identity with the primary fingerprint, falling back to the key ID.
fn signing_keys(text: &str) -> Vec<Candidate> {
    let mut rows = Vec::new();
    let mut pending = None;
    for line in text.lines() {
        let mut fields = line.split(':');
        let kind = fields.next();
        let validity = fields.next();
        let usable = !matches!(validity, Some("r" | "e" | "d" | "i"));
        match kind {
            Some("sec") => {
                pending = None;
                let Some(id) = fields.nth(2).filter(|id| !id.is_empty()) else {
                    continue;
                };
                let capabilities = fields.nth(6).unwrap_or_default();
                if usable && capabilities.contains(['s', 'S']) && !capabilities.contains('D') {
                    pending = Some(id);
                    rows.push(Candidate::new(id));
                }
            }
            Some("fpr") if pending.is_some() => {
                if let Some(fingerprint) = fields.nth(7).filter(|fpr| !fpr.is_empty())
                    && let Some(row) = rows.last_mut()
                {
                    pending = Some(fingerprint);
                    *row = Candidate::new(fingerprint);
                }
            }
            Some("ssb") => pending = None,
            Some("uid") if usable => {
                if let Some(uid) = fields.nth(7)
                    && let Some(id) = pending.take()
                    && let Some(row) = rows.last_mut()
                {
                    *row = Candidate::new(format!("{id} {uid}"));
                }
            }
            _ => {}
        }
    }
    rows
}
