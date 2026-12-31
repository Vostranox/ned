// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Check the Linux archive against its layout after unpacking it into a fresh directory.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};

use super::layout::{Content, DESKTOP_ENTRY, Item, Names, SUMS};
use super::{desktop, elf, size};
use crate::cmd;
use crate::tree;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Entry {
    Dir,
    File { executable: bool, len: Option<u64> },
    Link(String),
}

impl Entry {
    fn matches(&self, other: &Entry) -> bool {
        match (self, other) {
            (Entry::File { executable: a, .. }, Entry::File { executable: b, .. }) => a == b,
            _ => self == other,
        }
    }

    fn describe(&self) -> String {
        match self {
            Entry::Dir => "directory".to_owned(),
            Entry::File { executable, len } => {
                let kind = if *executable { "executable" } else { "file" };
                match len {
                    Some(len) => format!("{kind}, {}", size(*len)),
                    None => kind.to_owned(),
                }
            }
            Entry::Link(target) => format!("-> {target}"),
        }
    }
}

pub fn check(out: &Path, names: &Names, items: &[Item]) -> Result<Vec<String>> {
    let unpacked = out.join("check");
    tree::fresh_dir(&unpacked)?;
    // tar resolves relative paths from the unpack directory.
    let archive = std::path::absolute(out.join(names.archive()))
        .with_context(|| format!("cannot resolve {}", out.display()))?;
    cmd::stdout(
        Command::new("tar")
            .arg("--extract")
            .arg("--use-compress-program=zstd")
            .arg("--file")
            .arg(&archive)
            .current_dir(&unpacked),
    )?;
    let mut problems = Vec::new();
    let tops = names_in(&unpacked)?;
    if tops != [names.top.as_str()] {
        problems.push(format!(
            "the archive's top level holds {tops:?}, expected only {}/",
            names.top
        ));
    }
    let top = unpacked.join(&names.top);
    if !top.is_dir() {
        problems.push(format!("the archive has no directory {}/", names.top));
        return Ok(problems);
    }
    let found = listing(&top)?;
    println!("dist: the files of {}", archive.display());
    for (path, entry) in &found {
        if *entry != Entry::Dir {
            println!("  {path:<44} {}", entry.describe());
        }
    }
    problems.extend(compare(&expected(items), &found));
    problems.extend(sums(&top, &found)?);
    problems.extend(binaries(&top, items)?);
    problems.extend(entry(&top.join(DESKTOP_ENTRY))?);
    if !passes(
        Command::new("sha256sum")
            .args(["--check", "--strict", "--quiet"])
            .arg(names.checksum())
            .current_dir(out),
    )? {
        problems.push(format!("{} does not match the archive", names.checksum()));
    }
    Ok(problems)
}

fn expected(items: &[Item]) -> BTreeMap<String, Entry> {
    let mut entries = BTreeMap::new();
    let file = |executable| Entry::File {
        executable,
        len: None,
    };
    for item in items {
        let entry = match &item.content {
            Content::File { executable, .. } => file(*executable),
            Content::Link(target) => Entry::Link(target.clone()),
        };
        entries.insert(item.path.clone(), entry);
        for (at, _) in item.path.match_indices('/') {
            entries.insert(item.path[..at].to_owned(), Entry::Dir);
        }
    }
    entries.insert(SUMS.to_owned(), file(false));
    entries
}

fn listing(top: &Path) -> Result<BTreeMap<String, Entry>> {
    let mut entries = BTreeMap::new();
    walk(top, "", &mut entries)?;
    Ok(entries)
}

fn walk(dir: &Path, prefix: &str, entries: &mut BTreeMap<String, Entry>) -> Result<()> {
    for name in names_in(dir)? {
        let path = dir.join(&name);
        let relative = format!("{prefix}{name}");
        let meta = fs::symlink_metadata(&path).with_context(|| format!("cannot read {}", path.display()))?;
        let entry = if meta.is_dir() {
            walk(&path, &format!("{relative}/"), entries)?;
            Entry::Dir
        } else if meta.file_type().is_symlink() {
            let target = fs::read_link(&path).with_context(|| format!("cannot read {}", path.display()))?;
            Entry::Link(target.to_string_lossy().into_owned())
        } else if meta.is_file() {
            Entry::File {
                executable: meta.permissions().mode() & 0o111 != 0,
                len: Some(meta.len()),
            }
        } else {
            // A FIFO or device would block or mislead the checksum reader.
            bail!("{relative} in the archive is neither a file, a directory nor a link");
        };
        entries.insert(relative, entry);
    }
    Ok(())
}

