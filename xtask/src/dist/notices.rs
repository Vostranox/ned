// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Collect third-party licence files in `THIRD_PARTY-LICENSES.md` for the release target.
//! Search below package roots because bundled C sources and Unicode tables carry their own notices.
//! Some crates omit upstream notices or ship outdated ones. `xtask/dist/licenses/` supplies those files.
//! The repository URL supplies the source location for MPL-2.0.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use super::sha256;
use crate::cargo;
use crate::cmd;
use crate::repo::Repo;

const VENDORED: [&str; 2] = ["vendor", "crates"];

const SKIPPED_DIRS: [&str; 6] = ["tests", "testdata", "examples", "benches", "target", ".git"];

const LICENCE_NAMES: [&str; 6] = [
    "license",
    "licence",
    "copying",
    "notice",
    "copyright",
    "unlicense",
];

const SOURCE_EXTENSIONS: [&str; 10] = ["rs", "c", "h", "cc", "cpp", "py", "js", "toml", "json", "zig"];

/// Fallback when a package ships no licence files.
/// Apache-2.0 §4 allows this when there is no NOTICE. BSL-1.0 exempts machine code.
const TEXT_ONLY: [&str; 3] = ["Apache-2.0", "BSL-1.0", "MPL-2.0"];

const SUPPLIED: &str = "xtask/dist/licenses/supplied.toml";

type Packages = BTreeSet<(String, String)>;

#[derive(Debug, Deserialize)]
struct Package {
    name: String,
    version: String,
    license: Option<String>,
    license_file: Option<PathBuf>,
    repository: Option<String>,
    /// `None` for a path package: a workspace member or a vendored crate.
    source: Option<String>,
    manifest_path: PathBuf,
}

#[derive(Debug, Deserialize)]
struct Metadata {
    packages: Vec<Package>,
}

#[derive(Debug, PartialEq, Eq)]
struct LicenceFile {
    path: String,
    text: String,
}

