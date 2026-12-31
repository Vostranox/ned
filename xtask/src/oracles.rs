// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Read capture provenance for imported oracles and local test vectors.

use std::fs;
use std::path::Path;

use anyhow::Result;
use serde::Deserialize;

use crate::repo::Repo;
use crate::tree;

#[derive(Debug)]
pub struct Suite {
    pub name: String,
    pub root: &'static str,
    pub provenance: Result<Provenance, String>,
}

#[derive(Debug, Deserialize)]
pub struct Provenance {
    /// Must equal the directory name.
    pub suite: String,
    pub capture: Capture,
    pub emacs: Emacs,
    pub command: Vec<CommandLine>,
}

#[derive(Debug, Deserialize)]
pub struct Capture {
    /// `YYYY-MM-DD`.
    pub date: String,
}

#[derive(Debug, Deserialize)]
pub struct Emacs {
    pub version: String,
    pub config_revision: String,
}

#[derive(Debug, Deserialize)]
pub struct CommandLine {
    pub run: String,
}

impl Provenance {
    fn validate(self, dir_name: &str) -> Result<Provenance, String> {
        if self.suite != dir_name {
            return Err(format!("names suite `{}`", self.suite));
        }
        let missing = [
            ("capture.date", self.capture.date.is_empty()),
            ("emacs.version", self.emacs.version.is_empty()),
            ("emacs.config_revision", self.emacs.config_revision.is_empty()),
            (
                "a [[command]] with `run`",
                self.command.iter().all(|c| c.run.trim().is_empty()),
            ),
        ];
        match missing.iter().find(|(_, absent)| *absent) {
            Some((field, _)) => Err(format!("lacks {field}")),
            None => Ok(self),
        }
    }

    pub fn summary(&self) -> String {
        format!(
            "Emacs {}, ~/.emacs.d {}, captured {}",
            self.emacs.version, self.emacs.config_revision, self.capture.date
        )
    }
}

/// `true` requires `PROVENANCE.toml` for discovery. Other vector directories hold ordinary test data.
const ROOTS: &[(&str, bool)] = &[(IMPORTED, false), ("tests/vectors", true)];

pub fn suites(repo: &Repo) -> Result<Vec<Suite>> {
    let mut suites = Vec::new();
    for &(root, needs_provenance) in ROOTS {
        for path in tree::dir_entries(&repo.path(root))? {
            if !tree::is_dir(&path)? || (needs_provenance && !tree::is_file(&path.join("PROVENANCE.toml"))?) {
                continue;
            }
            let name = tree::file_name(&path);
            let provenance = read_provenance(&path, &name);
            suites.push(Suite {
                name,
                root,
                provenance,
            });
        }
    }
    suites.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(suites)
}

fn read_provenance(dir: &Path, name: &str) -> Result<Provenance, String> {
    let path = dir.join("PROVENANCE.toml");
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err("has no PROVENANCE.toml".to_owned()),
        Err(e) => return Err(format!("cannot read PROVENANCE.toml: {e}")),
    };
    let provenance: Provenance =
        toml::from_str(&text).map_err(|e| format!("malformed PROVENANCE.toml: {e}"))?;
    provenance
        .validate(name)
        .map_err(|e| format!("PROVENANCE.toml {e}"))
}

/// The root of the imported oracles, which must hold at least one suite.
pub const IMPORTED: &str = "tests/data/oracles";

pub fn problems(suites: &[Suite]) -> Vec<String> {
    suites
        .iter()
        .filter_map(|suite| {
            suite
                .provenance
                .as_ref()
                .err()
                .map(|e| format!("{}/{}: {e}", suite.root, suite.name))
        })
        .collect()
}
