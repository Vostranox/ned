// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::fs;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result};

use crate::cmd;

const GROUP: &str = "[Desktop Entry]";

/// `StartupWMClass` must match the window's app_id to associate it with this entry.
const REQUIRED: [(&str, &str); 6] = [
    ("Type", "Application"),
    ("Name", ned_platform::PRODUCT_NAME),
    ("Exec", "ned %F"),
    ("Icon", "ned"),
    ("StartupWMClass", "ned"),
    ("Terminal", "false"),
];

/// GIO recommends applications for an exact MIME type.
const MIME_TYPES: [&str; 5] = [
    "text/plain",
    "text/x-csrc",
    "text/x-c++src",
    "text/x-python",
    "text/rust",
];

pub fn problems(path: &Path) -> Result<Vec<String>> {
    let text = fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
    Ok(problems_of(&text)
        .into_iter()
        .map(|problem| format!("{}: {problem}", path.display()))
        .collect())
}

fn problems_of(text: &str) -> Vec<String> {
    let Some(keys) = group_keys(text) else {
        return vec![format!("no {GROUP} group")];
    };
    let value = |key: &str| keys.iter().find(|(k, _)| *k == key).map(|(_, v)| *v);
    let mut problems: Vec<String> = REQUIRED
        .iter()
        .filter(|(key, wanted)| value(key) != Some(*wanted))
        .map(|(key, wanted)| match value(key) {
            Some(found) => format!("{key}={found}, expected {key}={wanted}"),
            None => format!("{key} is missing, expected {key}={wanted}"),
        })
        .collect();
    let mut seen = std::collections::BTreeSet::new();
    for (key, _) in &keys {
        if !seen.insert(*key) {
            problems.push(format!("{key} appears more than once in {GROUP}"));
        }
    }
    let types = value("MimeType").unwrap_or_default();
    for mime in MIME_TYPES {
        if !types.split(';').any(|t| t == mime) {
            problems.push(format!("MimeType does not list {mime}"));
        }
    }
    problems
}

/// The spec allows spaces around `=`.
fn group_keys(text: &str) -> Option<Vec<(&str, &str)>> {
    let mut lines = text.lines().map(str::trim);
    lines.find(|line| *line == GROUP)?;
    Some(
        lines
            .take_while(|line| !line.starts_with('['))
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .filter_map(|line| line.split_once('='))
            .map(|(key, value)| (key.trim(), value.trim()))
            .collect(),
    )
}

/// The validator can print hints even when the entry passes. Use its exit status.
pub fn validate(path: &Path) -> Result<Option<bool>> {
    if cmd::which("desktop-file-validate").is_none() {
        return Ok(None);
    }
    let out = cmd::output(Command::new("desktop-file-validate").arg(path))?;
    for line in String::from_utf8_lossy(&out.stdout)
        .lines()
        .chain(String::from_utf8_lossy(&out.stderr).lines())
    {
        println!("  desktop-file-validate: {line}");
    }
    Ok(Some(out.status.success()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wildcard_cannot_replace_a_concrete_open_with_type() {
        let entry = include_str!("../../../xtask/dist/linux/ned.desktop");
        assert!(problems_of(entry).is_empty());
        for mime in ["text/plain", "text/x-csrc"] {
            let missing = entry.replace(mime, "text/*");
            assert_eq!(problems_of(&missing), [format!("MimeType does not list {mime}")]);
        }
    }
}
