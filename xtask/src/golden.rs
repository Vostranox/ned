// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Each `golden_X` test target defines suite `X`, which must be unique across the workspace.

use std::collections::BTreeMap;

use anyhow::{Result, bail};

use crate::args::Args;
use crate::cargo::{self, Build, Graph};
use crate::isolated::Isolation;
use crate::oracles;
use crate::repo::Repo;
use crate::report::{self, Status};

#[derive(Debug)]
pub struct Target {
    pub package: String,
    pub name: String,
    pub features: Vec<String>,
}

pub fn run(repo: &Repo, mut args: Args) -> Result<Status> {
    if args.flag("list") {
        args.finish()?;
        return list(repo);
    }
    let filters = args.tail();
    let [suite] = args
        .positionals()?
        .try_into()
        .map_err(|_| report::usage("usage: golden <suite> [-- filters]"))?;
    run_suite(repo, &suite, &filters, false)
}

pub fn run_suite(repo: &Repo, suite: &str, filters: &[String], bless: bool) -> Result<Status> {
    let targets = targets(repo)?;
    let Some(target) = targets.get(&normalize(suite)) else {
        let known: Vec<&str> = targets.keys().map(String::as_str).collect();
        let oracle = repo.path(&format!("tests/data/oracles/{suite}"));
        let note = if oracle.is_dir() {
            format!("; its oracles are in {}", oracle.display())
        } else {
            String::new()
        };
        println!(
            "golden: no test target golden_{suite} yet{note} (defined suites: {})",
            if known.is_empty() {
                "none".to_owned()
            } else {
                known.join(", ")
            }
        );
        return Ok(Status::Fail);
    };
    let isolation = Isolation::new(repo)?;
    let mut build = Build::new(repo, ["test", "-p", &target.package, "--test", &target.name])?;
    build.add_required_features(&target.features);
    if bless {
        build.command().env("NED_BLESS", "1");
    }
    isolation.apply(build.command());
    if !filters.is_empty() {
        build.command().arg("--").args(filters);
    }
    Ok(Status::from_success(build.succeeds()?))
}

fn list(repo: &Repo) -> Result<Status> {
    let targets = targets(repo)?;
    let suites = oracles::suites(repo)?;
    let mut names: Vec<String> = targets.keys().cloned().collect();
    names.extend(suites.iter().map(|s| normalize(&s.name)));
    names.sort();
    names.dedup();
    println!("{:<16} {:<34} oracle provenance", "suite", "test target");
    for name in &names {
        let target = targets
            .get(name)
            .map_or_else(|| "-".to_owned(), |t| format!("{} {}", t.package, t.name));
        let oracle = suites.iter().find(|s| normalize(&s.name) == *name);
        let provenance = match oracle.map(|s| &s.provenance) {
            None => "-".to_owned(),
            Some(Ok(p)) => p.summary(),
            Some(Err(e)) => format!("PROBLEM: {e}"),
        };
        println!("{name:<16} {target:<34} {provenance}");
    }
    let problems = oracles::problems(&suites);
    println!(
        "{} oracle suite(s), {} test target(s)",
        suites.len(),
        targets.len()
    );
    Ok(report::problems("golden --list", &problems))
}

pub fn targets(repo: &Repo) -> Result<BTreeMap<String, Target>> {
    let metadata = cargo::metadata(&repo.root, Graph::MembersOnly)?;
    let found = metadata.members().flat_map(|package| {
        package
            .targets
            .iter()
            .filter(|t| t.name.starts_with("golden_") && t.kind.iter().any(|k| k == "test"))
            .map(|t| Target {
                package: package.name.clone(),
                name: t.name.clone(),
                features: t.required_features.clone(),
            })
    });
    by_suite(found)
}

fn by_suite(found: impl IntoIterator<Item = Target>) -> Result<BTreeMap<String, Target>> {
    let mut targets: BTreeMap<String, Target> = BTreeMap::new();
    for target in found {
        let suite = normalize(target.name.strip_prefix("golden_").unwrap_or(&target.name));
        if let Some(first) = targets.get(&suite) {
            bail!(
                "golden suite {suite} is defined twice: by {} ({}) and by {} ({}); keep one",
                first.package,
                first.name,
                target.package,
                target.name
            );
        }
        targets.insert(suite, target);
    }
    Ok(targets)
}

/// Suites are matched with `-` and `_` treated alike (`term-keys` is `golden_term_keys` too).
fn normalize(suite: &str) -> String {
    suite.replace('-', "_")
}
