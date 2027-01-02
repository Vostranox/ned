// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Each archive holds one top directory. The Linux layout doubles as an installation prefix.
//! Ship source trees only for grammars built on first use. The editor embeds the static core.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};

use crate::{icons, license, tree};

pub const DESKTOP: &str = "xtask/dist/linux/ned.desktop";
pub(super) const INSTALLER: &str = "xtask/dist/linux/install.sh";

pub const DESKTOP_ENTRY: &str = "share/applications/ned.desktop";

const CREDITS: &str = "CREDITS.md";
const LICENCE_TEXTS: &str = "docs/legal/LICENSES";

const ICONS: &str = "xtask/dist/linux/icons";

const GRAMMARS: &str = "vendor/grammars";

pub(super) const GRAMMARS_ENTRY: &str = "share/ned/grammars";

pub(super) const EXAMPLES: &str = "examples";

/// Licence texts, examples and adapter package lists have no provenance records of their own.
const DIST_FILES: &str = include_str!("../../data/dist-files.txt");

const EXAMPLES_ENTRY: &str = "share/ned/examples";

pub const LICENCES_ENTRY: &str = "THIRD_PARTY-LICENSES.md";

pub const SUMS: &str = "SHA256SUMS";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum System {
    Linux,
    Macos,
    Windows,
}

