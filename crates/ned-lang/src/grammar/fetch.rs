// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Fetch a pinned grammar into a temporary sibling and rename it into place
//! so an interrupted checkout never exposes a partial source tree.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::GrammarError;
use super::dynamic::{CallResult, CompilerCall};

#[derive(Clone, Copy, Debug)]
pub(crate) struct GitSource<'a> {
    pub(crate) name: &'a str,
    pub(crate) url: &'a str,
    pub(crate) rev: &'a str,
}

/// Background Git maintenance could still be writing to `.git` when we remove it.
const QUIET_REPOSITORY: [&str; 6] = [
    "-c",
    "maintenance.auto=false",
    "-c",
    "gc.auto=0",
    // The sources as the repository holds them: Git for Windows' system `core.autocrlf=true` would check
    // them out with CRLF line ends (a grammar's tests compare its files' bytes).
    "-c",
    "core.autocrlf=false",
];

/// Limit stalls because the blocking installer checks cancellation only between programs.
const STALL_LIMIT: [&str; 4] = ["-c", "http.lowSpeedLimit=1000", "-c", "http.lowSpeedTime=30"];

/// Blocking file-system work in `start`, `finish` and `abandon`.
#[derive(Debug)]
pub(crate) struct Fetch {
    name: Arc<str>,
    url: String,
    rev: String,
    work: PathBuf,
    dest: PathBuf,
}

impl Fetch {
    pub(crate) fn start(
        source: &GitSource<'_>,
        dest: &Path,
        git: &OsString,
    ) -> Result<(Self, Vec<CompilerCall>), GrammarError> {
        let dest = std::path::absolute(dest).map_err(|e| io_error(dest, e))?;
        let parent = dest.parent().unwrap_or(&dest);
        fs::create_dir_all(parent).map_err(|e| io_error(parent, e))?;
        let work = parent.join(format!(
            ".fetch-{}-{}",
            source.name,
            super::dynamic::unique_suffix()
        ));
        let in_work = |rest: &[&str]| -> Vec<OsString> {
            let mut args = vec![OsString::from("-C"), work.as_os_str().to_owned()];
            args.extend(QUIET_REPOSITORY.iter().chain(rest).map(OsString::from));
            args
        };
        let mut init: Vec<OsString> = QUIET_REPOSITORY.iter().map(OsString::from).collect();
        init.extend(["init".into(), "--quiet".into(), work.as_os_str().to_owned()]);
        // `--` keeps a repository or revision that starts with `-` from being read as an option.
        let mut fetch = in_work(
            &[
                &STALL_LIMIT[..],
                &["fetch", "--quiet", "--depth", "1", "--no-tags", "--"],
            ]
            .concat(),
        );
        fetch.extend([OsString::from(source.url), OsString::from(source.rev)]);
        let checkout = in_work(&["switch", "--quiet", "--detach", "FETCH_HEAD"]);
        let runs = [init, fetch, checkout]
            .into_iter()
            .map(|args| CompilerCall {
                program: git.clone(),
                args,
                dir: parent.to_path_buf(),
                env: Vec::new(),
            })
            .collect();
        let fetch = Self {
            name: Arc::from(source.name),
            url: source.url.to_owned(),
            rev: source.rev.to_owned(),
            work,
            dest,
        };
        Ok((fetch, runs))
    }

    pub(crate) fn check(&self, ran: io::Result<CallResult>) -> Result<(), GrammarError> {
        let result = ran.map_err(|source| GrammarError::Git {
            name: Arc::clone(&self.name),
            source,
        })?;
        if result.success {
            return Ok(());
        }
        Err(GrammarError::Fetch {
            name: Arc::clone(&self.name),
            message: self.explain(&result.output),
        })
    }

    fn explain(&self, output: &str) -> String {
        let (url, rev) = (&self.url, &self.rev);
        let has = |needles: &[&str]| needles.iter().any(|n| output.contains(n));
        if has(&["couldn't find remote ref", "not our ref", "no such remote ref"]) {
            format!("{url} has no revision {rev}")
        } else if has(&[
            "Repository not found",
            "could not read Username",
            "does not appear to be a git repository",
            "does not exist",
        ]) {
            format!("no repository at {url} (or it needs a login)")
        } else if has(&[
            "Could not resolve host",
            "Failed to connect",
            "Connection timed out",
        ]) {
            let line = super::dynamic::tail(output, 1);
            let why = line.rsplit_once("': ").map_or(line.as_str(), |(_, why)| why);
            format!("cannot reach {url}: {why}")
        } else {
            super::dynamic::tail(output, 6)
        }
    }

    /// Keep a concurrent checkout of the same revision unless explicitly rebuilding.
    /// Replacing it would also discard any build stamps another pack has written.
    pub(crate) fn finish(self, replace: bool) -> Result<(), GrammarError> {
        let placed = place_checkout(&self.work, &self.dest, replace);
        self.abandon();
        placed
    }

    pub(crate) fn tree(&self) -> &Path {
        &self.work
    }

    pub(crate) fn abandon(&self) {
        let _ = fs::remove_dir_all(&self.work);
    }
}

/// Release the lock before deleting the old tree so other checkouts can proceed.
pub(super) fn place_checkout(work: &Path, dest: &Path, replace: bool) -> Result<(), GrammarError> {
    let dot_git = work.join(".git");
    fs::remove_dir_all(&dot_git).map_err(|e| io_error(&dot_git, e))?;
    let lock = lock_publication(dest)?;
    if !dest.is_dir() {
        return fs::rename(work, dest).map_err(|e| io_error(dest, e));
    }
    if !replace {
        return Ok(());
    }
    let old = dest.with_file_name(format!(".previous-{}", super::dynamic::unique_suffix()));
    fs::rename(dest, &old).map_err(|e| io_error(dest, e))?;
    if let Err(e) = fs::rename(work, dest) {
        fs::rename(&old, dest).map_err(|restore| io_error(&old, restore))?;
        return Err(io_error(dest, e));
    }
    drop(lock);
    let _ = fs::remove_dir_all(old);
    Ok(())
}

