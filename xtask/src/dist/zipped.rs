// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Pack and check the macOS and Windows zips. Use the built-in SHA-256 because
//! `sha256sum` is unavailable on Windows and some Macs.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime, ZipArchive, ZipWriter};

use super::layout::{Content, Item, Names, SUMS};
use super::sha256;
use crate::cmd;
use crate::date;
use crate::tree;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Entry {
    /// A file and whether its mode makes it executable.
    File(Vec<u8>, bool),
    Link(String),
}

/// ZIP timestamps before 1980 fall back to 1980-01-01.
fn stamp(epoch: Option<u64>) -> DateTime {
    let secs = epoch.unwrap_or_else(date::unix_now);
    let (year, month, day, hour, minute, second) = date::civil(secs);
    let narrow = |value: u64| u8::try_from(value).unwrap_or(0);
    u16::try_from(year)
        .ok()
        .and_then(|year| {
            DateTime::from_date_and_time(
                year,
                narrow(u64::from(month)),
                narrow(u64::from(day)),
                narrow(hour),
                narrow(minute),
                narrow(second),
            )
            .ok()
        })
        .unwrap_or_default()
}

/// Keep paths sorted for reproducibility. The two spaces before each path match `sha256sum` text mode.
pub fn pack(out: &Path, names: &Names, items: &[Item], epoch: Option<u64>) -> Result<PathBuf> {
    tree::fresh_dir(out)?;
    let archive = out.join(names.archive());
    let file = File::create(&archive).with_context(|| format!("cannot create {}", archive.display()))?;
    let mut zip = ZipWriter::new(file);
    // On Windows the zip crate defaults to DOS entries, which lose executable bits.
    let options = SimpleFileOptions::default()
        .system(zip::System::Unix)
        .compression_method(CompressionMethod::Deflated)
        .compression_level(Some(9))
        .last_modified_time(stamp(epoch));
    let mut dirs = BTreeSet::new();
    for item in items {
        for (at, _) in item.path.match_indices('/') {
            dirs.insert(item.path[..at].to_owned());
        }
    }
    zip.add_directory(format!("{}/", names.top), options.unix_permissions(0o755))?;
    for dir in &dirs {
        zip.add_directory(format!("{}/{dir}/", names.top), options.unix_permissions(0o755))?;
    }
    let mut sums = String::new();
    for item in items {
        let name = format!("{}/{}", names.top, item.path);
        match &item.content {
            Content::Link(target) => zip.add_symlink(name, target, options.unix_permissions(0o755))?,
            Content::File { source, executable } => {
                let mode = if *executable { 0o755 } else { 0o644 };
                zip.start_file(name, options.unix_permissions(mode))?;
                let bytes = fs::read(source).with_context(|| format!("cannot read {}", source.display()))?;
                zip.write_all(&bytes)
                    .with_context(|| format!("cannot pack {}", source.display()))?;
                sums.push_str(&format!("{}  {}\n", sha256::hex(&bytes), item.path));
            }
        }
    }
    zip.start_file(format!("{}/{SUMS}", names.top), options.unix_permissions(0o644))?;
    zip.write_all(sums.as_bytes())?;
    zip.finish().context("cannot finish the zip")?;
    let bytes = fs::read(&archive).with_context(|| format!("cannot read {}", archive.display()))?;
    let checksum = out.join(names.checksum());
    fs::write(
        &checksum,
        format!("{}  {}\n", sha256::hex(&bytes), names.archive()),
    )
    .with_context(|| format!("cannot write {}", checksum.display()))?;
    Ok(archive)
}

pub fn read(out: &Path, names: &Names, items: &[Item]) -> Result<(BTreeMap<String, Entry>, Vec<String>)> {
    let archive = out.join(names.archive());
    let mut problems = Vec::new();
    let bytes = fs::read(&archive).with_context(|| format!("cannot read {}", archive.display()))?;
    let listed = fs::read_to_string(out.join(names.checksum())).unwrap_or_default();
    if listed != format!("{}  {}\n", sha256::hex(&bytes), names.archive()) {
        problems.push(format!("{} does not match the zip", names.checksum()));
    }
    let mut zip = ZipArchive::new(File::open(&archive)?).context("the zip cannot be read")?;
    let prefix = format!("{}/", names.top);
    let mut entries = BTreeMap::new();
    for index in 0..zip.len() {
        let mut entry = zip.by_index(index)?;
        let name = entry.name()?.into_owned();
        let Some(path) = name.strip_prefix(&prefix) else {
            problems.push(format!("{name} lies outside {prefix}"));
            continue;
        };
        if entry.is_dir() || path.is_empty() {
            continue;
        }
        let mut content = Vec::new();
        entry
            .read_to_end(&mut content)
            .with_context(|| format!("cannot unpack {name}"))?;
        let found = if entry.is_symlink() {
            Entry::Link(String::from_utf8_lossy(&content).into_owned())
        } else {
            Entry::File(content, entry.unix_mode().is_some_and(|mode| mode & 0o111 != 0))
        };
        entries.insert(path.to_owned(), found);
    }
    println!("dist: the files of {}", archive.display());
    for (path, entry) in &entries {
        match entry {
            Entry::File(content, _) => println!("  {path:<44} {}", super::size(content.len() as u64)),
            Entry::Link(target) => println!("  {path:<44} -> {target}"),
        }
    }
    problems.extend(compare(items, &entries));
    problems.extend(check_sums(&entries));
    Ok((entries, problems))
}

