// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Shared by language and major-mode detection. Newer definitions win ties,
//! but a literal glob beats a wildcard and longer globs win within each class.

use globset::{Glob, GlobBuilder};
use regex::{Regex, RegexBuilder};

/// Suffixes to strip if the file name itself matches no glob.
pub const IGNORED_SUFFIXES: &[&str] = &[
    ".orig",
    ".in",
    ".bak",
    ".BAK",
    ".dpkg-dist",
    ".dpkg-new",
    ".dpkg-old",
    ".rpmnew",
    ".rpmorig",
    ".rpmsave",
];

/// Literal flag first, then pattern length.
pub type Specificity = (bool, usize);

pub fn interpreter(first_line: &str) -> Option<&str> {
    let rest = first_line.strip_prefix("#!")?;
    let mut words = rest.split_ascii_whitespace();
    let mut program = words.next()?;
    if file_name(program) == "env" {
        loop {
            let word = words.next()?;
            match word {
                "-u" | "--unset" | "-C" | "--chdir" | "-a" | "--argv0" => {
                    words.next()?;
                }
                "--" => {
                    program = words.find(|w| !w.contains('='))?;
                    break;
                }
                _ if word.starts_with('-') || word.contains('=') => {}
                _ => {
                    program = word;
                    break;
                }
            }
        }
    }
    Some(file_name(program))
}

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// A file name without a backup or version suffix. Both `foo.c~` and `foo.c.~3~` give `foo.c`.
pub fn sans_versions(name: &str) -> &str {
    let Some(stem) = name.strip_suffix('~') else {
        return name;
    };
    match stem.rfind(".~") {
        Some(at) if stem[at + 2..].bytes().all(|b| b.is_ascii_digit()) && at + 2 < stem.len() => &stem[..at],
        _ => stem,
    }
}

pub fn names(name: &str) -> impl Iterator<Item = &str> {
    let name = sans_versions(name);
    let stripped = IGNORED_SUFFIXES.iter().find_map(|s| name.strip_suffix(s));
    std::iter::once(name).chain(stripped)
}

pub fn interpreter_pattern(pattern: &str) -> Result<Regex, regex::Error> {
    RegexBuilder::new(&format!("^(?:{pattern})$")).build()
}

/// Match at component boundaries at any depth unless the glob starts with `/` or `**`.
pub fn file_glob(pattern: &str, fold: bool) -> Result<Glob, globset::Error> {
    let anchored = pattern.starts_with('/') || pattern.starts_with("**");
    let pattern = if anchored {
        pattern.to_owned()
    } else {
        format!("**/{pattern}")
    };
    GlobBuilder::new(&pattern)
        .literal_separator(true)
        .case_insensitive(fold)
        .build()
}

pub fn specificity(pattern: &str) -> Specificity {
    (!pattern.contains(['*', '?', '[', '{']), pattern.len())
}
