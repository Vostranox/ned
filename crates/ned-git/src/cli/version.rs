// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ned_platform::fs::ssh::{ConnectionKey, RemoteName};
use ned_proc::{ChildContext, Jobs};
use parking_lot::Mutex;
use tokio::sync::OnceCell;

/// A program name is resolved on its host. A relative executable or PATH entry also depends on cwd.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ProgramKey {
    host: Option<ConnectionKey>,
    name: OsString,
    search_path: Option<OsString>,
    relative_to: Option<PathBuf>,
}

impl ProgramKey {
    pub(super) fn new(jobs: &Jobs, cwd: &Path, git: &OsStr, env: &[(OsString, Option<OsString>)]) -> Self {
        let host = RemoteName::parse(cwd).map(|name| name.key());
        let program = Path::new(git);
        let bare = program.file_name() == Some(git);
        // Remote jobs use the host's login PATH. Local jobs get the editor's current child environment.
        let search_path = if bare && host.is_none() {
            env.iter()
                .rev()
                .find(|(key, _)| ned_platform::env::same_name(key, OsStr::new("PATH")))
                .map_or_else(|| jobs.search_path(ChildContext::Git), |(_, value)| value.clone())
        } else {
            None
        };
        let relative = if bare {
            search_path
                .as_ref()
                // The lookup skips empty entries.
                .is_some_and(|path| {
                    std::env::split_paths(path).any(|dir| !dir.as_os_str().is_empty() && dir.is_relative())
                })
        } else {
            program.is_relative()
                && !program.starts_with("~")
                && !(host.is_some() && ned_platform::path::is_posix_absolute(program))
        };
        Self {
            host,
            name: git.to_owned(),
            search_path,
            relative_to: relative.then(|| cwd.to_owned()),
        }
    }

    /// Keep executable lookup identical for the probe and the job if the user changes PATH meanwhile.
    pub(super) fn spec(
        &self,
        inv: &super::Invocation,
        cwd: &Path,
        cancel: ned_base::CancelToken,
    ) -> ned_proc::JobSpec {
        let mut spec = inv.spec(&self.name, inv.cwd.as_deref().unwrap_or(cwd), cancel);
        let mut search_path = self.search_path.clone();
        // Anchor relative executable names and PATH entries to the original checkout.
        if inv.cwd.is_some()
            && let Some(base) = &self.relative_to
        {
            if let Some(path) = &self.search_path {
                let dirs = std::env::split_paths(path)
                    .filter(|dir| !dir.as_os_str().is_empty())
                    .map(|dir| ned_platform::path::join_argument(base, &dir));
                search_path = std::env::join_paths(dirs).ok();
            } else {
                spec.program =
                    ned_platform::path::join_argument(base, Path::new(&self.name)).into_os_string();
            }
        }
        if self.host.is_none() && Path::new(&self.name).file_name() == Some(self.name.as_os_str()) {
            spec.extra_env.push((OsString::from("PATH"), search_path));
        }
        spec
    }
}

/// Worktrees using the same executable share its probe, including simultaneous first opens.
#[derive(Debug, Default)]
pub(crate) struct Versions {
    programs: Mutex<HashMap<ProgramKey, Arc<OnceCell<GitVersion>>>>,
}

