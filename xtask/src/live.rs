// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Live suites use ignored tests so ordinary test runs never start real tools.
//! One installed tool is enough to run a suite. Each test must skip missing tools.

use std::collections::BTreeMap;

use anyhow::{Result, bail};

use crate::args::Args;
use crate::cargo::{self, Build, Graph};
use crate::isolated::Isolation;
use crate::repo::Repo;
use crate::report::{self, Status};

struct Suite {
    name: &'static str,
    tools: &'static [&'static str],
}

const SUITES: &[Suite] = &[Suite {
    name: "lsp",
    tools: &["clangd", "rust-analyzer", "zls"],
}];

#[derive(Debug)]
struct Target {
    package: String,
    name: String,
    features: Vec<String>,
}

pub fn run(repo: &Repo, args: Args) -> Result<Status> {
    let suites = args.positionals()?;
    if suites.is_empty() {
        let known: Vec<&str> = SUITES.iter().map(|suite| suite.name).collect();
        return Err(report::usage(format!(
            "usage: live <suite>… ({})",
            known.join(", ")
        )));
    }
    let targets = targets(repo)?;
    let mut status = Status::Pass;
    for suite in &suites {
        status = status.and(run_suite(repo, suite, &targets)?);
    }
    Ok(status)
}

fn run_suite(repo: &Repo, name: &str, targets: &BTreeMap<String, Target>) -> Result<Status> {
    let Some(suite) = SUITES.iter().find(|suite| suite.name == name) else {
        let known: Vec<&str> = SUITES.iter().map(|suite| suite.name).collect();
        println!("live: no suite {name} (suites: {})", known.join(", "));
        return Ok(Status::Fail);
    };
    let Some(target) = targets.get(name) else {
        bail!("`cargo xtask live {name}` is not implemented yet");
    };
    let (installed, missing): (Vec<&str>, Vec<&str>) = suite.tools.iter().partition(|tool| on_path(tool));
    if installed.is_empty() {
        println!(
            "live {name}: skipped: none of {} is installed",
            suite.tools.join(", ")
        );
        return Ok(Status::Pass);
    }
    let skipped = if missing.is_empty() {
        String::new()
    } else {
        format!("; {} not installed, skipped", missing.join(", "))
    };
    println!("live {name}: {}{skipped}", installed.join(", "));
    let isolation = Isolation::new(repo)?;
    let mut build = Build::new(repo, ["test", "-p", &target.package, "--test", &target.name])?;
    build.add_required_features(&target.features);
    isolation.apply(build.command());
    build
        .command()
        .args(["--", "--ignored", "--nocapture", "--test-threads=1"]);
    Ok(Status::from_success(build.succeeds()?))
}

fn on_path(tool: &str) -> bool {
    crate::cmd::which(tool).is_some()
}

fn targets(repo: &Repo) -> Result<BTreeMap<String, Target>> {
    let metadata = cargo::metadata(&repo.root, Graph::MembersOnly)?;
    let mut targets = BTreeMap::new();
    for package in metadata.members() {
        let live = package
            .targets
            .iter()
            .filter(|t| t.name.starts_with("live_") && t.kind.iter().any(|k| k == "test"));
        for target in live {
            let suite = target
                .name
                .strip_prefix("live_")
                .unwrap_or(&target.name)
                .replace('_', "-");
            let found = Target {
                package: package.name.clone(),
                name: target.name.clone(),
                features: target.required_features.clone(),
            };
            if let Some(first) = targets.insert(suite.clone(), found) {
                bail!(
                    "live suite {suite} is defined twice: by {} ({}) and by {}",
                    first.package,
                    first.name,
                    package.name
                );
            }
        }
    }
    Ok(targets)
}