#[derive(Debug, PartialEq, Eq)]
struct Crate {
    name: String,
    version: String,
    licence: Option<String>,
    repository: Option<String>,
    files: Vec<LicenceFile>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    #[serde(rename = "crate")]
    crates: Vec<Entry>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    name: String,
    repository: String,
    versions: Vec<String>,
    /// The commit the versions were published from.
    published: String,
    bundles: Option<Bundled>,
    note: Option<String>,
    files: Vec<EntryFile>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Bundled {
    pub code: String,
    pub licence: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EntryFile {
    /// Relative to the manifest's directory.
    path: String,
    /// The file upstream, at a fixed commit.
    source: String,
    sha256: String,
}

#[derive(Debug, PartialEq, Eq)]
struct Supplied {
    name: String,
    repository: String,
    versions: Vec<String>,
    published: String,
    /// Bundled code notices do not cover the package's own licence.
    bundles: Option<Bundled>,
    note: Option<String>,
    files: Vec<LicenceFile>,
}

impl Supplied {
    /// A fork can share a name and version, so the repository must also match.
    fn lists(&self, name: &str, version: &str, repository: Option<&str>) -> bool {
        self.name == name
            && self.versions.iter().any(|listed| listed == version)
            && repository.is_some_and(|repository| same_repository(repository, &self.repository))
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Coverage<'a> {
    Own,
    Supplied(&'a Supplied),
    Sibling(&'a Crate),
    Text(&'static str),
    Missing,
}

/// Use the release target's dependency tree. The lockfile also covers other platforms.
pub fn write(repo: &Repo, out: &Path, target: Option<&str>) -> Result<Vec<String>> {
    println!("dist: collecting the licence files of the crates and the vendored code");
    let packages = packages(repo)?;
    let locked = packages
        .iter()
        .map(|p| (p.name.clone(), p.version.clone()))
        .collect();
    let (supplied, mut problems) = supplied(&repo.path(SUPPLIED), &locked)?;
    let linked = linked(repo, target, &supplied)?;
    problems.extend(uncovered_bundles(&packages, &linked, &supplied));
    let crates = crates(&packages, &linked)?;
    let vendored = vendored(&repo.root)?;
    let (text, render_problems) = render(&crates, &supplied, &vendored);
    problems.extend(render_problems);
    fs::write(out, text).with_context(|| format!("cannot write {}", out.display()))?;
    Ok(problems)
}

pub fn bundled(repo: &Repo) -> Result<Vec<(String, Bundled)>> {
    let crates = read_manifest(&repo.path(SUPPLIED))?.crates;
    Ok(crates
        .into_iter()
        .filter_map(|entry| Some((entry.name, entry.bundles?)))
        .collect())
}

fn read_manifest(manifest: &Path) -> Result<Manifest> {
    let text = fs::read_to_string(manifest).with_context(|| format!("cannot read {}", manifest.display()))?;
    toml::from_str(&text).with_context(|| format!("cannot parse {}", manifest.display()))
}

fn packages(repo: &Repo) -> Result<Vec<Package>> {
    let mut metadata = cargo::command(repo);
    metadata.args(["metadata", "--locked", "--format-version", "1"]);
    let metadata: Metadata =
        serde_json::from_str(&cmd::stdout(&mut metadata)?).context("cannot parse `cargo metadata` output")?;
    Ok(metadata.packages)
}

/// Build dependencies such as `lua-src` compile code into the binaries but are missing
/// from `cargo tree -e normal`.
fn linked(repo: &Repo, target: Option<&str>, supplied: &[Supplied]) -> Result<Packages> {
    let tree =
        |edges| Ok::<_, anyhow::Error>(parse_tree(&cmd::stdout(&mut tree_command(repo, target, edges))?));
    Ok(with_bundlers(tree("normal")?, tree("normal,build")?, supplied))
}

/// Include unlisted versions so `uncovered_bundles` can report them.
fn with_bundlers(mut normal: Packages, all: Packages, supplied: &[Supplied]) -> Packages {
    normal.extend(all.into_iter().filter(|(name, _)| bundles_code(name, supplied)));
    normal
}

fn bundles_code(name: &str, supplied: &[Supplied]) -> bool {
    supplied
        .iter()
        .any(|entry| entry.bundles.is_some() && entry.name == name)
}

/// Path packages need this check too because `crates` skips them.
fn uncovered_bundles(packages: &[Package], linked: &Packages, supplied: &[Supplied]) -> Vec<String> {
    packages
        .iter()
        .filter(|p| linked.contains(&(p.name.clone(), p.version.clone())) && bundles_code(&p.name, supplied))
        .filter(|p| {
            p.source.is_none()
                || !supplied.iter().any(|entry| {
                    entry.bundles.is_some() && entry.lists(&p.name, &p.version, p.repository.as_deref())
                })
        })
        .map(|p| {
            format!(
                "{} {} (source: {}; repository: {}) compiles other projects' code into the binaries, but no \
                 `bundles` entry of `{SUPPLIED}` covers it: that code's notices must reach the archive before \
                 a release",
                p.name,
                p.version,
                p.source.as_deref().unwrap_or("a path"),
                p.repository.as_deref().unwrap_or("none")
            )
        })
        .collect()
}

fn crates(packages: &[Package], linked: &Packages) -> Result<Vec<Crate>> {
    let mut crates = Vec::new();
    for (name, version) in linked {
        let mut same = packages
            .iter()
            .filter(|p| &p.name == name && &p.version == version);
        let package = same
            .next()
            .with_context(|| format!("`cargo metadata` does not describe {name} {version}"))?;
        // `cargo tree` gives only name and version here. Ambiguous sources could lose a licence.
        if same.next().is_some() {
            bail!(
                "{name} {version} comes from two sources; the notices cannot tell which one the binaries link"
            );
        }
        if package.source.is_some() {
            crates.push(of_package(package)?);
        }
    }
    Ok(crates)
}

fn tree_command(repo: &Repo, target: Option<&str>, edges: &str) -> std::process::Command {
    let mut tree = cargo::command(repo);
    tree.args([
        "tree", "--locked", "--edges", edges, "--prefix", "none", "--format", "{p}",
    ]);
    tree.args(["--package", "ned"]);
    if let Some(target) = target {
        tree.args(["--target", target]);
    }
    tree
}

fn supplied(manifest: &Path, locked: &Packages) -> Result<(Vec<Supplied>, Vec<String>)> {
    let parsed = read_manifest(manifest)?;
    let dir = manifest.parent().context("a manifest outside any directory")?;
    let shown = format!("`{SUPPLIED}`");
    let mut problems = Vec::new();
    let mut supplied = Vec::new();
    for entry in parsed.crates {
        if entry.versions.is_empty() {
            problems.push(format!("{shown}: {} lists no versions", entry.name));
        }
        if entry.files.is_empty() {
            problems.push(format!("{shown}: {} lists no files", entry.name));
        }
        for version in &entry.versions {
            if !locked.contains(&(entry.name.clone(), version.clone())) {
                problems.push(format!(
                    "{shown} lists {} {version}, which Cargo.lock no longer has: update the entry from the \
                     new version's upstream commit, or drop it",
                    entry.name
                ));
            }
        }
        let mut files = Vec::new();
        for file in &entry.files {
            let path = dir.join(&file.path);
            let Ok(bytes) = fs::read(&path) else {
                problems.push(format!(
                    "{shown}: {} names {}, which is missing",
                    entry.name, file.path
                ));
                continue;
            };
            let hash = sha256::hex(&bytes);
            if hash != file.sha256 {
                problems.push(format!(
                    "{shown}: {} of {} has SHA-256 {hash}, not the {} upstream's {} has",
                    file.path, entry.name, file.sha256, file.source
                ));
            }
            files.push(LicenceFile {
                path: file.source.clone(),
                text: String::from_utf8_lossy(&bytes).into_owned(),
            });
        }
        supplied.push(Supplied {
            name: entry.name,
            repository: entry.repository,
            versions: entry.versions,
            published: entry.published,
            bundles: entry.bundles,
            note: entry.note,
            files,
        });
    }
    Ok((supplied, problems))
}

/// After `name vVERSION`, Cargo may print a path or `(*)` for a repeated subtree.
fn parse_tree(tree: &str) -> Packages {
    tree.lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let name = words.next()?;
            let version = words.next()?.strip_prefix('v')?;
            Some((name.to_owned(), version.to_owned()))
        })
        .collect()
}

fn of_package(package: &Package) -> Result<Crate> {
    let dir = package
        .manifest_path
        .parent()
        .context("a manifest outside any directory")?;
    let mut paths = licence_files(dir)?;
    if let Some(file) = &package.license_file
        && let Some(file) = file.to_str()
        && dir.join(file).is_file()
        && !paths.iter().any(|path| path == file)
    {
        paths.push(file.to_owned());
    }
    Ok(Crate {
        name: package.name.clone(),
        version: package.version.clone(),
        licence: package.license.clone(),
        repository: package.repository.clone(),
        files: read_all(dir, &paths)?,
    })
}

fn vendored(root: &Path) -> Result<Vec<LicenceFile>> {
    let mut paths = Vec::new();
    for dir in VENDORED {
        paths.extend(
            licence_files(&root.join(dir))?
                .into_iter()
                .map(|path| format!("{dir}/{path}")),
        );
    }
    read_all(root, &paths)
}

fn licence_files(dir: &Path) -> Result<Vec<String>> {
    let mut files = Vec::new();
    walk(dir, "", &mut files)?;
    files.sort();
    Ok(files)
}

fn walk(dir: &Path, prefix: &str, files: &mut Vec<String>) -> Result<()> {
    for entry in fs::read_dir(dir).with_context(|| format!("cannot list {}", dir.display()))? {
        let entry = entry.with_context(|| format!("cannot list {}", dir.display()))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let kind = entry
            .file_type()
            .with_context(|| format!("cannot read {}", entry.path().display()))?;
        if kind.is_dir() {
            if !SKIPPED_DIRS.contains(&name.as_str()) {
                walk(&entry.path(), &format!("{prefix}{name}/"), files)?;
            }
        } else if is_licence_file(&name) {
            files.push(format!("{prefix}{name}"));
        }
    }
    Ok(())
}

fn is_licence_file(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let source = lower
        .rsplit_once('.')
        .is_some_and(|(_, extension)| SOURCE_EXTENSIONS.contains(&extension));
    LICENCE_NAMES.iter().any(|start| lower.starts_with(start)) && !source
}

fn read_all(dir: &Path, paths: &[String]) -> Result<Vec<LicenceFile>> {
    paths
        .iter()
        .map(|path| {
            let file = dir.join(path);
            let bytes = fs::read(&file).with_context(|| format!("cannot read {}", file.display()))?;
            Ok(LicenceFile {
                path: path.clone(),
                text: String::from_utf8_lossy(&bytes).into_owned(),
            })
        })
        .collect()
}

fn coverage<'a>(krate: &Crate, crates: &'a [Crate], supplied: &'a [Supplied]) -> Coverage<'a> {
    if !krate.files.is_empty() {
        return Coverage::Own;
    }
    if let Some(entry) = own_entry(krate, supplied) {
        return Coverage::Supplied(entry);
    }
    let sibling = krate.repository.as_deref().and_then(|repository| {
        crates.iter().find(|other| {
            !other.files.is_empty()
                && other
                    .repository
                    .as_deref()
                    .is_some_and(|other| same_repository(other, repository))
        })
    });
    match sibling {
        Some(sibling) => Coverage::Sibling(sibling),
        None => match krate.licence.as_deref().and_then(allows_text_only) {
            Some(licence) => Coverage::Text(licence),
            None => Coverage::Missing,
        },
    }
}

fn own_entry<'a>(krate: &Crate, supplied: &'a [Supplied]) -> Option<&'a Supplied> {
    entries_for(krate, supplied).find(|entry| entry.bundles.is_none())
}

fn entries_for<'a>(krate: &Crate, supplied: &'a [Supplied]) -> impl Iterator<Item = &'a Supplied> {
    supplied
        .iter()
        .filter(|entry| entry.lists(&krate.name, &krate.version, krate.repository.as_deref()))
}

