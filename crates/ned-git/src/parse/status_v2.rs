// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `git status -z --porcelain=v2 --branch --show-stash` leaves paths unquoted.
//! A rename's original path occupies a separate NUL-terminated record.

use std::str;

use memchr::memchr;

use super::quoted_path::RepoPath;
use crate::error::GitError;
use crate::gix_reads::IndexEntry;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Status {
    pub branch: BranchHeader,
    /// Git omits the stash header when the count is zero.
    pub stashes: u32,
    pub entries: Vec<StatusEntry>,
}

impl Status {
    pub fn untracked(&self) -> impl Iterator<Item = &RepoPath> {
        self.entries
            .iter()
            .filter(|e| e.change == Change::Untracked)
            .map(|e| &e.path)
    }

    pub fn unmerged(&self) -> impl Iterator<Item = &StatusEntry> {
        self.entries
            .iter()
            .filter(|e| matches!(e.change, Change::Unmerged { .. }))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BranchHeader {
    /// The commit `HEAD` names (`None` before the first commit: `(initial)`).
    pub oid: Option<String>,
    /// The branch (`None` when `HEAD` is detached).
    pub head: Option<String>,
    pub upstream: Option<String>,
    /// With an upstream, `None` can mean a deleted branch or unknown counts (`+? -?`).
    pub ahead_behind: Option<(u32, u32)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusEntry {
    /// The path (the new name of a rename).
    pub path: RepoPath,
    pub change: Change,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    Tracked {
        /// The index's change against `HEAD` (`X`).
        index: Code,
        /// The worktree's change against the index (`Y`).
        worktree: Code,
        submodule: Option<SubmoduleState>,
        /// The modes in `HEAD`, the index and the worktree.
        modes: [u32; 3],
        /// The object ids in `HEAD` and the index.
        oids: [String; 2],
        rename: Option<Rename>,
    },
    Unmerged {
        /// The conflict's two codes (`UU` both modified, `AA` both added, `DU` deleted by us …).
        codes: [Code; 2],
        submodule: Option<SubmoduleState>,
        /// The base, ours and theirs in index order, omitting missing sides.
        stages: Vec<IndexEntry>,
    },
    Untracked,
    Ignored,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rename {
    pub from: RepoPath,
    pub copy: bool,
    /// The similarity in percent.
    pub score: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Code {
    Unmodified,
    Modified,
    TypeChanged,
    Added,
    Deleted,
    Renamed,
    Copied,
    Unmerged,
}

impl Code {
    pub(crate) fn parse(byte: u8) -> Option<Code> {
        Some(match byte {
            b'.' => Code::Unmodified,
            b'M' => Code::Modified,
            b'T' => Code::TypeChanged,
            b'A' => Code::Added,
            b'D' => Code::Deleted,
            b'R' => Code::Renamed,
            b'C' => Code::Copied,
            b'U' => Code::Unmerged,
            _ => return None,
        })
    }

    pub fn letter(self) -> char {
        match self {
            Code::Unmodified => '.',
            Code::Modified => 'M',
            Code::TypeChanged => 'T',
            Code::Added => 'A',
            Code::Deleted => 'D',
            Code::Renamed => 'R',
            Code::Copied => 'C',
            Code::Unmerged => 'U',
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SubmoduleState {
    pub commit_changed: bool,
    /// It has tracked changes.
    pub modified: bool,
    pub untracked: bool,
}

pub fn parse(out: &[u8]) -> Result<Status, GitError> {
    if !out.is_empty() && !out.ends_with(b"\0") {
        return Err(bad("the output ends inside a record"));
    }
    let mut status = Status::default();
    let mut records = Records(out);
    while let Some(record) = records.next() {
        match record.first() {
            Some(b'#') => header(&mut status, record)?,
            Some(b'1') => status.entries.push(ordinary(record, None)?),
            Some(b'2') => {
                let from = records
                    .next()
                    .ok_or_else(|| bad("a rename without its original path"))?;
                status.entries.push(ordinary(record, Some(from))?);
            }
            Some(b'u') => status.entries.push(unmerged(record)?),
            Some(b'?') => status.entries.push(plain(record, Change::Untracked)?),
            Some(b'!') => status.entries.push(plain(record, Change::Ignored)?),
            _ => return Err(bad(&format!("record {:?}", String::from_utf8_lossy(record)))),
        }
    }
    Ok(status)
}

struct Records<'a>(&'a [u8]);

impl<'a> Iterator for Records<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<&'a [u8]> {
        if self.0.is_empty() {
            return None;
        }
        let end = memchr(0, self.0)?;
        let record = &self.0[..end];
        self.0 = &self.0[end + 1..];
        Some(record)
    }
}

fn bad(what: &str) -> GitError {
    GitError::parse("status", format!("porcelain v2: {what}"))
}

fn header(status: &mut Status, record: &[u8]) -> Result<(), GitError> {
    let text = str::from_utf8(record).map_err(|_| bad("a header that is not UTF-8"))?;
    let rest = text.strip_prefix("# ").unwrap_or(text);
    let (key, value) = rest.split_once(' ').unwrap_or((rest, ""));
    let branch = &mut status.branch;
    match key {
        "branch.oid" => branch.oid = (value != "(initial)").then(|| value.to_owned()),
        "branch.head" => branch.head = (value != "(detached)").then(|| value.to_owned()),
        "branch.upstream" => branch.upstream = Some(value.to_owned()),
        "branch.ab" if value == "+? -?" => branch.ahead_behind = None,
        "branch.ab" => branch.ahead_behind = Some(ahead_behind(value)?),
        "stash" => status.stashes = value.parse().map_err(|_| bad("# stash"))?,
        // Ignore headers added by newer Git versions.
        _ => {}
    }
    Ok(())
}

fn ahead_behind(value: &str) -> Result<(u32, u32), GitError> {
    let parsed = value.split_once(' ').and_then(|(ahead, behind)| {
        let ahead = ahead.strip_prefix('+')?.parse().ok()?;
        let behind = behind.strip_prefix('-')?.parse().ok()?;
        Some((ahead, behind))
    });
    parsed.ok_or_else(|| bad("# branch.ab"))
}

/// The path after the `n` fields may itself contain spaces.
fn fields(record: &[u8], n: usize) -> Result<(Vec<&[u8]>, &[u8]), GitError> {
    let mut rest = record.get(2..).ok_or_else(|| bad("a short record"))?;
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let space = memchr(b' ', rest).ok_or_else(|| bad("a short record"))?;
        out.push(&rest[..space]);
        rest = &rest[space + 1..];
    }
    Ok((out, rest))
}

fn codes(xy: &[u8]) -> Result<[Code; 2], GitError> {
    match xy {
        [x, y] => Ok([
            Code::parse(*x).ok_or_else(|| bad("XY"))?,
            Code::parse(*y).ok_or_else(|| bad("XY"))?,
        ]),
        _ => Err(bad("XY")),
    }
}

fn submodule(field: &[u8]) -> Result<Option<SubmoduleState>, GitError> {
    match field {
        b"N..." => Ok(None),
        [b'S', c, m, u] => Ok(Some(SubmoduleState {
            commit_changed: *c == b'C',
            modified: *m == b'M',
            untracked: *u == b'U',
        })),
        _ => Err(bad("the submodule field")),
    }
}

fn mode(field: &[u8]) -> Result<u32, GitError> {
    str::from_utf8(field)
        .ok()
        .and_then(|m| u32::from_str_radix(m, 8).ok())
        .ok_or_else(|| bad("a mode"))
}

fn oid(field: &[u8]) -> Result<String, GitError> {
    str::from_utf8(field)
        .map(str::to_owned)
        .map_err(|_| bad("an object id"))
}

fn ordinary(record: &[u8], from: Option<&[u8]>) -> Result<StatusEntry, GitError> {
    let renamed = from.is_some();
    let (f, path) = fields(record, if renamed { 8 } else { 7 })?;
    let [index, worktree] = codes(f[0])?;
    let rename = match from {
        None => None,
        Some(from) => {
            let (kind, score) = f[7].split_first().ok_or_else(|| bad("the rename score"))?;
            let score = str::from_utf8(score)
                .ok()
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| bad("the rename score"))?;
            Some(Rename {
                from: RepoPath::from_bytes(from),
                copy: *kind == b'C',
                score,
            })
        }
    };
    Ok(StatusEntry {
        path: RepoPath::from_bytes(path),
        change: Change::Tracked {
            index,
            worktree,
            submodule: submodule(f[1])?,
            modes: [mode(f[2])?, mode(f[3])?, mode(f[4])?],
            oids: [oid(f[5])?, oid(f[6])?],
            rename,
        },
    })
}

fn unmerged(record: &[u8]) -> Result<StatusEntry, GitError> {
    let (f, path) = fields(record, 9)?;
    // XY sub m1 m2 m3 mW h1 h2 h3. The worktree mode has no index stage.
    let mut stages = Vec::with_capacity(3);
    for stage in 1..=3 {
        let mode = mode(f[stage + 1])?;
        if mode != 0 {
            stages.push(IndexEntry {
                stage: stage as u32,
                mode,
                oid: oid(f[stage + 5])?,
            });
        }
    }
    Ok(StatusEntry {
        path: RepoPath::from_bytes(path),
        change: Change::Unmerged {
            codes: codes(f[0])?,
            submodule: submodule(f[1])?,
            stages,
        },
    })
}

fn plain(record: &[u8], change: Change) -> Result<StatusEntry, GitError> {
    let path = record
        .get(2..)
        .filter(|p| !p.is_empty())
        .ok_or_else(|| bad("a record without a path"))?;
    Ok(StatusEntry {
        path: RepoPath::from_bytes(path),
        change,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const OID: &str = "61780798228d17af2d34fce4cfbdf35556832472";

    fn sample() -> Vec<u8> {
        let mut out = Vec::new();
        for record in [
            "# branch.oid 30ca5a77e98f03a752a82d17bfaa5f429a9e8e3f".to_owned(),
            "# branch.head main".to_owned(),
            "# branch.upstream origin/main".to_owned(),
            "# branch.ab +1 -2".to_owned(),
            "# stash 1".to_owned(),
            format!("1 .M N... 100644 100644 100644 {OID} {OID} a file.txt"),
            format!("2 R. N... 100644 100644 100644 {OID} {OID} R100 renamed_a"),
            "a".to_owned(),
            format!("u UU N... 100644 100644 100644 100644 {OID} {OID} {OID} conflict.c"),
            "1 M. SC.U 160000 160000 160000 0000000000000000000000000000000000000000 \
             1111111111111111111111111111111111111111 sub"
                .to_owned(),
            "? new.txt".to_owned(),
            "? tmpdir/".to_owned(),
            "! target/".to_owned(),
        ] {
            out.extend_from_slice(record.as_bytes());
            out.push(0);
        }
        out
    }

    #[test]
    fn every_record_type_parses() {
        let status = parse(&sample()).unwrap();
        assert_eq!(status.branch.head.as_deref(), Some("main"));
        assert_eq!(status.branch.upstream.as_deref(), Some("origin/main"));
        assert_eq!(status.branch.ahead_behind, Some((1, 2)));
        assert_eq!(status.stashes, 1);
        assert_eq!(status.entries.len(), 7);
        let first = &status.entries[0];
        assert_eq!(first.path.to_string(), "a file.txt", "paths keep their spaces");
        assert!(matches!(
            first.change,
            Change::Tracked {
                index: Code::Unmodified,
                worktree: Code::Modified,
                modes: [0o100644, 0o100644, 0o100644],
                rename: None,
                ..
            }
        ));
        let Change::Tracked {
            rename: Some(rename), ..
        } = &status.entries[1].change
        else {
            panic!("a rename: {:?}", status.entries[1]);
        };
        assert_eq!(
            (rename.from.to_string().as_str(), rename.score, rename.copy),
            ("a", 100, false)
        );
        assert!(matches!(
            status.entries[2].change,
            Change::Unmerged {
                codes: [Code::Unmerged, Code::Unmerged],
                ..
            }
        ));
        let Change::Tracked { submodule, .. } = status.entries[3].change else {
            panic!("a submodule");
        };
        assert_eq!(
            submodule,
            Some(SubmoduleState {
                commit_changed: true,
                modified: false,
                untracked: true
            })
        );
        let untracked: Vec<_> = status.untracked().map(ToString::to_string).collect();
        assert_eq!(untracked, ["new.txt", "tmpdir/"]);
        assert_eq!(status.entries[6].change, Change::Ignored);
        assert_eq!(status.unmerged().count(), 1);
    }

    #[test]
    fn broken_records_are_errors() {
        assert!(parse(b"? one\0? part").is_err(), "incomplete path");
        assert!(parse(b"1 .M\0").is_err());
        assert!(
            parse(b"2 R. N... 100644 100644 100644 a b R100 x\0").is_err(),
            "no original path"
        );
        assert!(parse(b"Z what\0").is_err());
        assert_eq!(parse(b"# branch.ab +? -?\0").unwrap().branch.ahead_behind, None);
        assert!(parse(b"# branch.ab 1 2\0").is_err());
    }
}
