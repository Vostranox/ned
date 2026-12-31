// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Reshelving rewrites unpublished history at one-minute intervals. The default start
//! puts the last commit in the previous minute.

use ned_core::command::Args;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::shell::ShellKind;
use ned_core::{AsyncCx, CmdError, CmdResult, Invocation};
use ned_git::cli::Invocation as GitInvocation;
use ned_git::repo::class::Classes;
use ned_git::{RepoHandle, Scopes, WriteOp};
use ned_platform::time::{UTC, civil_from_days, days_from_civil, local};
use rustc_hash::FxHashSet;

use crate::menus::{args_of, read_git, read_text, repository};
use crate::process_buffer::{self, GitRun};
use crate::safety::Plan;
use crate::sections;
use crate::suffixes::{arg_value, register};

const REBASE_MENU: &str = "git.rebase";

const HISTORY: &str = "git-reshelve";

const CLASSES: Classes = Classes::REFS.union(Classes::WORKTREE).union(Classes::INDEX);

fn format_date(secs: i64) -> String {
    let zone = local().unwrap_or(&UTC);
    let offset = zone.offset_at(secs);
    let local = secs + i64::from(offset);
    let (y, m, d) = civil_from_days(local.div_euclid(86_400));
    let s = local.rem_euclid(86_400);
    let sign = if offset < 0 { '-' } else { '+' };
    let minutes = offset.unsigned_abs() / 60;
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02} {sign}{:02}{:02}",
        s / 3600,
        s % 3600 / 60,
        s % 60,
        minutes / 60,
        minutes % 60
    )
}