fn same_repository(a: &str, b: &str) -> bool {
    let normal = |url: &str| {
        let url = url.trim_end_matches('/');
        url.strip_suffix(".git").unwrap_or(url).to_ascii_lowercase()
    };
    normal(a) == normal(b)
}

/// Only a complete alternative qualifies. In `(Apache-2.0 OR MIT) AND Unicode-3.0`,
/// Apache-2.0 alone does not cover the expression.
fn allows_text_only(licence: &str) -> Option<&'static str> {
    let licence = licence.trim();
    if let Some(inner) = licence.strip_prefix('(').and_then(|rest| rest.strip_suffix(')'))
        && closes_at_end(licence)
    {
        return allows_text_only(inner);
    }
    let (mut depth, mut start, mut branches) = (0usize, 0, Vec::new());
    for (at, c) in licence.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            _ if depth == 0 && licence[at..].starts_with(" OR ") => {
                branches.push(&licence[start..at]);
                start = at + " OR ".len();
            }
            _ => {}
        }
    }
    branches.push(&licence[start..]);
    if branches.len() == 1 {
        return TEXT_ONLY.into_iter().find(|text| *text == licence);
    }
    branches.into_iter().find_map(allows_text_only)
}

fn closes_at_end(expression: &str) -> bool {
    let mut depth = 0usize;
    for (at, c) in expression.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return at == expression.len() - 1;
                }
            }
            _ => {}
        }
    }
    false
}

