// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `git for-each-ref` uses NUL-separated fields, one ref per line. Subjects occupy a single line.

use std::str;

use crate::error::GitError;

pub const FORMAT: &str =
    "--format=%(refname)%00%(objectname)%00%(objectname:short)%00%(upstream)%00%(push)%00%(subject)";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RefEntry {
    /// Its full name (`refs/heads/main`).
    pub name: String,
    pub oid: String,
    pub short: String,
    pub upstream: Option<String>,
    pub push: Option<String>,
    pub subject: String,
}

impl RefEntry {
    pub fn short_name(&self) -> &str {
        short_name(&self.name)
    }
}

pub fn short_name(full: &str) -> &str {
    ["refs/heads/", "refs/remotes/", "refs/tags/", "refs/"]
        .iter()
        .find_map(|prefix| full.strip_prefix(prefix))
        .unwrap_or(full)
}

pub fn parse(out: &[u8]) -> Result<Vec<RefEntry>, GitError> {
    out.split(|&b| b == b'\n')
        .filter(|line| !line.is_empty())
        .map(entry)
        .collect()
}

fn entry(line: &[u8]) -> Result<RefEntry, GitError> {
    let mut fields = line
        .splitn(6, |&b| b == 0)
        .map(|f| String::from_utf8_lossy(f).into_owned());
    let mut next = || {
        fields
            .next()
            .ok_or_else(|| GitError::parse("for-each-ref", "a line with too few fields"))
    };
    let name = next()?;
    let oid = next()?;
    let short = next()?;
    let upstream = non_empty(next()?);
    let push = non_empty(next()?);
    let subject = next()?;
    Ok(RefEntry {
        name,
        oid,
        short,
        upstream,
        push,
        subject,
    })
}

fn non_empty(value: String) -> Option<String> {
    (!value.is_empty()).then_some(value)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Describe {
    pub tag: String,
    /// Commits since the tag.
    pub distance: u32,
    pub short: String,
}

/// Parses `describe --long --tags` (`v1.0-2-g4775309`); tag names may hold `-`.
pub fn parse_describe(out: &[u8]) -> Option<Describe> {
    let line = str::from_utf8(out).ok()?.trim();
    let (rest, short) = line.rsplit_once("-g")?;
    let (tag, distance) = rest.rsplit_once('-')?;
    Some(Describe {
        tag: tag.to_owned(),
        distance: distance.parse().ok()?,
        short: short.to_owned(),
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Contained {
    pub tag: String,
    /// The commits in the tag but not in `HEAD`.
    pub distance: u32,
}

/// `describe --contains` can append a chain of parent steps, as in `v1.1~3^2~1`.
pub fn contained_tag(out: &[u8]) -> Option<&str> {
    let line = str::from_utf8(out).ok()?.trim();
    let tag = &line[..line.find(['~', '^']).unwrap_or(line.len())];
    (!tag.is_empty()).then_some(tag)
}

/// The counts of `rev-list --left-right --count A...B`.
pub fn left_right(out: &str) -> Option<(u32, u32)> {
    let mut parts = out.split_whitespace().map(str::parse::<u32>);
    Some((parts.next()?.ok()?, parts.next()?.ok()?))
}

/// The count must come from `rev-list --count --left-right <tag>...HEAD`.
pub fn parse_contains(describe: &[u8], count: &[u8]) -> Option<Contained> {
    let tag = contained_tag(describe)?;
    let distance = str::from_utf8(count)
        .ok()?
        .split_ascii_whitespace()
        .next()?
        .parse()
        .ok()?;
    Some(Contained {
        tag: tag.to_owned(),
        distance,
    })
}
