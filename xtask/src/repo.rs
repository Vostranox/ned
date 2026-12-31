// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use serde::Deserialize;

#[derive(Debug)]
pub struct Repo {
    pub root: PathBuf,
    package: Option<PackageMeta>,
}

/// Optional metadata for isolated test names and the base of `perf-ab --local`.
#[derive(Debug, Deserialize)]
struct PackageMeta {
    id: String,
    main: PathBuf,
}

impl Repo {
    pub fn locate() -> Result<Repo> {
        let root = workspace_root()?;
        let parent = root
            .parent()
            .context("the workspace root has no parent directory")?;
        let name = root.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        let meta_file = parent.join(format!("{name}.toml"));
        let package = if meta_file.is_file() {
            let text = fs::read_to_string(&meta_file)
                .with_context(|| format!("cannot read {}", meta_file.display()))?;
            Some(
                toml::from_str(&text)
                    .with_context(|| format!("malformed workflow metadata {}", meta_file.display()))?,
            )
        } else {
            None
        };
        Ok(Repo { root, package })
    }

    pub fn path(&self, relative: &str) -> PathBuf {
        self.root.join(relative)
    }

    pub(crate) fn display_path<'a>(&self, path: &'a Path) -> std::path::Display<'a> {
        path.strip_prefix(&self.root).unwrap_or(path).display()
    }

    /// The main tree: this tree, or the tree a package copy was taken from.
    pub fn main_tree(&self) -> &Path {
        self.package.as_ref().map_or(&self.root, |p| &p.main)
    }

    pub fn package_id(&self) -> Option<String> {
        self.package
            .as_ref()
            .map(|p| p.id.clone())
            .or_else(|| env::var("NED_PACKAGE").ok())
    }

    pub fn target_dir(&self) -> PathBuf {
        env::var_os("CARGO_TARGET_DIR").map_or_else(|| self.path("target"), PathBuf::from)
    }
}

/// Read `CARGO_MANIFEST_DIR` at runtime. A package copy may reuse an xtask binary
/// compiled in the main tree.
fn workspace_root() -> Result<PathBuf> {
    if let Some(dir) = env::var_os("CARGO_MANIFEST_DIR") {
        let xtask = PathBuf::from(dir);
        if let Some(root) = xtask
            .parent()
            .filter(|root| root.join("xtask/Cargo.toml").is_file())
        {
            return Ok(root.to_path_buf());
        }
    }
    let cwd = env::current_dir().context("cannot read the current directory")?;
    cwd.ancestors()
        .find(|dir| dir.join("xtask/Cargo.toml").is_file() && dir.join("Cargo.toml").is_file())
        .map(Path::to_path_buf)
        .context("not inside a ned tree (no xtask/Cargo.toml above the current directory)")
}