fn render(crates: &[Crate], supplied: &[Supplied], vendored: &[LicenceFile]) -> (String, Vec<String>) {
    let mut text = String::from(
        "# Licences of the third-party code in ned\n\n\
         `ned-editor` and `ned` are GPL-3.0-or-later (`LICENSE`). They are built with the crates and the \
         vendored code below, whose licence files follow verbatim. `THIRD_PARTY.md` describes ned's own \
         files under other licences, `LICENSES/` holds the licence texts both name, and `CREDITS.md` names \
         the projects ned's design follows and the code it contains.\n\n## Crates\n",
    );
    let mut problems = Vec::new();
    for krate in crates {
        let licence = krate.licence.as_deref().unwrap_or("named in its licence file");
        let _ = write!(
            text,
            "\n### {} {}\n\nLicence: {licence}.",
            krate.name, krate.version
        );
        if let Some(repository) = &krate.repository {
            let _ = write!(text, " Repository: {repository}.");
        }
        match coverage(krate, crates, supplied) {
            Coverage::Own => {
                text.push('\n');
                if own_entry(krate, supplied).is_some() {
                    problems.push(format!(
                        "{} {} ships its own licence files now: drop its entry from `{SUPPLIED}`",
                        krate.name, krate.version
                    ));
                }
            }
            Coverage::Supplied(entry) => {
                let _ = write!(
                    text,
                    " Its package carries no licence file; the files below are upstream's, kept in \
                     `xtask/dist/licenses/` and named by `{SUPPLIED}` (this version was \
                     published from commit {}).",
                    entry.published
                );
                if let Some(note) = &entry.note {
                    let _ = write!(text, " {note}");
                }
                text.push('\n');
                for file in &entry.files {
                    push_file(&mut text, "####", &file.path, &file.text);
                }
            }
            Coverage::Sibling(sibling) => {
                let _ = writeln!(
                    text,
                    " Its package carries no licence file; those of {} {}, from the same repository, apply.",
                    sibling.name, sibling.version
                );
            }
            Coverage::Text(licence) => {
                let _ = writeln!(
                    text,
                    " Its package carries no licence file; the text of {licence} is `LICENSES/{licence}.txt`."
                );
            }
            Coverage::Missing => {
                text.push('\n');
                problems.push(format!(
                    "{} {} ({licence}) carries no licence file, nor does any crate of its repository: its \
                     notice must reach the archive before a release",
                    krate.name, krate.version
                ));
            }
        }
        for file in &krate.files {
            push_file(&mut text, "####", &file.path, &file.text);
        }
        for entry in entries_for(krate, supplied) {
            let Some(Bundled { code, licence }) = &entry.bundles else {
                continue;
            };
            let _ = write!(
                text,
                "\nThe package compiles {code} ({licence}) into the binaries. The notices below are upstream's, kept in \
                 `xtask/dist/licenses/` and named by `{SUPPLIED}`."
            );
            if let Some(note) = &entry.note {
                let _ = write!(text, " {note}");
            }
            text.push('\n');
            for file in &entry.files {
                push_file(&mut text, "####", &file.path, &file.text);
            }
        }
    }
    text.push_str("\n## Vendored code\n");
    for file in vendored {
        push_file(&mut text, "###", &file.path, &file.text);
    }
    (text, problems)
}

