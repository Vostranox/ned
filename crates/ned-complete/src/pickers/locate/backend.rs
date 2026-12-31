// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Translate file index queries and filter what the backend cannot express.
//! Check locate's scope here because `-b` matches only file names.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ned_base::CancelToken;
use ned_proc::{Capture, JobSpec};
use ned_search::regex::{CaseMode, Context, Matcher, Pattern, Syntax};

use crate::input;
use crate::source::process::ProcessCommand;

pub(super) const EVERYTHING_RESULTS: usize = 1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Backend {
    Everything,
    Spotlight,
    Locate,
}

impl Backend {
    pub(super) fn of(program: &OsStr) -> Backend {
        let stem = Path::new(program)
            .file_stem()
            .map(|stem| stem.to_string_lossy().to_ascii_lowercase());
        match stem.as_deref() {
            Some("es") => Backend::Everything,
            Some("mdfind") => Backend::Spotlight,
            _ => Backend::Locate,
        }
    }

    /// The record separator and the flag that requests it belong to the pipe, outside the job label.
    pub(super) fn job(self, command: ProcessCommand, cancel: &CancelToken) -> (JobSpec, u8) {
        let mut job = command.job(Capture::Stream, cancel);
        match self {
            Self::Spotlight => {
                job.args.insert(0, OsString::from("-0"));
                (job, 0)
            }
            Self::Everything | Self::Locate => (job, b'\n'),
        }
    }
}

pub(super) struct Search {
    pub(super) args: Vec<OsString>,
    pub(super) filter: PathFilter,
}

/// Apply to paths with `/` separators.
#[derive(Default)]
pub(super) struct PathFilter {
    parts: Vec<String>,
    regexes: Vec<Matcher>,
    /// Each prefix ends in `/`. An empty list admits any path.
    prefixes: Vec<String>,
}

impl PathFilter {
    pub(super) fn admits(&self, path: &str) -> bool {
        if !self.prefixes.is_empty() && !self.prefixes.iter().any(|dir| path.starts_with(dir.as_str())) {
            return false;
        }
        if self.parts.is_empty() && self.regexes.is_empty() {
            return true;
        }
        let lower = path.to_lowercase();
        self.parts.iter().all(|part| lower.contains(part.as_str()))
            && self
                .regexes
                .iter()
                .all(|regex| regex.is_match(path.as_bytes()).unwrap_or(false))
    }
}

pub(super) fn search(
    backend: Backend,
    words: &[&str],
    syntax: Syntax,
    scope: &[PathBuf],
    arguments: &[Arc<str>],
    cap: Option<usize>,
) -> Result<Option<Search>, String> {
    if words.is_empty() {
        return Ok(None);
    }
    let arguments = arguments.iter().map(|a| OsString::from(&**a));
    let mut filter = PathFilter::default();
    let args = match backend {
        Backend::Everything => {
            // Request one extra result to detect truncation.
            let mut args = Vec::new();
            if let Some(cap) = cap {
                args.extend([OsString::from("-n"), OsString::from((cap + 1).to_string())]);
            }
            args.extend(arguments);
            for dir in scope {
                args.extend([OsString::from("-path"), dir.clone().into_os_string()]);
            }
            for word in words {
                if is_everything_regex(word) {
                    let regex = input::to_ned_regex(word, syntax).map_err(|err| err.to_string())?;
                    args.extend([OsString::from("-r"), OsString::from(regex)]);
                    continue;
                }
                let word = blanks_unescaped(word);
                let quoted = |text: &str| {
                    if text.contains(' ') {
                        format!("\"{text}\"")
                    } else {
                        text.to_owned()
                    }
                };
                if word.contains(['/', '\\']) {
                    args.push(OsString::from(format!(
                        "path:{}",
                        quoted(&word.replace('/', "\\"))
                    )));
                } else {
                    args.push(OsString::from(quoted(&word)));
                }
            }
            args
        }
        Backend::Spotlight => {
            let mut args: Vec<OsString> = arguments.collect();
            for dir in scope {
                args.extend([OsString::from("-onlyin"), dir.clone().into_os_string()]);
            }
            // Spotlight matches file names. Check regexps and words containing `/` on the paths it returns.
            let mut names = Vec::new();
            for word in words {
                if is_spotlight_regex(word) {
                    let regex = input::to_ned_regex(word, syntax).map_err(|err| err.to_string())?;
                    let pattern = Pattern::compile(&regex, Syntax::Ned, CaseMode::Fold, Context::Picker);
                    let matcher = pattern
                        .and_then(|pattern| pattern.matcher())
                        .map_err(|err| err.to_string())?;
                    filter.regexes.push(matcher);
                    continue;
                }
                let word = blanks_unescaped(word);
                if word.contains('/') {
                    filter.parts.push(word.to_lowercase());
                } else {
                    names.push(format!("kMDItemFSName == \"*{}*\"cd", spotlight_escaped(&word)));
                }
            }
            if names.is_empty() {
                names.push("kMDItemFSName == \"*\"".to_owned());
            }
            args.push(OsString::from(names.join(" && ")));
            args
        }
        Backend::Locate => {
            let mut args = vec![OsString::from("-i"), OsString::from("--regex")];
            args.extend(arguments);
            if !args.iter().any(|arg| arg == "--") {
                args.push(OsString::from("--"));
            }
            for word in words {
                let regex = input::to_ned_regex(word, syntax).map_err(|err| err.to_string())?;
                args.push(OsString::from(to_ere(&regex)?));
            }
            filter.prefixes = scope
                .iter()
                .map(|dir| format!("{}/", ned_platform::path::shown(dir).trim_end_matches('/')))
                .collect();
            args
        }
    };
    Ok(Some(Search { args, filter }))
}

