// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::path::PathBuf;
use std::sync::Arc;

use ned_base::BufferId;
use ned_core::command::Args;
use ned_core::{AsyncCx, CmdError, CmdResult, Editor, Invocation};
use ned_git::RepoHandle;
use parking_lot::Mutex;
use rustc_hash::FxHashMap;

use super::SHORTSTAT_WIDTH;
use crate::log::{self, FILE_LOG_MODE, LOG_MODE};
use crate::menus::read_git;
use crate::sections;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Shortstat {
    pub files: u32,
    pub insertions: Option<u32>,
    pub deletions: Option<u32>,
}

impl Shortstat {
    /// Git can omit the insertion or deletion count from `--shortstat`.
    pub fn parse(line: &str) -> Option<Shortstat> {
        let mut stat = Shortstat::default();
        let mut parts = line.trim().split(", ");
        let files = parts.next()?;
        let (n, rest) = files.split_once(' ')?;
        if !rest.starts_with("file") {
            return None;
        }
        stat.files = n.parse().ok()?;
        for part in parts {
            let (n, rest) = part.split_once(' ')?;
            let n = n.parse().ok()?;
            if rest.starts_with("insertion") {
                stat.insertions = Some(n);
            } else if rest.starts_with("deletion") {
                stat.deletions = Some(n);
            }
        }
        Some(stat)
    }

    pub fn column(&self) -> String {
        let [add, del, files] = self.parts();
        format!("{add:>5} {del:>5}{files:>4}")
    }

    pub fn parts(&self) -> [String; 3] {
        [
            self.insertions.map(|n| format!("{n}+")).unwrap_or_default(),
            self.deletions.map(|n| format!("{n}-")).unwrap_or_default(),
            self.files.to_string(),
        ]
    }
}

/// Cache `None` when Git prints no counts, as for a merge.
#[derive(Default)]
pub struct Shortstats(Mutex<FxHashMap<String, Option<Shortstat>>>);

impl Shortstats {
    pub fn column(&self, oid: &str) -> String {
        match self.0.lock().get(oid) {
            Some(Some(stat)) => stat.column(),
            _ => " ".repeat(SHORTSTAT_WIDTH),
        }
    }

    pub fn get(&self, oid: &str) -> Option<Shortstat> {
        self.0.lock().get(oid).copied().flatten()
    }

    pub(super) fn missing(&self, oids: &[String]) -> Vec<String> {
        let known = self.0.lock();
        oids.iter().filter(|o| !known.contains_key(*o)).cloned().collect()
    }

    pub(super) fn record(&self, out: &str) {
        let mut known = self.0.lock();
        let mut current: Option<&str> = None;
        for line in out.lines() {
            let line = line.trim();
            if line.len() >= 40 && line.bytes().all(|b| b.is_ascii_hexdigit()) {
                current = Some(line);
                known.entry(line.to_owned()).or_default();
            } else if let (Some(oid), Some(stat)) = (current, Shortstat::parse(line)) {
                known.insert(oid.to_owned(), Some(stat));
            }
        }
    }
}

#[derive(Default)]
struct AllShortstats(FxHashMap<PathBuf, Arc<Shortstats>>);

pub fn shortstats_of(ed: &mut Editor, repo: &RepoHandle) -> Arc<Shortstats> {
    Arc::clone(
        ed.ext
            .get_or_default::<AllShortstats>()
            .0
            .entry(repo.paths().worktree.clone())
            .or_default(),
    )
}

fn shortstat_args(missing: &[String]) -> impl Iterator<Item = Vec<&str>> {
    ned_git::ops::path_batches(missing).map(|batch| {
        let mut args = vec!["show", "--format=%H", "--shortstat"];
        args.extend(batch.iter().map(String::as_str));
        args
    })
}

/// Check again when the log finishes loading so new commits get counts too.
pub async fn read_missing_shortstats(core: &AsyncCx, b: BufferId) -> CmdResult {
    let wanted = core.update(|cx| {
        let ed = cx.editor();
        let state = log::state_of(ed, b).filter(|s| s.margin().shortstat)?;
        let repo = sections::ui_buffer(ed, b).map(|m| m.repo().clone())?;
        let cache = shortstats_of(ed, &repo);
        let missing = cache.missing(&state.commits());
        Some((repo, cache, missing))
    })?;
    let Some((repo, cache, missing)) = wanted else {
        return Ok(());
    };
    for argv in shortstat_args(&missing) {
        let out = read_git(&repo, &argv).await?;
        cache.record(&out);
        core.update(|cx| sections::request_render(cx.editor(), b))?;
    }
    Ok(())
}

pub(super) fn supports_shortstat(ed: &Editor, b: BufferId) -> bool {
    ed.buffers.get(b).is_some_and(|buffer| {
        [LOG_MODE, FILE_LOG_MODE]
            .iter()
            .any(|name| ned_core::mode::named(ed, name) == Some(buffer.major))
    })
}

pub(super) async fn margin_toggle_shortstat(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let b = core.update(|cx| {
        log::close_unchanged_refresh(cx);
        let (b, _) = ned_core::list::grammar::point(cx, &inv).ok_or_else(|| CmdError::user("No buffer"))?;
        let ed = cx.editor();
        // Reflog sections use selectors, but the cache needs commit hashes.
        if !supports_shortstat(ed, b) {
            return Err(CmdError::user("Not a log buffer"));
        }
        log::change_margin(cx, &inv, |margin| {
            margin.shown = true;
            margin.shortstat = !margin.shortstat;
        })?;
        Ok(b)
    })??;
    read_missing_shortstats(&core, b).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cold_default_log_splits_without_losing_commits() {
        let ids: Vec<_> = (0..log::LIMIT).map(|i| format!("{i:040x}")).collect();
        let batches: Vec<_> = shortstat_args(&ids).collect();
        assert!(batches.len() > 1);
        assert!(
            batches
                .iter()
                .flat_map(|args| &args[3..])
                .copied()
                .eq(ids.iter().map(String::as_str))
        );
    }
}