fn names_in(dir: &Path) -> Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in fs::read_dir(dir).with_context(|| format!("cannot list {}", dir.display()))? {
        let entry = entry.with_context(|| format!("cannot list {}", dir.display()))?;
        names.push(entry.file_name().to_string_lossy().into_owned());
    }
    names.sort();
    Ok(names)
}

fn compare(wanted: &BTreeMap<String, Entry>, found: &BTreeMap<String, Entry>) -> Vec<String> {
    let mut problems = Vec::new();
    for (path, entry) in wanted {
        match found.get(path) {
            None => problems.push(format!("{path} is missing ({})", entry.describe())),
            Some(got) if !entry.matches(got) => problems.push(format!(
                "{path}: found {}, expected {}",
                got.describe(),
                entry.describe()
            )),
            Some(_) => {}
        }
    }
    for (path, entry) in found {
        if !wanted.contains_key(path) {
            problems.push(format!("{path} is not part of the layout ({})", entry.describe()));
        }
    }
    problems
}

/// `sha256sum --check` alone would miss files omitted from `SHA256SUMS`.
fn sums(top: &Path, found: &BTreeMap<String, Entry>) -> Result<Vec<String>> {
    let Ok(text) = fs::read_to_string(top.join(SUMS)) else {
        return Ok(vec![format!("{SUMS} cannot be read")]);
    };
    let mut listed = BTreeSet::new();
    let mut repeated = Vec::new();
    for path in text
        .lines()
        .filter_map(|line| line.split_once("  ").map(|(_, path)| path))
    {
        if !listed.insert(path) {
            repeated.push(format!("{SUMS} lists {path} more than once"));
        }
    }
    let files: BTreeSet<&str> = found
        .iter()
        .filter(|(path, entry)| matches!(entry, Entry::File { .. }) && path.as_str() != SUMS)
        .map(|(path, _)| path.as_str())
        .collect();
    let mut problems: Vec<String> = files
        .difference(&listed)
        .map(|path| format!("{SUMS} does not list {path}"))
        .chain(
            listed
                .difference(&files)
                .map(|path| format!("{SUMS} lists {path}, which is not a file of the archive")),
        )
        .chain(repeated)
        .collect();
    if !passes(
        Command::new("sha256sum")
            .args(["--check", "--strict", "--quiet", SUMS])
            .current_dir(top),
    )? {
        problems.push(format!("`sha256sum --check {SUMS}` fails"));
    }
    Ok(problems)
}

fn binaries(top: &Path, items: &[Item]) -> Result<Vec<String>> {
    let mut problems = Vec::new();
    for item in items {
        if !matches!(item.content, Content::File { executable: true, .. }) {
            continue;
        }
        let path = top.join(&item.path);
        match elf::has_symbol_table(&path) {
            Ok(false) => {}
            Ok(true) => problems.push(format!("{} is not stripped (it has a symbol table)", item.path)),
            Err(err) => problems.push(format!("{}: {err:#}", item.path)),
        }
    }
    Ok(problems)
}

fn entry(path: &Path) -> Result<Vec<String>> {
    if !path.is_file() {
        return Ok(Vec::new());
    }
    let mut problems = desktop::problems(path)?;
    match desktop::validate(path)? {
        Some(true) => println!("dist: desktop-file-validate accepts {DESKTOP_ENTRY}"),
        Some(false) => problems.push(format!("desktop-file-validate rejects {DESKTOP_ENTRY}")),
        None => println!(
            "dist: desktop-file-validate is not installed; {DESKTOP_ENTRY} was checked for its keys only"
        ),
    }
    Ok(problems)
}

