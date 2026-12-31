// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Tags and the refs buffer. Each ref is compared with a single focus, usually `HEAD`.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use futures_util::FutureExt as _;
use futures_util::future::{Either, select};
use ned_base::{BufferId, CancelToken, InvocationId};
use ned_complete::preview::SavedWindow;
use ned_core::command::Args;
use ned_core::keymap::map::{Predicate, define_predicate};
use ned_core::mode::ModeDef;
use ned_core::prompt::annotation::cells;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::task::TaskHandle;
use ned_core::section::{SectionSpec, SectionWriter};
use ned_core::{AsyncCx, CmdError, CmdResult, CommandDef, Cx, Editor, Handler, Invocation, TaskScope};
use ned_git::NetworkOp;
use ned_git::cli::version::GitVersion;
use ned_git::repo::class::Classes;
use ned_git::{RepoEvent, RepoHandle, RepoSnapshot, Scopes};
use parking_lot::Mutex;
use tokio::sync::{Notify, broadcast};

use crate::AsyncRun;
use crate::branch::{self, ref_names};
use crate::menus::RefInput;
use crate::menus::{self, args_of, choose, choose_ref, confirm, read_git, read_text, repository};
use crate::refs_look::{self, RowParts};
use crate::sections::{self, GitView, SectionData, What};
use crate::status::{self, RefKind, Sections};
use crate::{rebase, remote};

const TAG_MENU: &str = "git.tag";

const REFS_MENU: &str = "git.show_refs";

pub const REFS_MODE: &str = "git-refs";

const SHOWN: Scopes = Scopes::REFS.union(Scopes::HEAD);

async fn tag_args(core: &AsyncCx, inv: &Invocation, repo: &RepoHandle) -> Result<Vec<String>, CmdError> {
    let mut args = args_of(core, inv, TAG_MENU)?;
    let sign = read_git(repo, &["config", "--bool", "--default=false", "tag.gpgSign"]).await?;
    if sign.trim() == "true" && !args.iter().any(|a| a == "--sign") {
        args.push("--sign".to_owned());
    }
    Ok(args)
}

fn annotated(args: &[String]) -> bool {
    args.iter().any(|a| {
        matches!(
            a.as_str(),
            "-a" | "--annotate" | "-s" | "--sign" | "-e" | "--edit"
        ) || a.starts_with("--local-user=")
    })
}

async fn tag(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    mut args: Vec<String>,
    name: &str,
    rev: &str,
    mut message: Option<String>,
) -> CmdResult {
    let classes = Classes::REFS;
    let edit = args.iter().any(|a| a == "--edit" || a == "-e");
    let needs_edit = edit || (annotated(&args) && message.is_none());
    let use_editor = needs_edit
        && (rebase::on_host(repo) || core.read(|r| rebase::editor_env(r.editor(), repo).is_some())?);
    if needs_edit && !use_editor {
        let prompt = format!("Message for tag {name}: ");
        message = Some(read_text(core, inv, &prompt, message.as_deref().unwrap_or_default(), None).await?);
        args.retain(|a| a != "--edit" && a != "-e");
    }
    if let Some(message) = message {
        args.extend(["-m".to_owned(), message]);
    }
    let mut argv = vec!["tag".to_owned()];
    argv.extend(args);
    argv.extend(["--".to_owned(), name.to_owned(), rev.to_owned()]);
    if use_editor {
        return rebase::run_with_editor(core, repo, classes, &argv).await;
    }
    menus::run_git(core, repo, classes, &argv).await.map(drop)
}