fn month_days(y: i64, m: i64) -> i64 {
    match m {
        2 if y % 4 == 0 && (y % 100 != 0 || y % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

fn field(text: &str, range: std::ops::RangeInclusive<i64>) -> Option<i64> {
    let n = text.parse().ok()?;
    range.contains(&n).then_some(n)
}

fn zone_offset(zone: &str) -> Option<i64> {
    let (sign, digits) = zone.split_at_checked(1)?;
    if digits.len() != 4 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let (hours, minutes) = digits.split_at(2);
    let secs = field(hours, 0..=23)? * 3600 + field(minutes, 0..=59)? * 60;
    match sign {
        "+" => Some(secs),
        "-" => Some(-secs),
        _ => None,
    }
}

/// Accept `@SECONDS` or `%F %T %z`, defaulting to the local zone.
fn parse_date(text: &str) -> Option<i64> {
    let text = text.trim();
    if let Some(secs) = text.strip_prefix('@') {
        return secs.parse().ok();
    }
    let mut parts = text.split_whitespace();
    let mut ymd = parts.next()?.splitn(3, '-');
    let y = field(ymd.next()?, 0..=9999)?;
    let m = field(ymd.next()?, 1..=12)?;
    let d = field(ymd.next()?, 1..=month_days(y, m))?;
    let mut hms = parts.next().unwrap_or("00:00:00").splitn(3, ':');
    let h = field(hms.next()?, 0..=23)?;
    let min = hms.next().map_or(Some(0), |t| field(t, 0..=59))?;
    let sec = hms.next().map_or(Some(0), |t| field(t, 0..=59))?;
    let wall = days_from_civil(y, m, d) * 86_400 + h * 3600 + min * 60 + sec;
    let offset = match parts.next() {
        Some(zone) => zone_offset(zone)?,
        None => i64::from(local().unwrap_or(&UTC).offset_at(wall)),
    };
    if parts.next().is_some() {
        return None;
    }
    Some(wall - offset)
}

fn on_minute(secs: i64, minutes: i64) -> i64 {
    secs - secs.rem_euclid(60) + minutes * 60
}

/// Walk parents before children. Exclude the other parents of merges from
/// filter-branch too, so their entire histories retain their object IDs.
fn descendants<'a>(graph: &'a str, start: &str) -> (Vec<&'a str>, Vec<String>) {
    let mut included = FxHashSet::default();
    let mut commits = Vec::new();
    let mut exclude = Vec::new();
    for line in graph.lines() {
        let mut parents = line.split(' ');
        let Some(oid) = parents.next() else { continue };
        if oid == start || parents.clone().any(|p| included.contains(p)) {
            exclude.extend(parents.filter(|p| !included.contains(p)).map(|p| format!("^{p}")));
            included.insert(oid);
            commits.push(oid);
        }
    }
    (commits, exclude)
}

/// `commits` must be oldest first.
fn env_filter(commits: &[&str], first: i64) -> String {
    let cases: Vec<String> = commits
        .iter()
        .zip(0..)
        .map(|(rev, i)| {
            let date = first + i * 60;
            format!("{rev}) export GIT_AUTHOR_DATE=\"{date}\"; export GIT_COMMITTER_DATE=\"{date}\";;")
        })
        .collect();
    format!("case $GIT_COMMIT in {} *) exit 1;; esac", cases.join(" "))
}

async fn rewrite(
    core: &AsyncCx,
    repo: &RepoHandle,
    plan: &Plan,
    exclude: Vec<String>,
    commits: &[&str],
    first: i64,
    keyid: Option<&str>,
) -> CmdResult {
    let branch = plan
        .branch()
        .ok_or_else(|| CmdError::user("Refusing to reshelve detached head"))?;
    let tip = plan.tip()?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let id = format!("ned-reshelve-{}-{}", std::process::id(), stamp.as_nanos());
    let namespace = format!("refs/ned/reshelve/{id}");
    let mut argv = vec![
        "filter-branch".to_owned(),
        "--original".to_owned(),
        namespace.clone(),
        "-d".to_owned(),
        format!(".{id}"),
        "--env-filter".to_owned(),
        env_filter(commits, first),
    ];
    // Unlike commit and rebase, commit-tree needs an explicit request to sign.
    let sign = match keyid {
        Some(key) => Some(format!("--gpg-sign={key}")),
        None => {
            let value = read_git(repo, &["config", "--bool", "--default=false", "commit.gpgsign"]).await?;
            (value.trim() == "true").then(|| "--gpg-sign".to_owned())
        }
    };
    if let Some(sign) = sign {
        let sign = ShellKind::Posix.quote(&sign);
        argv.push("--commit-filter".to_owned());
        argv.push(format!("git commit-tree {sign} \"$@\";"));
    }
    argv.push(format!("refs/heads/{branch}"));
    argv.extend(exclude);
    argv.push("--".to_owned());
    // Without it filter-branch warns of its gotchas and waits ten seconds.
    let inv = GitInvocation::new(CLASSES, argv).env("FILTER_BRANCH_SQUELCH_WARNING", Some("1".into()));
    let op = WriteOp::raw(inv).only_if(plan.clone().still(repo));
    let ran = process_buffer::run(core, repo, GitRun::Write(op)).await;
    let backup = format!("{namespace}/refs/heads/{branch}");
    if ran.is_ok() && crate::safety::commit_of(repo, &backup).await?.is_some() {
        let delete = GitInvocation::new(Classes::REFS, ["update-ref", "-d", backup.as_str(), tip]);
        process_buffer::run(core, repo, GitRun::Write(WriteOp::raw(delete))).await?;
    }
    core.update(|_| sections::rescan(repo, Scopes::all()))?;
    ran.map(drop)
}

async fn reshelve_since(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    crate::log::will_select(&core, &inv)?;
    let repo = repository(&core, &inv).await?;
    let plan = Plan::rewrite(&core, &inv, &repo, "nothing was reshelved").await?;
    plan.branch()
        .ok_or_else(|| CmdError::user("Refusing to reshelve detached head"))?;
    let commit = crate::log::read_commit(&core, &inv, &repo, "Change dates starting at").await?;
    let commit = crate::rebase::ancestor(&repo, &commit, plan.tip()?).await?;
    let parent = crate::rebase::first_parent(&repo, &commit, &commit).await?;
    let start = parent.as_ref().map(|oid| format!("{oid}..")).unwrap_or_default();
    let range = format!("{start}{}", plan.tip()?);
    let graph = read_git(
        &repo,
        &["rev-list", "--reverse", "--topo-order", "--parents", &range, "--"],
    )
    .await?;
    let (commits, exclude) = descendants(&graph, &commit);
    let count = commits.len() as i64;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX));
    let initial = format_date(on_minute(now, -count));
    // Offer the minute after the parent's author date as the first history choice.
    if let Some(parent) = parent
        && let Ok(at) = read_git(&repo, &["log", "-1", "--format=%at", &parent]).await
        && let Ok(at) = at.trim().parse::<i64>()
    {
        let after = format_date(on_minute(at, 1));
        core.update(|cx| ned_core::prompt::history::add(cx, HISTORY, &after))?;
    }
    let answer = read_text(&core, &inv, "Date for first commit: ", &initial, Some(HISTORY)).await?;
    let first = parse_date(&answer).ok_or_else(|| CmdError::user(format!("Not a date: {answer}")))?;
    let args = args_of(&core, &inv, REBASE_MENU)?;
    let keyid = arg_value(&args, "--gpg-sign=");
    rewrite(&core, &repo, &plan, exclude, &commits, first, keyid).await
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    register(
        reg,
        &[(
            "git.reshelve_since",
            "Give a commit picked and the commits above it new dates, a minute apart from the one read. The \
             revision defaults to the ref or commit at point.",
            |c, i, a| Box::pin(reshelve_since(c, i, a)),
        )],
    )
}
