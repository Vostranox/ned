// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `cargo xtask tracked`: check the entries a commit of the whole tree would include.

use std::collections::BTreeSet;
use std::fs;

use anyhow::{Context, Result};

use crate::args::Args;
use crate::repo::Repo;
use crate::report::{self, Status};
use crate::tree;

pub fn run(repo: &Repo, args: Args) -> Result<Status> {
    args.finish()?;
    check(repo)
}

pub fn check(repo: &Repo) -> Result<Status> {
    let Some(listing) = tree::git_files(&repo.root, &["--cached", "--others", "--exclude-standard"])? else {
        println!("tracked: skipped (no Git work tree)");
        return Ok(Status::Pass);
    };
    let file = repo.path("xtask/data/tracked.txt");
    let text = fs::read_to_string(&file).with_context(|| format!("cannot read {}", file.display()))?;
    let expected: BTreeSet<_> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect();
    let mut problems: Vec<String> = listing
        .not_utf8
        .iter()
        .map(|path| format!("path {path:?} is not UTF-8; rename it"))
        .collect();
    for path in &listing.paths {
        let mut parts = path.split('/');
        let top = parts.next().unwrap_or_default();
        let unexpected_doc = top == "docs"
            && parts
                .next()
                .is_some_and(|name| !expected.contains(format!("docs/{name}").as_str()));
        if !expected.contains(top) || unexpected_doc {
            problems.push(format!("unexpected path {path:?}"));
        }
    }
    Ok(report::problems("tracked", &problems))
}