fn passes(cmd: &mut Command) -> Result<bool> {
    let out = cmd::output(cmd)?;
    for line in String::from_utf8_lossy(&out.stdout)
        .lines()
        .chain(String::from_utf8_lossy(&out.stderr).lines())
    {
        println!("  {line}");
    }
    Ok(out.status.success())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dist::fixtures::{fake_elf, fake_inputs};
    use crate::dist::layout;
    use crate::dist::pack::pack;
    use crate::testdir::TestDir;

    fn packed(name: &str) -> (TestDir, Names, Vec<Item>) {
        let dir = TestDir::new(name);
        let items = layout::items(&fake_inputs(&dir)).unwrap();
        let names = Names::new("0.1.0", "x86_64", layout::System::Linux);
        pack(&dir.path().join("out"), &names, &items, None).unwrap();
        (dir, names, items)
    }

    #[test]
    fn a_special_file_is_refused() {
        let dir = TestDir::new("dist-fifo");
        dir.write(&dir.path().join("top/a"), "");
        let fifo = dir.path().join("top/pipe");
        let made = Command::new("mkfifo").arg(&fifo).status();
        if !made.is_ok_and(|status| status.success()) {
            return; // no mkfifo here (Windows)
        }
        let err = listing(&dir.path().join("top")).unwrap_err().to_string();
        assert!(err.contains("pipe in the archive is neither"), "{err}");
    }

    fn entry_times(archive: &Path) -> BTreeSet<String> {
        let listing = cmd::stdout(
            Command::new("tar")
                .args(["--list", "--verbose", "--full-time", "--utc"])
                .arg("--use-compress-program=zstd")
                .arg("--file")
                .arg(archive),
        )
        .unwrap();
        listing
            .lines()
            .map(|line| {
                let fields: Vec<&str> = line.split_whitespace().collect();
                format!("{} {}", fields[3], fields[4])
            })
            .collect()
    }

    #[test]
    fn every_entry_gets_the_epoch_and_equal_inputs_give_an_equal_archive() {
        let (dir, names, items) = packed("dist-twice");
        let out = dir.path().join("out");
        let archive = out.join(names.archive());
        // tar stores whole seconds, so two packs can match even without an epoch.
        assert_ne!(
            entry_times(&archive),
            BTreeSet::from(["2026-01-02 00:00:00".to_owned()])
        );
        let epoch = Some(1_767_312_000);
        pack(&out, &names, &items, epoch).unwrap();
        assert_eq!(
            entry_times(&archive),
            BTreeSet::from(["2026-01-02 00:00:00".to_owned()])
        );
        let first = fs::read(&archive).unwrap();
        pack(&out, &names, &items, epoch).unwrap();
        assert!(fs::read(&archive).unwrap() == first);
    }

    #[test]
    fn a_tampered_or_unstripped_archive_fails_its_check() {
        let (dir, names, mut items) = packed("dist-tampered");
        let out = dir.path().join("out");
        let unstripped = dir.path().join("unstripped");
        fs::write(&unstripped, fake_elf(&[0, 2])).unwrap();
        let gui = items
            .iter_mut()
            .find(|item| item.path == "bin/ned-editor")
            .unwrap();
        gui.content = Content::File {
            source: unstripped,
            executable: true,
        };
        pack(&out, &names, &items, None).unwrap();
        let top = out.join(&names.top);
        fs::write(top.join("README"), "stray\n").unwrap();
        fs::write(top.join("LICENSE"), "changed\n").unwrap();
        let archive = out.join(names.archive());
        cmd::stdout(
            Command::new("tar")
                .arg("--create")
                .arg("--use-compress-program=zstd")
                .arg("--file")
                .arg(&archive)
                .arg(&names.top)
                .current_dir(&out),
        )
        .unwrap();
        let problems = check(&out, &names, &items).unwrap();
        let has = |needle: &str| problems.iter().any(|p| p.contains(needle));
        assert!(has("README is not part of the layout"), "{problems:#?}");
        assert!(has("SHA256SUMS does not list README"), "{problems:#?}");
        assert!(has("`sha256sum --check SHA256SUMS` fails"), "{problems:#?}");
        assert!(has("bin/ned-editor is not stripped"), "{problems:#?}");
        assert!(has(".sha256 does not match the archive"), "{problems:#?}");
    }
}