/// In Everything, `.*` is a wildcard, `\` separates directories and `+` and
/// parentheses are common in file names. Reserve `regex:` for ambiguous cases.
fn is_everything_regex(word: &str) -> bool {
    (word.len() > 1 && (word.starts_with('^') || word.ends_with('$'))) || word.contains(".+")
}

/// On macOS `\` can introduce a class escape without conflicting with path separators.
fn is_spotlight_regex(word: &str) -> bool {
    is_everything_regex(word)
        || word.contains(".*")
        || ["\\d", "\\w", "\\s", "\\b"]
            .iter()
            .any(|class| word.contains(class))
}

fn blanks_unescaped(word: &str) -> String {
    word.replace("\\ ", " ")
}

fn spotlight_escaped(word: &str) -> String {
    let mut out = String::with_capacity(word.len());
    for c in word.chars() {
        if matches!(c, '"' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Target glibc ERE, including `\w`, `\s` and `\b`. Greedy quantifiers suffice
/// because locate only checks whether a path matches.
fn to_ere(regex: &str) -> Result<String, String> {
    let unsupported = |what: &str| Err(format!("locate cannot search for {what} in `{regex}`"));
    let mut out = String::with_capacity(regex.len() + 8);
    let mut chars = regex.chars().peekable();
    let mut bracket = false;
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                let Some(e) = chars.next() else {
                    return unsupported("a trailing backslash");
                };
                let class = match e {
                    'd' => Some(("[0-9]", "0-9")),
                    'D' => Some(("[^0-9]", "")),
                    'w' => Some(("\\w", "[:alnum:]_")),
                    'W' => Some(("\\W", "")),
                    's' => Some(("\\s", "[:space:]")),
                    'S' => Some(("\\S", "")),
                    _ => None,
                };
                match (class, e) {
                    (Some((_, "")), _) if bracket => return unsupported("a negated class in brackets"),
                    (Some((_, inside)), _) if bracket => out.push_str(inside),
                    (Some((outside, _)), _) => out.push_str(outside),
                    (None, 'z' | 'Z') if !bracket => out.push('$'),
                    (None, 'A') if !bracket => out.push('^'),
                    (None, 'b' | 'B') if !bracket => {
                        out.push('\\');
                        out.push(e);
                    }
                    (None, 't') => out.push('\t'),
                    (None, 'n') => out.push('\n'),
                    (None, '1'..='9') => return unsupported("a backreference"),
                    (None, 'p' | 'P') => return unsupported("a Unicode class"),
                    (None, ']' | '^' | '-') if bracket => {
                        return unsupported("an escaped `]`, `^` or `-` in brackets");
                    }
                    (None, e) if e.is_ascii_punctuation() && bracket => out.push(e),
                    (None, e) if e.is_ascii_punctuation() || e == ' ' => {
                        out.push('\\');
                        out.push(e);
                    }
                    (None, e) => return unsupported(&format!("`\\{e}`")),
                }
            }
            '[' if !bracket => {
                bracket = true;
                out.push('[');
                // An initial `]` after `[` or `[^` is literal.
                if chars.peek() == Some(&'^') {
                    out.extend(chars.next());
                }
                if chars.peek() == Some(&']') {
                    out.extend(chars.next());
                }
            }
            ']' if bracket => {
                bracket = false;
                out.push(']');
            }
            '(' if !bracket && chars.peek() == Some(&'?') => {
                chars.next();
                match chars.next() {
                    Some(':') => out.push('('),
                    Some('i') if chars.peek() == Some(&')') => {
                        // locate's `-i` already ignores case.
                        chars.next();
                    }
                    Some('=' | '!' | '<') => return unsupported("a lookaround"),
                    _ => return unsupported("a group flag"),
                }
            }
            '*' | '+' | '?' | '}' if !bracket => {
                out.push(c);
                if chars.peek() == Some(&'?') {
                    chars.next();
                }
            }
            c => out.push(c),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(backend: Backend, words: &[&str], scope: &[&str], arguments: &[&str]) -> Vec<String> {
        let scope: Vec<PathBuf> = scope.iter().map(PathBuf::from).collect();
        let arguments: Vec<Arc<str>> = arguments.iter().map(|a| Arc::from(*a)).collect();
        search(
            backend,
            words,
            Syntax::Python,
            &scope,
            &arguments,
            Some(EVERYTHING_RESULTS),
        )
        .expect("translated")
        .expect("words")
        .args
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect()
    }

    #[test]
    fn each_word_is_an_extended_regexp_of_the_search() {
        assert_eq!(
            args(Backend::Locate, &["foo", r"bar\Z"], &[], &[]),
            ["-i", "--regex", "--", "foo", "bar$"]
        );
        assert_eq!(
            args(Backend::Locate, &["a.rs"], &["/w/x.y/"], &["-b"]),
            ["-i", "--regex", "-b", "--", "a.rs"],
            "the scope is checked in ned"
        );
        let scoped = search(
            Backend::Locate,
            &["a"],
            Syntax::Ned,
            &[PathBuf::from("/w/x.y/")],
            &[],
            None,
        )
        .expect("translated")
        .expect("words");
        assert!(scoped.filter.admits("/w/x.y/src/a.rs"));
        assert!(
            !scoped.filter.admits("/w/x.yz/a.rs"),
            "a sibling with a longer name"
        );
        assert!(!scoped.filter.admits("/v/a.rs"));
        let none = search(Backend::Locate, &[], Syntax::Ned, &[], &[], None).expect("nothing");
        assert!(none.is_none(), "no word, no search");
    }

    #[test]
    fn locate_keeps_leading_dashes_in_patterns() {
        for switches in [&["-b"][..], &["-b", "--"]] {
            assert_eq!(
                args(Backend::Locate, &["-needle", "-n"], &[], switches),
                ["-i", "--regex", "-b", "--", "-needle", "-n"]
            );
        }
    }

    #[test]
    fn everything_reads_its_own_words_paths_and_regexps() {
        let all = search(Backend::Everything, &["main"], Syntax::Ned, &[], &[], None)
            .expect("translated")
            .expect("words");
        assert_eq!(all.args, [OsString::from("main")]);
        assert_eq!(
            args(
                Backend::Everything,
                &["ext:rs", "src/main", r"^ma\d+$", "*.md"],
                &["C:\\work"],
                &["-sort-date-modified"]
            ),
            [
                "-n",
                "1001",
                "-sort-date-modified",
                "-path",
                "C:\\work",
                "ext:rs",
                "path:src\\main",
                "-r",
                r"^ma\d+$",
                "*.md",
            ]
        );
        let literal = &args(
            Backend::Everything,
            &[
                "a+b",
                "$Recycle",
                r"report\ (1)",
                "{3D644C9B-1}",
                "readme.*",
                r"my\ dir/x",
            ],
            &[],
            &[],
        )[2..];
        assert_eq!(
            literal,
            [
                "a+b",
                "$Recycle",
                "\"report (1)\"",
                "{3D644C9B-1}",
                "readme.*",
                "path:\"my dir\\x\"",
            ]
        );
        assert_eq!(
            &args(Backend::Everything, &["foo.+bar"], &[], &[])[2..],
            ["-r", "foo.+bar"]
        );
    }

    #[test]
    fn spotlight_asks_for_names_and_leaves_paths_and_regexps_to_ned() {
        let words = ["Read\"me", "doc/", r"\.md$"];
        assert_eq!(
            args(Backend::Spotlight, &words, &["/Users/me"], &[]),
            ["-onlyin", "/Users/me", r#"kMDItemFSName == "*Read\"me*"cd"#]
        );
        let found = search(Backend::Spotlight, &words, Syntax::Python, &[], &[], None)
            .expect("translated")
            .expect("words");
        assert!(found.filter.admits("/Users/me/Doc/README.md"));
        assert!(!found.filter.admits("/Users/me/Doc/README.txt"), "the regexp");
        assert!(!found.filter.admits("/Users/me/README.md"), "the path's part");
        assert_eq!(
            args(Backend::Spotlight, &["a/b"], &[], &[]),
            [r#"kMDItemFSName == "*""#],
            "every name when no word names one"
        );
        assert_eq!(
            args(Backend::Spotlight, &[r"foo\ bar", "a+b"], &[], &[]),
            [r#"kMDItemFSName == "*foo bar*"cd && kMDItemFSName == "*a+b*"cd"#],
            "an escaped blank is the name's, `+` itself"
        );
    }

    #[test]
    fn spotlight_keeps_line_breaks_in_a_single_path() {
        use crate::source::process::{next_record, record};

        let search = search(Backend::Spotlight, &["final"], Syntax::Ned, &[], &[], None)
            .unwrap()
            .unwrap();
        let command = ProcessCommand {
            program: "mdfind".into(),
            args: search.args,
            cwd: PathBuf::from("/"),
        };
        let (job, separator) = Backend::Spotlight.job(command, &CancelToken::never());
        assert_eq!(job.args[0], "-0");
        assert_eq!(job.label, r#"mdfind kMDItemFSName == "*final*"cd"#);
        let mut partial = Vec::new();
        let mut first = &b"/tmp/report\n"[..];
        assert!(next_record(&mut first, &mut partial, separator).is_none());
        let mut rest = &b"final.txt\r\0/tmp/other\0"[..];
        let path = next_record(&mut rest, &mut partial, separator).unwrap();
        assert_eq!(record(&path, separator), b"/tmp/report\nfinal.txt\r");
        assert_eq!(rest, b"/tmp/other\0");
    }

    #[test]
    fn ned_regexps_become_posix_extended_ones() {
        let ere = |r: &str| to_ere(r).expect(r);
        assert_eq!(ere(r"/usr/bin/(rg|zoxide)$"), r"/usr/bin/(rg|zoxide)$");
        assert_eq!(ere(r"zo+xide\z"), r"zo+xide$");
        assert_eq!(ere(r"(?:a|b)\d+?\.rs"), r"(a|b)[0-9]+\.rs");
        assert_eq!(ere(r"[\w.]x\s"), r"[[:alnum:]_.]x\s");
        assert_eq!(ere(r"(?i)readme"), "readme");
        assert_eq!(ere(r"[]a]"), "[]a]");
        for bad in [r"foo(?=bar)", r"(a)\1", r"\p{Greek}", r"(?s)."] {
            assert!(to_ere(bad).is_err(), "{bad}");
        }
    }
}