fn compare(items: &[Item], entries: &BTreeMap<String, Entry>) -> Vec<String> {
    let mut problems = Vec::new();
    for item in items {
        let path = &item.path;
        match (&item.content, entries.get(path)) {
            (_, None) => problems.push(format!("{path} is missing")),
            (Content::File { executable, .. }, Some(Entry::File(_, mode))) => {
                if *executable && !mode {
                    problems.push(format!("{path} is not executable"));
                } else if !executable && *mode {
                    problems.push(format!("{path} is executable, which a data file is not"));
                }
            }
            (Content::File { .. }, Some(Entry::Link(_))) => problems.push(format!("{path} is a link")),
            (Content::Link(target), Some(Entry::Link(found))) if found == target => {}
            (Content::Link(target), Some(_)) => problems.push(format!("{path} is not a link to {target}")),
        }
    }
    match entries.get(SUMS) {
        None => problems.push(format!("{SUMS} is missing")),
        Some(Entry::Link(_)) => problems.push(format!("{SUMS} is a link, not a file")),
        Some(Entry::File(..)) => {}
    }
    let wanted: BTreeSet<&str> = items.iter().map(|item| item.path.as_str()).collect();
    for path in entries.keys() {
        if path != SUMS && !wanted.contains(path.as_str()) {
            problems.push(format!("{path} is not part of the layout"));
        }
    }
    problems
}

fn check_sums(entries: &BTreeMap<String, Entry>) -> Vec<String> {
    let Some(Entry::File(bytes, _)) = entries.get(SUMS) else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(bytes);
    let mut problems = Vec::new();
    let mut listed = BTreeSet::new();
    for line in text.lines() {
        let Some((sum, path)) = line.split_once("  ") else {
            problems.push(format!("{SUMS}: a malformed line `{line}`"));
            continue;
        };
        if !listed.insert(path) {
            problems.push(format!("{SUMS} names {path} more than once"));
            continue;
        }
        match entries.get(path) {
            Some(Entry::File(content, _)) if sha256::hex(content) == sum => {}
            Some(Entry::File(..)) => problems.push(format!("{path} does not match its checksum in {SUMS}")),
            Some(Entry::Link(_)) => problems.push(format!("{SUMS} names {path}, a link")),
            None => problems.push(format!("{SUMS} names {path}, which the zip lacks")),
        }
    }
    for (path, entry) in entries {
        if path != SUMS && matches!(entry, Entry::File(..)) && !listed.contains(path.as_str()) {
            problems.push(format!("{SUMS} does not name {path}"));
        }
    }
    problems
}

pub fn unpack(out: &Path, names: &Names) -> Result<PathBuf> {
    let unpacked = out.join("check");
    tree::remove_dir_all_if_exists(&unpacked)?;
    let archive = out.join(names.archive());
    let mut zip = ZipArchive::new(File::open(&archive)?).context("the zip cannot be read")?;
    zip.extract(&unpacked).context("the zip cannot be unpacked")?;
    Ok(unpacked.join(&names.top))
}