/// Keep the file open to prevent another process from replacing `dest`.
pub(super) fn lock_publication(dest: &Path) -> Result<fs::File, GrammarError> {
    let lock_path = publish_lock(dest);
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .map_err(|e| io_error(&lock_path, e))?;
    lock.lock().map_err(|e| io_error(&lock_path, e))?;
    Ok(lock)
}

fn publish_lock(dest: &Path) -> PathBuf {
    let name = dest.file_name().map(|n| n.to_string_lossy()).unwrap_or_default();
    dest.with_file_name(format!(".{name}.publish.lock"))
}

fn io_error(path: &Path, source: io::Error) -> GrammarError {
    GrammarError::Io {
        path: path.to_owned(),
        source,
    }
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;
    use crate::grammar::dynamic::{LocalRunner, Runner};

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ned-fetch-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("a scratch directory");
        dir
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(["-c", "user.name=ned", "-c", "user.email=ned@invalid"])
            .args(args)
            .current_dir(dir)
            .env("GIT_CEILING_DIRECTORIES", dir.parent().expect("a parent"))
            .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
            .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn fetch(
        source: &GitSource<'_>,
        dest: &Path,
        git_program: &str,
        replace: bool,
    ) -> Result<(), GrammarError> {
        let (fetch, runs) = Fetch::start(source, dest, &git_program.into())?;
        match runs
            .iter()
            .try_for_each(|call| fetch.check(LocalRunner.run(call)))
        {
            Ok(()) => fetch.finish(replace),
            Err(err) => {
                fetch.abandon();
                Err(err)
            }
        }
    }

    #[test]
    fn a_pinned_revision_is_fetched_shallow_without_its_git_directory() {
        let root = scratch("pinned");
        let repo = root.join("repo");
        fs::create_dir_all(repo.join("src")).expect("the repo");
        git(&root, &["init", "--quiet", "repo"]);
        fs::write(repo.join("src/parser.c"), "int one;\n").expect("written");
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "one"]);
        let pinned = git(&repo, &["rev-parse", "HEAD"]);
        fs::write(repo.join("src/parser.c"), "int two;\n").expect("written");
        git(&repo, &["commit", "-qam", "two"]);

        let url = format!("file://{}", repo.display());
        let dest = root.join("sources/x");
        let source = GitSource {
            name: "x",
            url: &url,
            rev: &pinned,
        };
        fetch(&source, &dest, "git", false).expect("fetched");
        assert_eq!(
            fs::read_to_string(dest.join("src/parser.c")).expect("checked out"),
            "int one;\n"
        );
        assert!(!dest.join(".git").exists(), "the git directory is dropped");
        let scratch_left = |dir: &Path| {
            fs::read_dir(dir)
                .expect("the sources directory")
                .filter_map(|e| Some(e.ok()?.file_name().to_string_lossy().into_owned()))
                .filter(|name| name.starts_with(".fetch-"))
                .count()
        };

        fs::write(dest.join("mark"), "").expect("written");
        fetch(&source, &dest, "git", false).expect("fetched again");
        assert!(dest.join("mark").exists(), "the tree in place is kept");
        fetch(&source, &dest, "git", true).expect("fetched anew");
        assert!(!dest.join("mark").exists(), "a rebuild replaces it");
        assert_eq!(
            scratch_left(&root.join("sources")),
            0,
            "no temporary tree is left"
        );

        let missing = GitSource {
            name: "x",
            url: "file:///nonexistent/ned-grammar",
            rev: "HEAD",
        };
        let failed = fetch(&missing, &root.join("sources/y"), "git", false);
        assert!(matches!(failed, Err(GrammarError::Fetch { .. })), "{failed:?}");
        assert!(
            !root.join("sources/y").exists(),
            "nothing is left under the final name"
        );
        let option = GitSource {
            name: "x",
            url: "--upload-pack=touch ned-injected",
            rev: "HEAD",
        };
        let refused = fetch(&option, &root.join("sources/o"), "git", false);
        assert!(matches!(refused, Err(GrammarError::Fetch { .. })), "{refused:?}");
        assert!(
            !root.join("sources/ned-injected").exists(),
            "a repository is never an option"
        );
        let no_git = fetch(&missing, &root.join("sources/z"), "/nonexistent/git", false);
        assert!(matches!(no_git, Err(GrammarError::Git { .. })), "{no_git:?}");
        assert_eq!(
            scratch_left(&root.join("sources")),
            0,
            "failures leave no temporary tree"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_failed_replacement_restores_the_previous_checkout() {
        let root = scratch("restore");
        let dest = root.join("tree");
        let work = dest.join("staged");
        fs::create_dir_all(work.join(".git")).unwrap();
        fs::write(dest.join("marker"), "live").unwrap();
        // Moving the old tree aside also moves this staged path, so publication fails.
        assert!(place_checkout(&work, &dest, true).is_err());
        assert!(dest.join("marker").is_file());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn relative_checkout_paths_are_absolute_in_child_arguments() {
        let source = GitSource {
            name: "c",
            url: "repo",
            rev: "HEAD",
        };
        let (fetch, calls) = Fetch::start(&source, Path::new("tree"), &"git".into()).unwrap();
        assert!(fetch.work.is_absolute());
        assert!(calls.iter().all(|call| call.dir.is_absolute()));
    }
}