impl Versions {
    pub(super) fn cell(&self, key: &ProgramKey) -> Arc<OnceCell<GitVersion>> {
        let mut programs = self.programs.lock();
        if let Some(cell) = programs.get(key) {
            return Arc::clone(cell);
        }
        Arc::clone(programs.entry(key.clone()).or_default())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GitVersion {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

impl GitVersion {
    /// Early Git 2.38 could delete branches if a user removed every `update-ref` line during
    /// `rebase --update-refs`. See the [Git 2.39 release notes][notes].
    ///
    /// [notes]: https://github.com/git/git/blob/v2.39.0/Documentation/RelNotes/2.39.0.txt
    pub const MINIMUM: GitVersion = GitVersion::new(2, 39, 0);

    /// Hooks from the configuration (`hook.<name>.event`).
    pub const CONFIG_HOOKS: GitVersion = GitVersion::new(2, 54, 0);

    pub const fn new(major: u32, minor: u32, patch: u32) -> Self {
        Self { major, minor, patch }
    }

    /// Apple Git appends a build label and Git for Windows adds a `.windows.N` suffix.
    pub fn parse(out: &[u8]) -> Option<Self> {
        let text = std::str::from_utf8(out).ok()?;
        let version = text
            .trim()
            .strip_prefix("git version ")?
            .split_whitespace()
            .next()?;
        let mut fields = version.split('.');
        let major = fields.next()?.parse().ok()?;
        let minor = fields.next()?.parse().ok()?;
        let patch = match fields.next() {
            Some(field) => field.split('-').next()?.parse().ok()?,
            None => 0,
        };
        Some(Self::new(major, minor, patch))
    }

    pub fn is_supported(self) -> bool {
        self >= Self::MINIMUM
    }

    pub fn has_config_hooks(self) -> bool {
        self >= Self::CONFIG_HOOKS
    }
}

impl fmt::Display for GitVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worktrees_share_a_probe_only_on_the_same_host() {
        let versions = Versions::default();
        let jobs = Jobs::null();
        let cell = |dir: &str, git: &str| {
            versions.cell(&ProgramKey::new(&jobs, Path::new(dir), OsStr::new(git), &[]))
        };
        let remote = cell("/ssh:debian:/one", "git");
        assert!(Arc::ptr_eq(&remote, &cell("/ssh:debian:/two", "git")));
        assert!(!Arc::ptr_eq(&remote, &cell("/ssh:build:/one", "git")));
        assert!(!Arc::ptr_eq(&remote, &cell("/one", "git")));
        assert!(!Arc::ptr_eq(&remote, &cell("/ssh:debian:/one", "/opt/git")));
    }

    #[test]
    fn worktrees_share_a_probe_unless_path_names_a_relative_directory() {
        let versions = Versions::default();
        let jobs = Jobs::null();
        let cell = |dir: &str, entries: [&str; 2]| {
            let path = std::env::join_paths(entries).expect("a search path");
            let env = [(OsString::from("PATH"), Some(path))];
            versions.cell(&ProgramKey::new(&jobs, Path::new(dir), OsStr::new("git"), &env))
        };
        let bin = if ned_platform::RUNNING_ON_WINDOWS {
            r"C:\bin"
        } else {
            "/bin"
        };
        assert!(
            Arc::ptr_eq(&cell("/one", [bin, ""]), &cell("/two", [bin, ""])),
            "an empty entry names no directory"
        );
        assert!(!Arc::ptr_eq(
            &cell("/one", [bin, "tools"]),
            &cell("/two", [bin, "tools"])
        ));
    }

    #[test]
    fn changing_the_job_directory_keeps_the_probed_executable() {
        let jobs = Jobs::null();
        let root = Path::new("repo");
        let admin = Path::new("admin");
        let mut inv = crate::cli::Invocation::read(["cat-file", "--batch"]);
        inv.cwd = Some(admin.to_owned());
        let explicit = ProgramKey::new(&jobs, root, OsStr::new("tools/git"), &[]);
        let spec = explicit.spec(&inv, root, ned_base::CancelToken::detached());
        assert_eq!(spec.cwd, admin);
        assert_eq!(Path::new(&spec.program), root.join("tools/git"));

        let env = [(OsString::from("PATH"), Some(OsString::from("tools")))];
        let bare = ProgramKey::new(&jobs, root, OsStr::new("git"), &env);
        let spec = bare.spec(&inv, root, ned_base::CancelToken::detached());
        let path = spec.extra_env.iter().rev().find(|(key, _)| key == "PATH");
        assert_eq!(
            path.and_then(|(_, p)| p.as_deref()),
            Some(root.join("tools").as_os_str())
        );
    }

    #[test]
    fn versions_parse_on_every_platform() {
        assert_eq!(
            GitVersion::parse(b"git version 2.55.0\n"),
            Some(GitVersion::new(2, 55, 0))
        );
        assert_eq!(
            GitVersion::parse(b"git version 2.39.3 (Apple Git-146)"),
            Some(GitVersion::new(2, 39, 3))
        );
        assert_eq!(
            GitVersion::parse(b"git version 2.45.1.windows.1"),
            Some(GitVersion::new(2, 45, 1))
        );
        assert_eq!(GitVersion::parse(b"hg version 6"), None);
        assert_eq!(GitVersion::parse(b"git version 2.x.0"), None);
        assert_eq!(GitVersion::parse(b"git version 2"), None);
        assert_eq!(
            GitVersion::parse(b"git version 2.39.0.rc2"),
            Some(GitVersion::new(2, 39, 0))
        );
        assert_eq!(
            GitVersion::parse(b"git version 2.20"),
            Some(GitVersion::new(2, 20, 0))
        );
        assert!(GitVersion::MINIMUM.is_supported());
        assert!(!GitVersion::new(2, 38, 9).is_supported());
        let current = GitVersion::new(2, 55, 0);
        assert!(current.is_supported() && current.has_config_hooks());
        assert!(!GitVersion::new(2, 34, 9).is_supported());
        assert_eq!(current.to_string(), "2.55.0");
    }
}