pub fn versions(top: &Path, programs: &[(&str, &str)], version: &str) -> Vec<String> {
    let mut problems = Vec::new();
    for (program, name) in programs {
        let said = cmd::stdout(Command::new(top.join(program)).arg("--version"));
        let wanted = format!("{name} {version}");
        match said {
            Ok(text) if text.trim() == wanted => println!("dist: {program} --version: {wanted}"),
            Ok(text) => problems.push(format!(
                "{program} --version printed `{}`, not `{wanted}`",
                text.trim()
            )),
            Err(err) => problems.push(format!("{program} does not start: {err:#}")),
        }
    }
    problems
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dist::layout::System;
    use crate::testdir::TestDir;

    fn file(content: &[u8]) -> Entry {
        Entry::File(content.to_vec(), false)
    }

    #[test]
    fn a_changed_file_fails_its_checksum() {
        let mut entries = BTreeMap::new();
        entries.insert("a.txt".to_owned(), file(b"a"));
        entries.insert("b.txt".to_owned(), file(b"b"));
        entries.insert(
            SUMS.to_owned(),
            file(
                format!(
                    "{}  a.txt\n{}  b.txt\n",
                    sha256::hex(b"a"),
                    sha256::hex(b"changed")
                )
                .as_bytes(),
            ),
        );
        assert_eq!(
            check_sums(&entries),
            ["b.txt does not match its checksum in SHA256SUMS"]
        );
    }

    #[test]
    fn checksums_follow_even_the_last_file_in_the_zip() {
        let dir = TestDir::new("dist-zip-sums");
        let source = dir.path().join("source");
        dir.write(&source, "packed");
        let items = [Item::file("z.txt", &source, false)];
        let names = Names::new("0.1.0", "x86_64", System::Windows);
        let out = dir.path().join("out");
        let archive = pack(&out, &names, &items, None).unwrap();
        let mut zip = ZipArchive::new(File::open(archive).unwrap()).unwrap();
        let last = zip.len() - 1;
        let mut packed = Vec::new();
        zip.by_index(last - 1).unwrap().read_to_end(&mut packed).unwrap();
        assert_eq!(packed.as_slice(), b"packed");
        let mut text = String::new();
        let mut sums = zip.by_index(last).unwrap();
        assert_eq!(sums.name().unwrap().into_owned(), format!("{}/{SUMS}", names.top));
        sums.read_to_string(&mut text).unwrap();
        assert_eq!(text, format!("{}  z.txt\n", sha256::hex(&packed)));
    }

    #[test]
    fn a_repeated_sum_a_linked_sums_file_and_an_executable_data_file_are_named() {
        let line = format!("{}  a.txt\n", sha256::hex(b"a"));
        let mut entries = BTreeMap::from([
            ("a.txt".to_owned(), file(b"a")),
            (SUMS.to_owned(), file(line.repeat(2).as_bytes())),
        ]);
        assert_eq!(check_sums(&entries), ["SHA256SUMS names a.txt more than once"]);
        let data = Item::file("a.txt", "a.txt", false);
        entries.insert("a.txt".to_owned(), Entry::File(b"a".to_vec(), true));
        entries.insert(SUMS.to_owned(), Entry::Link("x".to_owned()));
        assert_eq!(
            compare(&[data], &entries),
            [
                "a.txt is executable, which a data file is not",
                "SHA256SUMS is a link, not a file"
            ]
        );
    }

    #[test]
    fn links_and_modes_survive_the_zip_and_equal_inputs_give_an_equal_zip() {
        let dir = TestDir::new("dist-zipped");
        let program = dir.path().join("ned");
        let notes = dir.path().join("notes");
        dir.write(&program, "a program");
        dir.write(&notes, "notes");
        let items = vec![
            Item::file("bin/ned", &program, true),
            Item {
                path: "bin/ned-edit".to_owned(),
                content: Content::Link("ned".to_owned()),
            },
            Item::file("notes", &notes, false),
        ];
        let out = dir.path().join("out");
        let names = Names::new("0.1.0", "aarch64", System::Macos);
        fs::create_dir_all(&out).unwrap();
        fs::write(out.join("ned-0.0.9-aarch64-macos.zip"), "an older release\n").unwrap();
        let archive = pack(&out, &names, &items, Some(1_767_225_600)).unwrap();
        let mut left: Vec<String> = fs::read_dir(&out)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left, [names.archive(), names.checksum()]);
        let (entries, problems) = read(&out, &names, &items).unwrap();
        assert_eq!(problems, Vec::<String>::new());
        assert_eq!(entries["bin/ned"], Entry::File(b"a program".to_vec(), true));
        assert_eq!(entries["bin/ned-edit"], Entry::Link("ned".to_owned()));
        assert_eq!(entries["notes"], file(b"notes"));
        let first = fs::read(&archive).unwrap();
        pack(&out, &names, &items, Some(1_767_225_600)).unwrap();
        assert_eq!(fs::read(&archive).unwrap(), first);

        // Windows may require privileges to create symlinks.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let top = unpack(&out, &names).unwrap();
            let link = top.join("bin/ned-edit");
            assert_eq!(fs::read_link(&link).unwrap(), Path::new("ned"));
            assert_eq!(fs::read_to_string(&link).unwrap(), "a program");
            let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&top.join("bin/ned")), 0o755);
            assert_eq!(mode(&top.join("notes")), 0o644);
        }

        let promised = vec![
            Item::file("bin/ned", &program, true),
            Item {
                path: "bin/ned-edit".to_owned(),
                content: Content::Link("ned-editor".to_owned()),
            },
            Item::file("notes", &notes, true),
            Item::file("README.md", &notes, false),
        ];
        let (_, problems) = read(&out, &names, &promised).unwrap();
        assert_eq!(
            problems,
            [
                "bin/ned-edit is not a link to ned-editor",
                "notes is not executable",
                "README.md is missing",
            ]
        );
    }
}