/// The fence must be longer than any backtick run in the licence text.
fn push_file(text: &mut String, level: &str, path: &str, body: &str) {
    let longest = body.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(longest.max(2) + 1);
    let _ = write!(text, "\n{level} {path}\n\n{fence}text\n{}", body.trim_end());
    let _ = writeln!(text, "\n{fence}");
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::testdir::TestDir;

    fn file(path: &str, text: &str) -> LicenceFile {
        LicenceFile {
            path: path.to_owned(),
            text: text.to_owned(),
        }
    }

    fn krate(name: &str, licence: &str, repository: &str, files: Vec<LicenceFile>) -> Crate {
        Crate {
            name: name.to_owned(),
            version: "1.0.0".to_owned(),
            licence: Some(licence.to_owned()),
            repository: Some(repository.to_owned()),
            files,
        }
    }

    #[test]
    fn the_release_includes_both_uucode_notices() {
        let files = vendored(&Repo::locate().unwrap().root).unwrap();
        for (name, credit) in [
            ("LICENSE_Bjoern_Hoehrmann", "2008-2009 Bjoern Hoehrmann"),
            ("LICENSE_unicode", "Unicode, Inc."),
        ] {
            assert!(
                files.iter().any(|file| {
                    file.path.starts_with("vendor/libghostty-vt/zig-pkgs/uucode-")
                        && file.path.ends_with(name)
                        && file.text.contains(credit)
                        && file.text.contains("Permission is hereby granted")
                }),
                "missing uucode notice {name}"
            );
        }
    }

    #[test]
    fn the_notices_carry_every_file_and_name_what_nothing_covers() {
        let crates = [
            krate(
                "fenced",
                "MIT",
                "https://example.invalid/fenced",
                vec![file("LICENSE", "MIT text with ``` inside\n")],
            ),
            krate("bare", "MIT", "https://example.invalid/bare", vec![]),
        ];
        let vendored = [file(
            "vendor/grammars/c/LICENSE",
            "Copyright (c) 2014 Max Brunsfeld\n",
        )];
        let (text, problems) = render(&crates, &[], &vendored);
        assert!(text.contains("\n### fenced 1.0.0\n\nLicence: MIT."), "{text}");
        assert!(
            text.contains("\n#### LICENSE\n\n````text\nMIT text with ``` inside\n````\n"),
            "{text}"
        );
        assert!(
            text.contains("\n## Vendored code\n\n### vendor/grammars/c/LICENSE\n\n```text\n"),
            "{text}"
        );
        assert_eq!(problems.len(), 1);
        assert!(
            problems[0].starts_with("bare 1.0.0 (MIT) carries no licence file"),
            "{problems:?}"
        );
    }

    fn entry(name: &str, versions: &[&str], files: Vec<LicenceFile>) -> Supplied {
        Supplied {
            name: name.to_owned(),
            repository: "https://github.com/madsmtm/objc2".to_owned(),
            versions: versions.iter().map(|v| (*v).to_owned()).collect(),
            published: "4fc083f".to_owned(),
            bundles: None,
            note: Some("Upstream's LICENSE.md names MIT.".to_owned()),
            files,
        }
    }

    #[test]
    fn supplied_files_cover_only_the_listed_versions_and_name_their_source() {
        let source = "https://github.com/madsmtm/objc2/blob/4fc083f/LICENSE.txt";
        let supplied = [
            entry(
                "block2",
                &["1.0.0"],
                vec![file(source, "Copyright (c) Steven Sheldon\n")],
            ),
            Supplied {
                repository: "https://example.invalid/shipped/".to_owned(),
                ..entry("shipped", &["1.0.0"], vec![file(source, "text\n")])
            },
        ];
        let mut newer = krate("block2", "MIT", "https://github.com/madsmtm/objc2", vec![]);
        newer.version = "2.0.0".to_owned();
        let crates = [
            krate("block2", "MIT", "https://github.com/madsmtm/objc2", vec![]),
            newer,
            krate("block2", "MIT", "https://example.invalid/fork", vec![]),
            krate(
                "shipped",
                "MIT",
                "https://example.invalid/shipped",
                vec![file("LICENSE", "own\n")],
            ),
        ];
        assert_eq!(
            coverage(&crates[0], &crates, &supplied),
            Coverage::Supplied(&supplied[0])
        );
        assert_eq!(coverage(&crates[1], &crates, &supplied), Coverage::Missing);
        assert_eq!(coverage(&crates[2], &crates, &supplied), Coverage::Missing);
        let (text, problems) = render(&crates, &supplied, &[]);
        assert!(
            text.contains(
                "\n### block2 1.0.0\n\nLicence: MIT. Repository: https://github.com/madsmtm/objc2. Its \
                 package carries no licence file; the files below are upstream's, kept in \
                 `xtask/dist/licenses/` and named by `xtask/dist/licenses/supplied.toml` (this version was \
                 published from commit 4fc083f). Upstream's LICENSE.md names MIT.\n\n#### \
                 https://github.com/madsmtm/objc2/blob/4fc083f/LICENSE.txt\n\n```text\nCopyright (c) \
                 Steven Sheldon\n```\n"
            ),
            "{text}"
        );
        assert_eq!(problems.len(), 3, "{problems:?}");
        assert!(
            problems[0].starts_with("block2 2.0.0 (MIT) carries no licence file"),
            "{problems:?}"
        );
        assert!(
            problems[1].starts_with("block2 1.0.0 (MIT) carries no licence file"),
            "{problems:?}"
        );
        assert!(
            problems[2].starts_with("shipped 1.0.0 ships its own licence files now"),
            "{problems:?}"
        );
    }

    #[test]
    fn a_bundling_crate_no_entry_lists_stops_the_release() {
        let packages_of = |list: &[(&str, &str)]| -> Packages {
            list.iter()
                .map(|(name, version)| ((*name).to_owned(), (*version).to_owned()))
                .collect()
        };
        let supplied = [Supplied {
            bundles: Some(Bundled {
                code: "Lua 5.4".to_owned(),
                licence: "MIT".to_owned(),
            }),
            ..entry("lua-src", &["1.0.0"], vec![])
        }];
        let listed = "https://github.com/madsmtm/objc2";
        let registry = Some("registry+https://example.invalid/index");
        let package = |version: &str, repository: &str, source: Option<&str>| Package {
            name: "lua-src".to_owned(),
            version: version.to_owned(),
            license: Some("MIT".to_owned()),
            license_file: None,
            repository: Some(repository.to_owned()),
            source: source.map(str::to_owned),
            manifest_path: PathBuf::from("lua-src/Cargo.toml"),
        };

        // The lock keeps the listed 1.0.0 for another target; this one builds 2.0.0.
        let normal = packages_of(&[("mlua-sys", "1.0.0")]);
        let all = packages_of(&[("cc", "1.0.0"), ("lua-src", "2.0.0"), ("mlua-sys", "1.0.0")]);
        let linked = with_bundlers(normal, all, &supplied);
        assert_eq!(
            linked,
            packages_of(&[("lua-src", "2.0.0"), ("mlua-sys", "1.0.0")])
        );
        let both = [
            package("1.0.0", listed, registry),
            package("2.0.0", listed, registry),
        ];
        let problems = uncovered_bundles(&both, &linked, &supplied);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].starts_with("lua-src 2.0.0 ("), "{problems:?}");

        let linked = packages_of(&[("lua-src", "1.0.0")]);
        assert!(uncovered_bundles(&both, &linked, &supplied).is_empty());
        for other in [
            package("1.0.0", "https://example.invalid/fork", registry),
            package("1.0.0", listed, None),
        ] {
            let problems = uncovered_bundles(&[other], &linked, &supplied);
            assert_eq!(problems.len(), 1, "{problems:?}");
        }
    }

    #[test]
    fn the_manifest_names_stale_entries_and_changed_files() {
        let dir = TestDir::new("dist-supplied");
        dir.write(&dir.path().join("up/LICENSE"), "abc");
        let abc = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        let manifest = dir.path().join("supplied.toml");
        dir.write(
            &manifest,
            &format!(
                "[[crate]]\nname = \"a\"\nrepository = \"https://example.invalid/a\"\nversions = [\"1.0.0\", \"1.1.0\"]\npublished = \"c0ffee\"\n\
                 files = [{{ path = \"up/LICENSE\", source = \"https://example.invalid/a\", sha256 = \"{abc}\" }}]\n\
                 [[crate]]\nname = \"b\"\nrepository = \"https://example.invalid/b\"\nversions = [\"2.0.0\"]\n\
                 published = \"c0ffee\"\n\
                 files = [{{ path = \"up/LICENSE\", source = \"https://example.invalid/b\", sha256 = \"00\" }},\n\
                 {{ path = \"up/gone\", source = \"https://example.invalid/gone\", sha256 = \"00\" }}]\n\
                 [[crate]]\nname = \"c\"\nrepository = \"https://example.invalid/c\"\nversions = []\n\
                 published = \"c0ffee\"\nfiles = []\n"
            ),
        );
        let locked: Packages = [("a", "1.0.0"), ("b", "2.0.0")]
            .into_iter()
            .map(|(n, v)| (n.to_owned(), v.to_owned()))
            .collect();
        let (supplied, problems) = supplied(&manifest, &locked).unwrap();
        assert_eq!(supplied.len(), 3);
        assert_eq!(supplied[0].files, [file("https://example.invalid/a", "abc")]);
        assert_eq!(problems.len(), 5, "{problems:?}");
        assert!(
            problems[0].contains("lists a 1.1.0, which Cargo.lock no longer has"),
            "{problems:?}"
        );
        assert!(
            problems[1].contains("up/LICENSE of b has SHA-256 ba78"),
            "{problems:?}"
        );
        assert!(
            problems[2].contains("b names up/gone, which is missing"),
            "{problems:?}"
        );
        assert!(problems[3].ends_with("c lists no versions"), "{problems:?}");
        assert!(problems[4].ends_with("c lists no files"), "{problems:?}");
    }
}