async fn tag_create(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let (args, names) = futures_util::try_join!(tag_args(&core, &inv, &repo), ref_names(&repo))?;
    let name = choose_ref(
        &core,
        &inv,
        "Create tag",
        &names.tags,
        None,
        RefInput::Tag { allow_new: true },
    )
    .await?;
    let rev = choose_ref(
        &core,
        &inv,
        "Place tag on",
        &names.all(),
        names.current.as_deref(),
        RefInput::Revision,
    )
    .await?;
    tag(&core, &inv, &repo, args, &name, &rev, None).await
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Release {
    version: String,
    tag: String,
    /// The first line of its message (its commit's subject for a lightweight tag).
    message: String,
}

fn release_parts(tag: &str) -> Option<(&str, &str)> {
    let (prefix, version) = tag.split_at(tag.find(|c: char| c.is_ascii_digit())?);
    let word = prefix
        .strip_suffix(['-', '_', '/'])
        .filter(|w| !w.is_empty())
        .unwrap_or(prefix);
    if !matches!(word, "" | "v" | "version" | "r" | "release") {
        return None;
    }
    let (numbers, suffix) = version
        .split_once('-')
        .map_or((version, None), |(n, s)| (n, Some(s)));
    let number = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    let word = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    (numbers.split('.').all(number) && suffix.is_none_or(|s| s.split('.').all(word)))
        .then_some((prefix, version))
}

/// Negative ranks put prereleases below the release when missing components count as zero.
fn version_word(run: &str) -> Option<i64> {
    if run == "." {
        return None;
    }
    let word = run.strip_prefix(['-', '.', '_', '+', ' ']).unwrap_or(run);
    let word = word.strip_suffix('.').unwrap_or(word).to_ascii_lowercase();
    Some(match word.as_str() {
        "alpha" => -3,
        "beta" => -2,
        "pre" | "rc" => -1,
        letter if letter.len() == 1 && letter.as_bytes()[0].is_ascii_lowercase() => {
            i64::from(letter.as_bytes()[0] - b'a') + 1
        }
        // Snapshots and unknown suffixes rank below alpha.
        _ => -4,
    })
}

fn version_key(version: &str) -> Vec<i64> {
    let mut key = Vec::new();
    let mut rest = version;
    while !rest.is_empty() {
        let digits = rest.starts_with(|c: char| c.is_ascii_digit());
        let end = rest
            .find(|c: char| c.is_ascii_digit() != digits)
            .unwrap_or(rest.len());
        let (run, tail) = rest.split_at(end);
        if digits {
            key.push(run.parse().unwrap_or(i64::MAX));
        } else if let Some(rank) = version_word(run) {
            key.push(rank);
        }
        rest = tail;
    }
    key
}

fn version_order(a: &[i64], b: &[i64]) -> Ordering {
    (0..a.len().max(b.len()))
        .map(|i| a.get(i).unwrap_or(&0).cmp(b.get(i).unwrap_or(&0)))
        .find(|order| order.is_ne())
        .unwrap_or(Ordering::Equal)
}

/// Compare versions because a project's tag prefix may have changed.
fn highest_release(listing: &str) -> Option<Release> {
    listing
        .lines()
        .filter_map(|line| {
            let (tag, message) = line.split_once(' ')?;
            let (_, version) = release_parts(tag)?;
            let release = Release {
                version: version.to_owned(),
                tag: tag.to_owned(),
                message: message.trim_start_matches(' ').to_owned(),
            };
            Some((version_key(version), release))
        })
        .max_by(|(a, _), (b, _)| version_order(a, b))
        .map(|(_, release)| release)
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ReleaseName {
    Known(String),
    Read {
        prompt: String,
        initial: String,
        first: bool,
    },
}

fn release_name(previous: Option<&Release>, subject: &str) -> ReleaseName {
    let from_commit = subject.strip_prefix("Release version ").filter(|v| !v.is_empty());
    match (previous, from_commit) {
        (None, version) => ReleaseName::Read {
            prompt: "Create first release tag: ".to_owned(),
            initial: match version {
                Some(v) if v.starts_with(|c: char| c.is_ascii_digit()) => format!("v{v}"),
                Some(v) => v.to_owned(),
                None => String::new(),
            },
            first: true,
        },
        (Some(previous), Some(version)) => {
            let prefix = release_parts(&previous.tag).map_or("", |(prefix, _)| prefix);
            let version = version.strip_prefix(prefix).unwrap_or(version);
            ReleaseName::Known(format!("{prefix}{version}"))
        }
        (Some(previous), None) => ReleaseName::Read {
            prompt: format!("Create release tag (previous was {}): ", previous.tag),
            initial: previous.tag.clone(),
            first: false,
        },
    }
}

fn capitalize(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut in_word = false;
    for c in name.chars() {
        if !c.is_alphanumeric() {
            out.push(c);
        } else if in_word {
            out.extend(c.to_lowercase());
        } else {
            out.extend(c.to_uppercase());
        }
        in_word = c.is_alphanumeric();
    }
    out
}

fn release_message(args: &[String], previous: Option<&Release>, tag: &str, repo: &str) -> Option<String> {
    let annotates = ["--annotate", "--local-user", "--sign"];
    if !args.iter().any(|a| annotates.iter().any(|p| a.starts_with(p))) {
        return None;
    }
    let version = release_parts(tag).map_or(tag, |(_, version)| version);
    if let Some(previous) = previous {
        if previous.message.contains(&previous.version) {
            return Some(previous.message.replacen(&previous.version, version, 1));
        }
        if previous.message.contains(&previous.tag) {
            return Some(previous.message.replacen(&previous.tag, tag, 1));
        }
    }
    Some(format!("{} {version}", capitalize(repo)))
}

async fn tag_release(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let (mut args, listing) =
        futures_util::try_join!(tag_args(&core, &inv, &repo), read_git(&repo, &["tag", "-n"]))?;
    let previous = highest_release(&listing);
    let show = [
        "show",
        "-s",
        "--no-show-signature",
        "--format=%H%x00%s",
        "HEAD",
        "--",
    ];
    let release = read_git(&repo, &show).await?;
    let (commit, subject) = release
        .trim_end_matches(['\r', '\n'])
        .split_once('\0')
        .filter(|(oid, _)| crate::revision::is_full_oid(oid))
        .ok_or_else(|| CmdError::user("HEAD names no commit"))?;
    let name = match release_name(previous.as_ref(), subject) {
        ReleaseName::Known(name) => name,
        ReleaseName::Read {
            prompt,
            initial,
            first,
        } => {
            if first && !args.iter().any(|a| a == "--edit" || a == "-e") {
                // The first release has no previous message to use as a template.
                args.push("--edit".to_owned());
            }
            read_text(&core, &inv, &prompt, &initial, None).await?
        }
    };
    let name = name.trim().to_owned();
    if name.is_empty() {
        return Err(CmdError::user("No tag name given"));
    }
    let message = release_message(&args, previous.as_ref(), &name, &status::repo_name(&repo));
    tag(&core, &inv, &repo, args, &name, commit, message).await?;
    // The new tag must be visible regardless of the last Show refs filter.
    show_refs(&core, &inv, &repo, Vec::new(), Some("HEAD".to_owned()), None)
}

async fn tag_delete(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let names = ref_names(&repo).await?;
    if names.tags.is_empty() {
        return Err(CmdError::user("No tags"));
    }
    let name = choose_ref(
        &core,
        &inv,
        "Delete tag",
        &names.tags,
        None,
        RefInput::Tag { allow_new: false },
    )
    .await?;
    menus::run_git(&core, &repo, Classes::REFS, &["tag", "--delete", "--", &name])
        .await
        .map(drop)
}

// Keep the tag object's id, including for annotated tags. A peeled id names its target.
type Tags = BTreeMap<String, String>;

fn prune_report(remote: &str, only_local: &Tags, only_remote: &Tags) -> String {
    let mut text = String::new();
    for (side, tags) in [
        ("locally".to_owned(), only_local),
        (format!("on {remote}"), only_remote),
    ] {
        if !tags.is_empty() {
            use std::fmt::Write as _;
            let _ = writeln!(text, "Proposed deletions {side} ({})", tags.len());
            for tag in tags.keys() {
                let _ = writeln!(text, "{}", ned_git::parse::refs::short_name(tag));
            }
            text.push('\n');
        }
    }
    text
}

async fn listed_tags(
    core: &AsyncCx,
    repo: &RepoHandle,
    args: &[&str],
    remote: bool,
    cancel: &CancelToken,
) -> Result<Tags, CmdError> {
    let inv = ned_git::cli::Invocation::read(args.iter().copied());
    let inv = if remote {
        crate::process_buffer::LoggedJob::listing(core, repo, &inv, cancel.clone())?;
        inv.new_session()
    } else {
        inv
    };
    let mut listing = crate::listing::Listing::start(repo, inv, b'\n', cancel.clone());
    let mut tags = Tags::new();
    while let Some(rows) = listing.next().await? {
        for row in rows {
            let row = std::str::from_utf8(&row)
                .map_err(|_| CmdError::user("Cannot prune tags with non-UTF-8 names"))?;
            let (oid, name) = row
                .split_once('\t')
                .filter(|(oid, _)| crate::revision::is_full_oid(oid))
                .ok_or_else(|| CmdError::user("Incomplete tag listing"))?;
            if name.strip_prefix("refs/tags/").is_none_or(str::is_empty) {
                return Err(CmdError::user("Incomplete tag listing"));
            }
            tags.insert(name.to_owned(), oid.to_owned());
        }
    }
    Ok(tags)
}

/// A fetch in another worktree can install a tag while the push waits for this remote.
fn still_remote_only(tags: &[&str]) -> crate::safety::Plan {
    let tags: BTreeSet<_> = tags.iter().copied().map(str::to_owned).collect();
    let tags = Arc::new(tags);
    crate::safety::Plan::new("this batch was not pruned").also(move |repo| {
        let tags = Arc::clone(&tags);
        Box::pin(async move {
            let mut args = vec!["for-each-ref", "--format=%(refname)"];
            args.extend(tags.iter().map(String::as_str));
            let now = read_git(&repo, &args).await?;
            // A pattern also matches descendants of the name.
            if let Some(tag) = now.lines().find(|name| tags.contains(*name)) {
                return Err(CmdError::UserLiteral(format!("{tag} now exists locally").into()));
            }
            Ok(())
        })
    })
}

/// The guard can run through the core queue. Keep the window's shared anchors on the editor thread.
#[derive(Default)]
struct PrunePreviews(BTreeMap<InvocationId, SavedWindow>);

async fn tag_prune(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let config = menus::read_config(&repo).await?;
    let remotes: Vec<_> = config.destinations(remote::Direction::Fetch).cloned().collect();
    let remote = remote::choose_remote(
        &core,
        &inv,
        &remotes,
        "Prune tags using remote",
        remotes.first().map(String::as_str),
    )
    .await?;
    let format = "--format=%(objectname)%09%(refname)";
    let local = ["for-each-ref", format, "refs/tags/"];
    let remote_args = ["ls-remote", "--tags", "--refs", "--", &remote];
    let (only_local, only_remote, text) = {
        let _activity = ned_core::redisplay::modeline::RunningActivity::begin(
            &core,
            "git.tag_prune",
            format!("Comparing local tags with {remote}"),
        )?;
        let (mut ours, mut theirs) = futures_util::try_join!(
            listed_tags(&core, &repo, &local, false, &inv.cancel),
            listed_tags(&core, &repo, &remote_args, true, &inv.cancel)
        )?;
        let remote = remote.clone();
        core.services()
            .cpu
            .run(ned_base::Prio::Interactive, inv.cancel.clone(), move |_| {
                ours.retain(|name, _| theirs.remove(name).is_none());
                let text = prune_report(&remote, &ours, &theirs);
                (ours, theirs, text)
            })
            .await
            .map_err(|_| CmdError::Cancelled)?
    };
    if only_local.is_empty() && only_remote.is_empty() {
        core.update(|cx| cx.editor().message("Same tags exist locally and remotely"))?;
        return Ok(());
    }
    let preview = format!("Tag prune: {}", repo.paths().worktree.display());
    let (preview, _restore) = core.update(|cx| {
        let ed = cx.editor();
        let views = ed
            .focused_frame()
            .and_then(|frame| ed.frames.get(frame))
            .and_then(|f| f.tab())
            .ok_or(CmdError::Cancelled)?
            .windows();
        let saved: Vec<_> = views
            .into_iter()
            .filter_map(|v| Some((v, SavedWindow::capture(ed, v)?)))
            .collect();
        let (b, view) = sections::show_report(cx, &preview, &repo.paths().worktree, &text, false)?;
        let ed = cx.editor();
        let name = Arc::clone(ed.buffers.get(b).ok_or(CmdError::Cancelled)?.name());
        let id = inv.id;
        if let Some((_, window)) = saved.into_iter().find(|(v, _)| *v == view) {
            ed.ext.get_or_default::<PrunePreviews>().0.insert(id, window);
        }
        let restore = ned_core::runtime::waits::EntryGuard::new(cx, move |cx| {
            let ed = cx.editor();
            let previous = ed.ext.get_or_default::<PrunePreviews>().0.remove(&id);
            if ed.views.get(view).is_some_and(|v| v.buffer == b) {
                if let Some(window) = previous {
                    window.restore(ed, view);
                } else {
                    let _ = ned_core::view::ops::quit(ed, view);
                }
            }
        });
        Ok::<_, CmdError>((name, restore))
    })??;
    if !only_local.is_empty()
        && confirm(
            &core,
            &inv,
            &format!("Delete the {} local tags listed in {preview}? ", only_local.len()),
        )
        .await?
    {
        // Check absence on the other side again after each question. Git checks the expected
        // object on the deleting side under its ref lock.
        let theirs = listed_tags(&core, &repo, &remote_args, true, &inv.cancel).await?;
        let commands: String = only_local
            .iter()
            .filter(|(name, _)| !theirs.contains_key(*name))
            .map(|(name, oid)| format!("option no-deref\ndelete {name} {oid}\n"))
            .collect();
        if !commands.is_empty() {
            let plan = crate::safety::Plan::new("no tags were pruned");
            branch::update_refs(&core, &repo, plan, None, commands).await?;
        }
    }
    if !only_remote.is_empty()
        && confirm(
            &core,
            &inv,
            &format!(
                "Delete the {} tags on {remote} listed in {preview}? ",
                only_remote.len()
            ),
        )
        .await?
    {
        let targets: Vec<_> = only_remote
            .into_iter()
            .map(|(tag, oid)| [format!("--force-with-lease={tag}:{oid}"), tag])
            .collect();
        for batch in ned_git::ops::argument_batches(&targets, |pair| pair.as_slice()) {
            let ours = listed_tags(&core, &repo, &local, false, &inv.cancel).await?;
            let (tags, mut leases): (Vec<_>, Vec<_>) = batch
                .iter()
                .filter(|[_, tag]| !ours.contains_key(tag))
                .map(|[lease, tag]| (tag.as_str(), lease.as_str()))
                .unzip();
            if !tags.is_empty() {
                leases.push("--delete");
                let op =
                    NetworkOp::push(&remote, &tags, &leases).only_if(still_remote_only(&tags).still(&repo));
                remote::network(&core, &inv, &repo, op).await?;
            }
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Counts {
    #[default]
    Off,
    Branches,
    All,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RefLine {
    pub full: String,
    pub name: String,
    pub oid: String,
    pub short: String,
    pub subject: String,
    /// The full upstream ref, when configured.
    pub upstream: Option<String>,
    pub head: bool,
    /// The commits it has that the focus lacks, when counted.
    pub count: RefCount,
}

impl RefLine {
    fn is_focus(&self, focus: &str) -> bool {
        match focus {
            "HEAD" => self.head,
            name if name.starts_with("refs/") => name == self.full,
            name => name == self.name,
        }
    }
}

/// `Pending` reserves space for the count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RefCount {
    Hidden,
    Pending,
    Ready(u32),
}

impl RefCount {
    pub(crate) fn text(self) -> String {
        match self {
            Self::Hidden => String::new(),
            Self::Pending => String::from("     "),
            Self::Ready(n) => format!("{n:>4} "),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct RefsData {
    /// The ref everything is compared with.
    pub focus: String,
    pub local: Vec<RefLine>,
    pub remotes: Vec<(String, Vec<RefLine>)>,
    pub tags: Vec<RefLine>,
}

impl RefsData {
    fn lines(&self) -> impl Iterator<Item = &RefLine> {
        self.local
            .iter()
            .chain(self.remotes.iter().flat_map(|(_, refs)| refs))
            .chain(&self.tags)
    }

    /// A detached HEAD or a revision expression may not be among the listed refs.
    fn focus_oid(&self) -> Option<&str> {
        if crate::revision::is_full_oid(&self.focus) {
            return Some(&self.focus);
        }
        let mut matches = self.lines().filter(|r| r.is_focus(&self.focus));
        let entry = matches.next()?;
        matches.next().is_none().then_some(entry.oid.as_str())
    }

    fn prepare_counts(&mut self, counts: Counts, shown: Option<&Self>) {
        // A count belongs to the two objects even if a ref has moved or been renamed.
        let focus = self.focus_oid();
        let known: rustc_hash::FxHashMap<_, _> = shown
            .filter(|old| focus.is_some() && old.focus_oid() == focus)
            .into_iter()
            .flat_map(Self::lines)
            .filter(|r| matches!(r.count, RefCount::Ready(_)))
            .map(|r| (r.oid.as_str(), r.count))
            .collect();
        for r in counted_refs(self, counts) {
            r.count = known.get(r.oid.as_str()).copied().unwrap_or(RefCount::Pending);
        }
    }
}

pub(crate) const FORMAT: &str = "--format=%(HEAD)%00%(refname)%00%(refname:short)%00%(objectname)%00%(objectname:short)%00%(upstream)%00%(contents:subject)";

/// Skip remote HEADs because they alias a remote branch.
pub(crate) fn parse_refs(out: &str, focus: &str, remotes: &[String]) -> RefsData {
    let mut data = RefsData {
        focus: focus.to_owned(),
        ..RefsData::default()
    };
    for line in out.lines() {
        let fields: Vec<&str> = line.split('\0').collect();
        let [head, full, name, oid, short, upstream, subject] = fields[..] else {
            continue;
        };
        let entry = RefLine {
            full: full.to_owned(),
            name: name.to_owned(),
            oid: oid.to_owned(),
            short: short.to_owned(),
            subject: subject.to_owned(),
            upstream: Some(upstream.to_owned()).filter(|u| !u.is_empty()),
            head: head == "*",
            count: RefCount::Hidden,
        };
        if full.starts_with("refs/heads/") {
            data.local.push(entry);
        } else if let Some(rest) = full.strip_prefix("refs/remotes/") {
            let Some((remote, branch)) =
                branch::split_remote_branch(rest, remotes).or_else(|| rest.split_once('/'))
            else {
                continue;
            };
            if branch == "HEAD" {
                continue;
            }
            match data.remotes.iter_mut().find(|(r, _)| r == remote) {
                Some((_, refs)) => refs.push(entry),
                None => data.remotes.push((remote.to_owned(), vec![entry])),
            }
        } else if full.starts_with("refs/tags/") {
            data.tags.push(entry);
        }
    }
    data
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Request {
    focus: String,
    args: Vec<String>,
    counts: Counts,
}

#[derive(Default)]
pub(crate) struct RefsState {
    request: Mutex<Request>,
    shown: Mutex<Option<Arc<RefsData>>>,
    error: Mutex<Option<String>>,
    rows: Mutex<Arc<Rows>>,
    wake: Arc<Notify>,
}

/// The parts of each ref's row, by the ref's full name (its section's value).
pub(crate) type Rows = rustc_hash::FxHashMap<String, RowParts>;

pub(crate) fn rows_of(ed: &Editor, b: BufferId) -> Option<Arc<Rows>> {
    let state = ed.buffers.get(b)?.ext.get::<Arc<RefsState>>()?;
    Some(Arc::clone(&state.rows.lock()))
}

/// Git 2.41 added `%(ahead-behind:…)` to count all refs in one walk.
fn counts_format(version: GitVersion, focus: &str) -> Option<String> {
    (version >= GitVersion::new(2, 41, 0))
        .then(|| format!("--format=%(objectname)%00%(ahead-behind:{focus})"))
}

async fn ahead_counts(
    repo: &RepoHandle,
    focus: &str,
) -> Result<Option<rustc_hash::FxHashMap<String, u32>>, CmdError> {
    let Some(format) = repo
        .cached_git_version()
        .and_then(|version| counts_format(version, focus))
    else {
        return Ok(None);
    };
    match read_git(
        repo,
        &["for-each-ref", &format, "refs/heads", "refs/remotes", "refs/tags"],
    )
    .await
    {
        Ok(out) => Ok(Some(parse_counts(&out))),
        Err(err) if err.to_string().contains("unknown field name") => Ok(None),
        Err(err) => Err(err),
    }
}

pub(crate) fn parse_counts(out: &str) -> rustc_hash::FxHashMap<String, u32> {
    out.lines()
        .filter_map(|line| {
            let (oid, counts) = line.split_once('\0')?;
            let ahead = counts.split_whitespace().next()?.parse().ok()?;
            Some((oid.to_owned(), ahead))
        })
        .collect()
}

async fn read_refs(repo: &RepoHandle, request: &Request) -> Result<RefsData, CmdError> {
    let mut argv = vec!["for-each-ref".to_owned(), FORMAT.to_owned()];
    // A bare merge filter would consume the next namespace as its optional revision.
    argv.extend(request.args.iter().map(|arg| match arg.as_str() {
        "--merged" | "--no-merged" => format!("{arg}=HEAD"),
        _ => arg.clone(),
    }));
    argv.extend([
        "refs/heads".to_owned(),
        "refs/remotes".to_owned(),
        "refs/tags".to_owned(),
    ]);
    let (out, config) = futures_util::try_join!(read_git(repo, &argv), menus::read_config(repo))?;
    Ok(parse_refs(&out, &request.focus, config.remotes()))
}

fn counted_refs(data: &mut RefsData, counts: Counts) -> impl Iterator<Item = &mut RefLine> {
    let branches = data.local.iter_mut().filter(move |_| counts != Counts::Off);
    let others = data
        .remotes
        .iter_mut()
        .flat_map(|(_, refs)| refs)
        .chain(&mut data.tags)
        .filter(move |_| counts == Counts::All);
    branches.chain(others)
}

async fn fill_counts(repo: &RepoHandle, request: &Request, mut data: RefsData) -> Result<RefsData, CmdError> {
    let focus = data.focus_oid().unwrap_or(&request.focus).to_owned();
    let counts = ahead_counts(repo, &focus).await?;
    for entry in counted_refs(&mut data, request.counts).filter(|r| r.count == RefCount::Pending) {
        let count = match &counts {
            Some(counts) => counts.get(&entry.oid).copied(),
            // Older Git versions need a separate count for each ref.
            None => read_git(repo, &["rev-list", "--count", &format!("{focus}..{}", entry.oid)])
                .await?
                .trim()
                .parse()
                .ok(),
        };
        if let Some(count) = count {
            entry.count = RefCount::Ready(count);
        }
    }
    Ok(data)
}

struct RefsView {
    sections: Sections,
    state: Arc<RefsState>,
}

struct List<'a> {
    ty: &'a str,
    title: &'a str,
    refs: &'a [RefLine],
}

impl RefsView {
    fn title(focus: &str) -> String {
        format!("Refs compared with {focus}")
    }

    fn list(
        &self,
        w: &mut SectionWriter,
        snapshot: &Arc<RepoSnapshot>,
        list: &List<'_>,
        focus: &str,
        rows: &mut Rows,
    ) {
        let refs = list.refs;
        if refs.is_empty() {
            return;
        }
        let faces = self.sections.faces();
        let width = refs.iter().map(|r| cells(&r.name)).max().unwrap_or(0);
        let column = refs.iter().map(refs_look::lead).max().unwrap_or(0);
        let (face, kind) = match list.ty {
            "tags" => (faces.tag, RefKind::Tag),
            "remote" => (faces.branch_remote, RefKind::Remote),
            _ => (faces.branch_local, RefKind::Local),
        };
        w.section_with(SectionSpec::new(list.ty, list.title), |w| {
            sections::counted_heading(w, faces, list.title, refs.len());
            for r in refs {
                // Commit sections let revision and branch commands act on the ref at point.
                let what = What::Commit(Arc::from(r.full.as_str()));
                let spec = SectionSpec::new("commit", &r.full).item(SectionData::item(snapshot, what));
                w.section_with(spec, |w| {
                    let mark = if r.is_focus(focus) {
                        "@ "
                    } else if r.head {
                        "* "
                    } else {
                        "  "
                    };
                    w.insert(mark, Some(faces.keyword));
                    let pad = " ".repeat(width.saturating_sub(cells(&r.name)));
                    w.field(&r.name, face, Arc::from(r.full.as_str()));
                    w.insert(&format!("{pad} "), Some(face));
                    let mut at = mark.len() + r.name.len() + pad.len() + 1;
                    let count = r.count.text();
                    w.insert(&count, Some(faces.dimmed));
                    at += count.len();
                    w.insert(&r.short, Some(faces.hash));
                    at += r.short.len();
                    let upstream = r.upstream.as_ref().map(|upstream| {
                        let name = ned_git::parse::refs::short_name(upstream);
                        w.insert(" ", None);
                        status::write_upstream(w, faces, upstream);
                        at += 1 + name.len();
                        at - name.len()..at
                    });
                    w.heading(&format!(" {}", r.subject), None);
                    let parts = RowParts {
                        kind: if r.head && kind == RefKind::Local {
                            RefKind::Head
                        } else {
                            kind
                        },
                        mark: 0..mark.len(),
                        name: mark.len()..mark.len() + r.name.len(),
                        upstream,
                        subject: at,
                        pad: column - refs_look::lead(r),
                    };
                    rows.insert(r.full.clone(), parts);
                });
            }
            w.line("", None);
        });
    }
}

impl GitView for RefsView {
    fn mode(&self) -> &str {
        REFS_MODE
    }

    fn scopes(&self) -> Scopes {
        SHOWN
    }

    fn query_error(&self) -> Option<Arc<str>> {
        self.state.error.lock().as_deref().map(Arc::from)
    }

    fn build(
        &self,
        _repo: &RepoHandle,
        snapshot: &Arc<RepoSnapshot>,
        w: &mut SectionWriter,
    ) -> Result<(), CmdError> {
        let faces = self.sections.faces();
        self.sections.error(w, snapshot);
        if let Some(error) = self.state.error.lock().clone() {
            w.line(&format!("git failed: {error}"), Some(faces.error));
        }
        let data = self.state.shown.lock().clone();
        let heading = match &data {
            Some(data) => Self::title(&data.focus),
            None => Self::title(&self.state.request.lock().focus),
        };
        w.line(&heading, Some(faces.heading));
        w.line("", None);
        let Some(data) = data else { return Ok(()) };
        let mut rows = Rows::default();
        let local = List {
            ty: "local",
            title: "Branches",
            refs: &data.local,
        };
        self.list(w, snapshot, &local, &data.focus, &mut rows);
        for (remote, refs) in &data.remotes {
            let title = format!("Remote {remote}");
            let remote = List {
                ty: "remote",
                title: &title,
                refs,
            };
            self.list(w, snapshot, &remote, &data.focus, &mut rows);
        }
        let tags = List {
            ty: "tags",
            title: "Tags",
            refs: &data.tags,
        };
        self.list(w, snapshot, &tags, &data.focus, &mut rows);
        *self.state.rows.lock() = Arc::new(rows);
        Ok(())
    }
}

/// Cancel on buffer drop so waiting for events doesn't keep the repository alive.
struct Follower(TaskHandle);

impl Follower {
    fn keep(cx: &mut Cx<'_>, b: BufferId, task: TaskHandle) {
        match cx.editor().buffers.get_mut(b) {
            Some(buffer) => {
                buffer.ext.insert(Follower(task));
            }
            None => task.cancel(),
        }
    }
}

impl Drop for Follower {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// Subscribe before reading so a new request or repository change can cancel an unfinished read.
/// Hiding the view also cancels it. One read covers all changes missed while hidden.
pub(crate) fn follow_listing(
    cx: &mut Cx<'_>,
    b: BufferId,
    repo: RepoHandle,
    scopes: Scopes,
    wake: Arc<Notify>,
    read: impl AsyncFn(&AsyncCx, &RepoHandle) + 'static,
) {
    let Some(buffer) = sections::ui_buffer(cx.editor(), b) else {
        return;
    };
    let mut shown = buffer.visibility();
    let task = cx.spawn(TaskScope::Detached, "git-listing", move |core| {
        Box::pin(async move {
            while shown.wait_for(|visible| *visible).await.is_ok() {
                let mut events = repo.subscribe();
                let _ = wake.notified().now_or_never();
                tokio::select! {
                    biased;
                    hidden = shown.wait_for(|visible| !*visible) => {
                        if hidden.is_err() {
                            return;
                        }
                        continue;
                    }
                    again = changed(&repo, &mut events, &wake, scopes) => {
                        if !again {
                            return;
                        }
                        continue;
                    }
                    () = read(&core, &repo) => {}
                }
                if core
                    .update(|cx| sections::request_render(cx.editor(), b))
                    .is_err()
                    || !changed(&repo, &mut events, &wake, scopes).await
                {
                    return;
                }
            }
        })
    });
    Follower::keep(cx, b, task);
}

fn follow(cx: &mut Cx<'_>, b: BufferId, repo: RepoHandle, state: Arc<RefsState>) {
    follow_listing(
        cx,
        b,
        repo,
        SHOWN,
        Arc::clone(&state.wake),
        async move |core, repo| {
            let request = state.request.lock().clone();
            let read = async {
                let mut data = read_refs(repo, &request).await?;
                *state.error.lock() = None;
                if request.counts != Counts::Off {
                    let shown = state.shown.lock().clone();
                    data.prepare_counts(request.counts, shown.as_deref());
                    if data.lines().any(|r| r.count == RefCount::Pending) {
                        // A failed count must leave the successful ref listing installed.
                        *state.shown.lock() = Some(Arc::new(data.clone()));
                        core.update(|cx| sections::request_render(cx.editor(), b))?;
                        data = fill_counts(repo, &request, data).await?;
                    }
                }
                *state.shown.lock() = Some(Arc::new(data));
                Ok::<_, CmdError>(())
            };
            if let Err(err) = read.await {
                *state.error.lock() = Some(err.to_string());
            }
        },
    );
}

/// Wait for all watched scopes to settle so one scan covers the refresh. A failed snapshot
/// can report no refreshed scopes. Only a closed event channel returns `false`.
async fn changed(
    repo: &RepoHandle,
    events: &mut broadcast::Receiver<RepoEvent>,
    wake: &Notify,
    scopes: Scopes,
) -> bool {
    let mut changed = false;
    loop {
        let event = std::pin::pin!(events.recv());
        let woken = std::pin::pin!(wake.notified());
        match select(event, woken).await {
            Either::Left((
                Ok(RepoEvent::Snapshot {
                    scopes: refreshed,
                    pending,
                    ..
                }),
                _,
            )) => {
                changed |=
                    refreshed.intersects(scopes) || (refreshed.is_empty() && repo.snapshot().error.is_some());
                if changed && !pending.intersects(scopes) {
                    return true;
                }
            }
            Either::Left((Ok(_), _)) => {}
            Either::Left((Err(broadcast::error::RecvError::Lagged(_)), _)) | Either::Right(_) => return true,
            Either::Left((Err(broadcast::error::RecvError::Closed), _)) => return false,
        }
    }
}

fn refs_buffer(cx: &mut Cx<'_>, repo: &RepoHandle) -> Result<(BufferId, Arc<RefsState>), CmdError> {
    if let Some(b) = sections::find_view(cx.editor(), repo, REFS_MODE)
        && let Some(state) = cx
            .editor()
            .buffers
            .get(b)
            .and_then(|buf| buf.ext.get::<Arc<RefsState>>())
    {
        return Ok((b, Arc::clone(state)));
    }
    let state = Arc::new(RefsState::default());
    let view = RefsView {
        sections: Sections::new(cx.editor(), repo)?,
        state: Arc::clone(&state),
    };
    let name = format!("refs: {}", status::repo_name(repo));
    let b = sections::view_buffer(cx, repo, &name, Arc::new(view))?;
    if let Some(buffer) = cx.editor().buffers.get_mut(b) {
        buffer.ext.insert(Arc::clone(&state));
    }
    follow(cx, b, repo.clone(), Arc::clone(&state));
    Ok((b, state))
}

fn show_refs(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    args: Vec<String>,
    focus: Option<String>,
    counts: Option<Counts>,
) -> CmdResult {
    core.update(|cx| {
        let (b, state) = refs_buffer(cx, repo)?;
        {
            let mut request = state.request.lock();
            if let Some(focus) = focus {
                request.focus = focus;
            } else if request.focus.is_empty() {
                request.focus = "HEAD".to_owned();
            }
            request.args = args;
            if let Some(counts) = counts {
                request.counts = counts;
            }
        }
        state.wake.notify_one();
        if cx.editor().views.get(inv.view).is_some_and(|v| v.buffer == b) {
            return Ok(());
        }
        sections::first_rows(cx, b, |w, faces| {
            w.line(&RefsView::title(&state.request.lock().focus), Some(faces.heading));
        });
        sections::show_other(cx, b, true).map(drop)
    })?
}

async fn show_refs_head(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let args = args_of(&core, &inv, REFS_MENU)?;
    let repo = repository(&core, &inv).await?;
    show_refs(&core, &inv, &repo, args, Some("HEAD".to_owned()), None)
}

async fn show_refs_current(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let args = args_of(&core, &inv, REFS_MENU)?;
    let repo = repository(&core, &inv).await?;
    let focus = repo.snapshot().head.full_name().unwrap_or_else(|| "HEAD".into());
    show_refs(&core, &inv, &repo, args, Some(focus), None)
}

async fn show_refs_other(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let args = args_of(&core, &inv, REFS_MENU)?;
    let repo = repository(&core, &inv).await?;
    let names = ref_names(&repo).await?.all();
    let focus = choose_ref(&core, &inv, "Compare with", &names, None, RefInput::Revision).await?;
    if !names.contains(&focus) {
        crate::safety::chosen_commit(&repo, &focus).await?;
    }
    show_refs(&core, &inv, &repo, args, Some(focus), None)
}

async fn commit_count(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let args = args_of(&core, &inv, REFS_MENU)?;
    let repo = repository(&core, &inv).await?;
    let choices = ["all", "branch", "nil"].map(str::to_owned);
    let answer = choose(
        &core,
        &inv,
        "Show commit counts for",
        &choices,
        Some("branch"),
        true,
    )
    .await?;
    let counts = match answer.as_str() {
        "all" => Counts::All,
        "branch" => Counts::Branches,
        _ => Counts::Off,
    };
    show_refs(&core, &inv, &repo, args, None, Some(counts))
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let git = ned_core::mode::named(reg.editor(), sections::GIT_MODE)
        .ok_or_else(|| RegisterError::Invalid(Arc::from("the git-page mode is not defined")))?;
    let owner = reg.unit();
    reg.mode(ModeDef {
        lighter: Some(Arc::from("Refs")),
        ..sections::mode_def(REFS_MODE, git, owner, "A repository's refs.")
    })?;
    // Opening Tag must not wait for repository discovery. The commands still check their targets.
    define_predicate(
        reg,
        "git_has_tags",
        Predicate::Key(|k| {
            sections::repo_of(k.editor(), k.buffer()).is_none_or(|repo| repo.snapshot().head.has_tags)
        }),
    )?;
    define_predicate(
        reg,
        "git_has_remotes",
        Predicate::Key(|k| {
            sections::repo_of(k.editor(), k.buffer()).is_none_or(|repo| repo.snapshot().head.has_remotes)
        }),
    )?;
    let commands: [(&str, &str, AsyncRun); 10] = [
        (
            TAG_MENU,
            "Show the tag menu: create, release, delete and prune tags.",
            |c, i, _| Box::pin(async move { menus::open(&c, &i, TAG_MENU).await }),
        ),
        (
            "git.tag_create",
            "Create a tag on a branch or commit. The tag and revision prompts default to the tag, ref or \
             commit at point.",
            |c, i, a| Box::pin(tag_create(c, i, a)),
        ),
        (
            "git.tag_release",
            "Create a release tag on HEAD, named after the highest release tag.",
            |c, i, a| Box::pin(tag_release(c, i, a)),
        ),
        (
            "git.tag_delete",
            "Delete a tag. The tag defaults to the tag at point.",
            |c, i, a| Box::pin(tag_delete(c, i, a)),
        ),
        (
            "git.tag_prune",
            "Delete the tags a remote and this repository do not share. The remote prompt defaults to the \
             remote at point.",
            |c, i, a| Box::pin(tag_prune(c, i, a)),
        ),
        (
            REFS_MENU,
            "Show the show-refs menu: list the refs compared with HEAD, a branch or another ref.",
            |c, i, _| Box::pin(async move { menus::open(&c, &i, REFS_MENU).await }),
        ),
        (
            "git.show_refs_head",
            "List the refs compared with HEAD.",
            |c, i, a| Box::pin(show_refs_head(c, i, a)),
        ),
        (
            "git.show_refs_current",
            "List the refs compared with the current branch.",
            |c, i, a| Box::pin(show_refs_current(c, i, a)),
        ),
        (
            "git.show_refs_other",
            "List the refs compared with another branch. The revision defaults to the ref or commit at point.",
            |c, i, a| Box::pin(show_refs_other(c, i, a)),
        ),
        (
            "git.refs_commit_count",
            "Choose which refs show their commit counts.",
            |c, i, a| Box::pin(commit_count(c, i, a)),
        ),
    ];
    for (name, doc, run) in commands {
        reg.command(CommandDef::anywhere(name, doc, Handler::Async(run)))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ref_counts_follow_both_objects_even_when_the_names_and_short_ids_stay_the_same() {
        let mut old = parse_refs(
            "*\0refs/heads/main\0main\0aaaa\0aa\0\0Base\n \0refs/heads/topic\0topic\0bbbb\0bb\0\0Tip",
            "HEAD",
            &[],
        );
        old.local[0].count = RefCount::Ready(0);
        old.local[1].count = RefCount::Ready(3);
        let mut next = old.clone();
        next.local[1].oid = "bbcc".into();
        next.prepare_counts(Counts::Branches, Some(&old));
        assert_eq!(next.local[0].count, RefCount::Ready(0));
        assert_eq!(next.local[1].count, RefCount::Pending);

        let mut moved = old.clone();
        moved.local[0].oid = "aacc".into();
        moved.prepare_counts(Counts::Branches, Some(&old));
        assert!(moved.lines().all(|r| r.count == RefCount::Pending));
        old.local[0].head = false;
        let mut detached = old.clone();
        detached.prepare_counts(Counts::Branches, Some(&old));
        assert!(detached.lines().all(|r| r.count == RefCount::Pending));
    }
}