impl System {
    fn word(self) -> &'static str {
        match self {
            System::Linux => "linux",
            System::Macos => "macos",
            System::Windows => "windows",
        }
    }

    fn extension(self) -> &'static str {
        match self {
            System::Linux => "tar.zst",
            System::Macos | System::Windows => "zip",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Names {
    /// The top directory, which is also the archive's stem.
    pub top: String,
    pub system: System,
}

impl Names {
    pub fn new(version: &str, arch: &str, system: System) -> Names {
        Names {
            top: format!("ned-{version}-{arch}-{}", system.word()),
            system,
        }
    }

    pub fn archive(&self) -> String {
        format!("{}.{}", self.top, self.system.extension())
    }

    pub fn checksum(&self) -> String {
        format!("{}.sha256", self.archive())
    }
}

#[derive(Debug)]
pub struct Inputs {
    pub root: PathBuf,
    pub gui: PathBuf,
    pub cli: PathBuf,
    pub notices: PathBuf,
    pub licences: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Content {
    File {
        source: PathBuf,
        executable: bool,
    },
    /// A symbolic link to a name in the same directory.
    Link(String),
}

/// Paths use `/` below the archive root. Packers add `SHA256SUMS` separately.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub path: String,
    pub content: Content,
}

impl Item {
    pub(super) fn file(path: impl Into<String>, source: impl Into<PathBuf>, executable: bool) -> Item {
        Item {
            path: path.into(),
            content: Content::File {
                source: source.into(),
                executable,
            },
        }
    }

    fn link(path: &str, target: &str) -> Item {
        Item {
            path: path.to_owned(),
            content: Content::Link(target.to_owned()),
        }
    }
}

pub fn items(inputs: &Inputs) -> Result<Vec<Item>> {
    let root = &inputs.root;
    let mut items = programs(inputs);
    items.push(Item::file("install.sh", input_file(root, INSTALLER)?, false));
    items.push(Item::file(DESKTOP_ENTRY, input_file(root, DESKTOP)?, false));
    let icons = root.join(ICONS);
    if icons.try_exists()? {
        let mut found = regular_files(&input_dir(root, ICONS)?)?;
        for (name, _) in icons::files() {
            let path = format!("hicolor/{name}");
            if let Some(source) = found.remove(&path) {
                items.push(Item::file(format!("share/icons/{path}"), source, false));
            }
        }
    }
    shared(inputs, &mut items)?;
    examples(inputs, &mut items, EXAMPLES_ENTRY)?;
    items.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(items)
}

/// The client distinguishes `ned-edit` and `ned-askpass` by `argv[0]`.
pub(super) fn programs(inputs: &Inputs) -> Vec<Item> {
    vec![
        Item::file("bin/ned-editor", &inputs.gui, true),
        Item::file("bin/ned", &inputs.cli, true),
        Item::link("bin/ned-edit", "ned"),
        Item::link("bin/ned-askpass", "ned"),
    ]
}

/// Adds the licences, notices and data for Linux and Windows.
pub(super) fn shared(inputs: &Inputs, items: &mut Vec<Item>) -> Result<()> {
    licences(inputs, items)?;
    for (path, source) in data_files(&inputs.root)? {
        items.push(Item::file(path, source, false));
    }
    Ok(())
}

/// Data under the installation prefix or the app's Resources. The lists name npm packages,
/// but no code from those packages is distributed with ned.
pub(super) fn data_files(root: &Path) -> Result<Vec<(String, PathBuf)>> {
    let mut files: Vec<_> = grammar_files(root)?
        .into_iter()
        .map(|(path, source)| (format!("{GRAMMARS_ENTRY}/{path}"), source))
        .collect();
    for file in DIST_FILES.lines() {
        if let Some(path) = file.strip_prefix("runtime/") {
            files.push((format!("share/ned/{path}"), input_file(root, file)?));
        }
    }
    Ok(files)
}

/// On macOS the runtime data goes inside `ned.app` and the notices go beside it.
pub(super) fn licences(inputs: &Inputs, items: &mut Vec<Item>) -> Result<()> {
    let root = &inputs.root;
    items.extend([
        Item::file("LICENSE", input_file(root, "LICENSE")?, false),
        Item::file("THIRD_PARTY.md", &inputs.notices, false),
        Item::file(LICENCES_ENTRY, &inputs.licences, false),
    ]);
    copy_listed(items, root, LICENCE_TEXTS, "LICENSES")?;
    // The release runs `cargo xtask license` first, which requires the credits.
    if root.join(license::CREDITS).is_file() {
        items.push(Item::file(CREDITS, input_file(root, license::CREDITS)?, false));
    }
    Ok(())
}

pub(super) fn examples(inputs: &Inputs, items: &mut Vec<Item>, entry: &str) -> Result<()> {
    copy_listed(items, &inputs.root, EXAMPLES, entry)
}

fn copy_listed(items: &mut Vec<Item>, root: &Path, dir: &str, entry: &str) -> Result<()> {
    let mut found = regular_files(&input_dir(root, dir)?)?;
    let prefix = format!("{dir}/");
    for file in DIST_FILES.lines().filter_map(|line| line.strip_prefix(&prefix)) {
        if let Some(source) = found.remove(file) {
            items.push(Item::file(format!("{entry}/{file}"), source, false));
        }
    }
    Ok(())
}

/// Only ship the provenance record and the files it lists. Looking them up in the
/// tree also keeps an absolute path or `..` in a record from reaching other files.
pub(super) fn grammar_files(root: &Path) -> Result<Vec<(String, PathBuf)>> {
    let grammars = input_dir(root, GRAMMARS)?;
    let mut files = Vec::new();
    for dir in tree::dir_entries(&grammars)? {
        let kind = dir.symlink_metadata()?;
        if kind.is_file() {
            continue;
        }
        ensure!(kind.is_dir(), "{} is not a directory", dir.display());
        let tree = dir
            .file_name()
            .and_then(|name| name.to_str())
            .context("invalid grammar name")?;
        let provenance = input_file(&dir, "PROVENANCE.toml")?;
        let text = fs::read_to_string(&provenance)
            .with_context(|| format!("cannot read {}", provenance.display()))?;
        let table: toml::Table = text
            .parse()
            .with_context(|| format!("{} is not TOML", provenance.display()))?;
        if table.get("link").and_then(toml::Value::as_str) == Some("static") {
            continue;
        }
        let recorded = table
            .get("sha256")
            .and_then(toml::Value::as_table)
            .filter(|files| !files.is_empty())
            .with_context(|| format!("{} has no file list", provenance.display()))?;
        let mut found = regular_files(&dir)?;
        for file in std::iter::once("PROVENANCE.toml").chain(recorded.keys().map(String::as_str)) {
            let source = found
                .remove(file)
                .with_context(|| format!("{} is missing {file}", dir.display()))?;
            files.push((format!("{tree}/{file}"), source));
        }
    }
    Ok(files)
}

/// A link in a parent can redirect the whole tree.
pub(super) fn input_file(root: &Path, name: &str) -> Result<PathBuf> {
    let path = match name.rsplit_once('/') {
        Some((dir, file)) => input_dir(root, dir)?.join(file),
        None => root.join(name),
    };
    require_file(&path)?;
    Ok(path)
}

fn input_dir(root: &Path, name: &str) -> Result<PathBuf> {
    let mut dir = root.to_path_buf();
    for part in name.split('/') {
        dir.push(part);
        ensure!(
            dir.symlink_metadata()?.is_dir(),
            "{} is not a directory",
            dir.display()
        );
    }
    Ok(dir)
}

fn require_file(path: &Path) -> Result<()> {
    let meta = path
        .symlink_metadata()
        .with_context(|| format!("cannot read {}", path.display()))?;
    ensure!(meta.is_file(), "{} is not a regular file", path.display());
    Ok(())
}

/// Following a symlink here could ship files from outside the release tree.
fn regular_files(dir: &Path) -> Result<BTreeMap<String, PathBuf>> {
    let files = tree::files(dir)?;
    for path in files.values() {
        require_file(path)?;
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;
    use crate::dist::fixtures::fake_inputs;
    use crate::testdir::TestDir;

    #[test]
    fn embedding_every_grammar_keeps_the_adapter_manifests_without_parser_sources() {
        let dir = TestDir::new("dist-static-grammars");
        let inputs = fake_inputs(&dir);
        dir.write(
            &inputs.root.join(GRAMMARS).join("regex/PROVENANCE.toml"),
            "link = \"static\"\n",
        );

        let files = data_files(&inputs.root).unwrap();
        assert!(!files.iter().any(|(path, _)| path.starts_with(GRAMMARS_ENTRY)));
        for agent in ["claude", "codex"] {
            for name in ["package.json", "package-lock.json"] {
                let manifest = format!("share/ned/agents/adapters/{agent}/{name}");
                assert!(files.iter().any(|(path, _)| path == &manifest), "{manifest}");
            }
        }
    }

    #[test]
    fn local_files_never_join_the_release_inputs() {
        let dir = TestDir::new("dist-local");
        let inputs = fake_inputs(&dir);
        let clean = items(&inputs).unwrap();
        assert!(clean.contains(&Item::file("install.sh", inputs.root.join(INSTALLER), false)));
        for file in [
            "vendor/grammars/regex/src/parser.o",
            "vendor/grammars/regex/src/parser.c~",
            "vendor/grammars/regex/src/local.h",
            "docs/legal/LICENSES/private.txt",
            "runtime/agents/adapters/codex/node_modules/local.js",
            "examples/keys/local.lua",
            "examples/keys/keys.lua.bak",
            "xtask/dist/linux/icons/hicolor/48x48/apps/other.png",
        ] {
            dir.write(&inputs.root.join(file), "local");
        }
        assert_eq!(items(&inputs).unwrap(), clean);
    }

    #[test]
    fn missing_or_outside_grammar_files_stop_packaging() {
        let dir = TestDir::new("dist-grammar-list");
        let inputs = fake_inputs(&dir);
        let record = inputs.root.join(GRAMMARS).join("regex/PROVENANCE.toml");
        for list in [
            "",
            "[sha256]",
            "[sha256]\n\"src/gone.c\" = \"missing\"",
            "[sha256]\n\"../c/src/parser.c\" = \"outside\"",
        ] {
            dir.write(&record, list);
            assert!(grammar_files(&inputs.root).is_err(), "{list}");
        }
    }

    #[test]
    fn links_in_copied_trees_are_refused() {
        let dir = TestDir::new("dist-links");
        let inputs = fake_inputs(&dir);
        let target = dir.path().join("private");
        dir.write(&target, "private");
        for file in [
            "vendor/grammars/regex/src/parser.c",
            "docs/legal/LICENSES/MIT.txt",
            "examples/keys/keys.lua",
        ] {
            let link = inputs.root.join(file);
            fs::remove_file(&link).unwrap();
            if !ned_platform::test_tools::symlink_or_skip(&target, &link) {
                return;
            }
            let error = items(&inputs).unwrap_err().to_string();
            assert!(error.contains("regular file"), "{error}");
            fs::remove_file(&link).unwrap();
            dir.write(&link, "restored");
        }
    }

    #[test]
    fn a_link_above_the_grammars_cannot_redirect_the_whole_tree() {
        let dir = TestDir::new("dist-linked-vendor");
        let inputs = fake_inputs(&dir);
        let vendor = inputs.root.join("vendor");
        let outside = dir.path().join("other");
        fs::rename(&vendor, &outside).unwrap();
        if ned_platform::test_tools::symlink_or_skip(&outside, &vendor) {
            assert!(grammar_files(&inputs.root).is_err());
        }
    }

    #[test]
    fn the_repositorys_grammar_records_agree_with_the_static_core() {
        // The shipped trees must complement `STATIC_CORE` in ned-lang's build script.
        let repo = crate::repo::Repo::locate().unwrap();
        let build = fs::read_to_string(repo.path("crates/ned-lang/build.rs")).unwrap();
        let table = build.split("const STATIC_CORE").nth(1).unwrap();
        let compiled: BTreeSet<&str> = table
            .split("];")
            .next()
            .unwrap()
            .lines()
            .filter_map(|line| {
                let tree = line.trim().strip_prefix('(')?.split(", ").nth(1)?;
                tree.trim_matches(|c| c == '"' || c == ')' || c == ',')
                    .split('/')
                    .next()
            })
            .collect();
        assert!(
            compiled.contains("rust") && compiled.contains("markdown"),
            "{compiled:?}"
        );
        let grammars = repo.path(GRAMMARS);
        let others: Vec<String> = fs::read_dir(&grammars)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|tree| !compiled.contains(tree.as_str()))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let shipped: BTreeSet<_> = grammar_files(&repo.root)
            .unwrap()
            .into_iter()
            .map(|(path, _)| path.split_once('/').unwrap().0.to_owned())
            .collect();
        assert_eq!(shipped.into_iter().collect::<Vec<_>>(), others);
    }
}
