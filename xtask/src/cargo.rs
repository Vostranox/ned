// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Use `Build` for commands that compile so they hold job tokens and share caches.

use std::collections::BTreeMap;
use std::env;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::jobs::{self, JobTokens};
use crate::repo::Repo;
use crate::{cmd, isolated};

/// Keep the fast build free of Zig while enabling the WebSocket framing used by `ned-agents`.
pub const FAST_FEATURES: &[&str] = &[
    "--no-default-features",
    "--features",
    "ned-lua/lua54,ned-search/pcre2,ned-rpc/ws",
];

/// Cargo rejects `ned-rpc/ws` for `ned` alone because `ned-rpc` is an indirect dependency.
pub const FAST_APP_FEATURES: &[&str] = &[
    "--no-default-features",
    "--features",
    "ned-lua/lua54,ned-search/pcre2",
];

/// `--workspace` includes the Zig build even though it isn't a default member.
pub const FAST_PACKAGES: &[&str] = &["--workspace", "--exclude", "ned-vt-sys"];

pub fn command_in(dir: &Path) -> Command {
    let mut cmd = Command::new(env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
    cmd.current_dir(dir);
    cmd
}

pub fn command(repo: &Repo) -> Command {
    command_in(&repo.root)
}

#[derive(Debug)]
pub struct Build {
    cmd: Command,
    _tokens: JobTokens,
}

impl Build {
    pub fn new<I, S>(repo: &Repo, args: I) -> Result<Build>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        Self::new_in(&repo.root, args)
    }

    pub fn new_in<I, S>(dir: &Path, args: I) -> Result<Build>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let tokens = JobTokens::acquire_for_build()?;
        let jobs = tokens.count().to_string();
        let mut cmd = command_in(dir);
        cmd.args(args)
            .env("CARGO_BUILD_JOBS", &jobs)
            .env(jobs::HELD_BY_PARENT, &jobs)
            // The build may lack write access to the crate's `proptest-regressions/`.
            .env("PROPTEST_DISABLE_FAILURE_PERSISTENCE", "1");
        crate::cache::apply(&mut cmd);
        Ok(Build { cmd, _tokens: tokens })
    }

    pub fn command(&mut self) -> &mut Command {
        &mut self.cmd
    }

    pub(crate) fn add_required_features(&mut self, features: &[String]) {
        if !features.is_empty() {
            self.command().args(["--features", &features.join(",")]);
        }
    }

    pub fn succeeds(mut self) -> Result<bool> {
        if self.runs_code() {
            isolated::check_home(&self.cmd)?;
        }
        println!("$ {}", cmd::describe(&self.cmd));
        Ok(cmd::status(&mut self.cmd)?.success())
    }

    fn runs_code(&self) -> bool {
        let mut args = self.cmd.get_args().take_while(|arg| *arg != "--");
        args.next()
            .is_some_and(|sub| ["test", "bench", "run"].iter().any(|run| sub == *run))
            && !args.any(|arg| arg == "--no-run")
    }

    /// Add `--no-run` for test builds. `tests_only` filters the resulting executables.
    pub fn executables(mut self, tests_only: bool) -> Result<BTreeMap<String, PathBuf>> {
        self.cmd.arg("--message-format=json-render-diagnostics");
        println!("$ {}", cmd::describe(&self.cmd));
        let out = self
            .cmd
            .stderr(Stdio::inherit())
            .output()
            .context("cannot run cargo")?;
        if !out.status.success() {
            bail!("`{}` failed ({})", cmd::describe(&self.cmd), out.status);
        }
        let mut executables = BTreeMap::new();
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            let Ok(message) = serde_json::from_str::<ArtifactMessage>(line) else {
                continue;
            };
            let is_test = message.profile.is_some_and(|p| p.test);
            if let Some(exe) = message.executable.filter(|_| is_test || !tests_only) {
                executables.insert(message.target.name, exe);
            }
        }
        Ok(executables)
    }
}

#[derive(Deserialize)]
struct ArtifactMessage {
    target: ArtifactTarget,
    profile: Option<ArtifactProfile>,
    executable: Option<PathBuf>,
}

#[derive(Deserialize)]
struct ArtifactTarget {
    name: String,
}

#[derive(Deserialize)]
struct ArtifactProfile {
    test: bool,
}

#[derive(Debug, Deserialize)]
pub struct Metadata {
    pub packages: Vec<Package>,
    pub workspace_members: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct Package {
    pub name: String,
    pub version: String,
    pub id: String,
    pub license: Option<String>,
    pub license_file: Option<PathBuf>,
    pub targets: Vec<Target>,
    #[serde(default)]
    pub dependencies: Vec<Dependency>,
}

#[derive(Debug, Deserialize)]
pub struct Dependency {
    /// The package name, even when the dependency is renamed.
    pub name: String,
    #[serde(default)]
    pub optional: bool,
}

#[derive(Debug, Deserialize)]
pub struct Target {
    pub name: String,
    pub kind: Vec<String>,
    #[serde(rename = "required-features", default)]
    pub required_features: Vec<String>,
}

impl Metadata {
    pub fn members(&self) -> impl Iterator<Item = &Package> {
        self.packages
            .iter()
            .filter(|p| self.workspace_members.contains(&p.id))
    }

    pub fn dependencies(&self) -> impl Iterator<Item = &Package> {
        self.packages
            .iter()
            .filter(|p| !self.workspace_members.contains(&p.id))
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Graph {
    MembersOnly,
    /// Metadata builds nothing, so it can include mutually exclusive Lua backends.
    AllFeatures,
}

pub fn metadata(dir: &Path, graph: Graph) -> Result<Metadata> {
    let mut cmd = command_in(dir);
    cmd.args(["metadata", "--format-version", "1"]);
    match graph {
        Graph::MembersOnly => cmd.arg("--no-deps"),
        Graph::AllFeatures => cmd.arg("--all-features"),
    };
    let json = cmd::stdout(&mut cmd)?;
    serde_json::from_str(&json).context("cannot parse `cargo metadata` output")
}
