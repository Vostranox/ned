// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Generate the Unicode tables used by word motion, regular expressions and initialism matching
//! from the checked-in Emacs dumps.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;

use anyhow::{Context, Result, bail};

use crate::args::Args;
use crate::repo::Repo;
use crate::report::{self, Status};
use crate::tree;

const UNICODE_RS: &str = "crates/ned-lang/src/syntax/unicode.rs";

const STANDARD_RS: &str = "crates/ned-search/src/regex/standard.rs";

const NONWORD_RS: &str = "crates/ned-match/src/matchers/nonword.rs";

/// An inclusive range with its syntax descriptor or script name.
type Run = (u32, u32, String);

pub fn run(repo: &Repo, mut args: Args) -> Result<Status> {
    let write = args.flag("write");
    args.finish()?;
    let syntax = read_runs(repo, "unicode-syntax.json")?;
    let scripts = read_runs(repo, "unicode-script.json")?;
    let tables = [
        (UNICODE_RS, unicode_rs(&syntax, &scripts)?),
        (STANDARD_RS, standard_rs(&syntax)),
        (NONWORD_RS, nonword_rs(&syntax)),
    ];

    let mut problems = Vec::new();
    for (name, generated) in tables {
        let path = repo.path(name);
        if tree::read_optional(&path)?.as_deref() == Some(generated.as_bytes()) {
            continue;
        }
        if write {
            fs::write(path, generated).with_context(|| format!("cannot write {name}"))?;
            println!("unicode-tables: wrote {name}");
        } else {
            problems.push(format!(
                "{name} is stale or missing. Run `cargo xtask unicode-tables --write`"
            ));
        }
    }
    Ok(report::problems("unicode-tables", &problems))
}

fn read_runs(repo: &Repo, name: &str) -> Result<Vec<Run>> {
    let path = repo.path("tests/vectors/lang/data").join(name);
    let text = fs::read_to_string(&path).with_context(|| format!("cannot read {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("cannot parse {}", path.display()))
}

fn unicode_rs(runs: &[Run], scripts: &[Run]) -> Result<String> {
    let mut out = String::from(UNICODE_HEADER);
    out.push_str(SYNTAX_RUNS_DOC);
    let _ = writeln!(
        out,
        "pub(super) static SYNTAX_RUNS: [(u32, u32, Entry); {}] = [",
        runs.len()
    );
    for (first, last, descriptor) in runs {
        let _ = writeln!(out, "    (0x{first:04x}, 0x{last:04x}, {}),", entry(descriptor)?);
    }
    out.push_str("];\n\n");
    out.push_str(SCRIPT_RUNS_DOC);
    let _ = writeln!(
        out,
        "pub(super) static SCRIPT_RUNS: [(u32, u32, u8); {}] = [",
        scripts.len()
    );
    // rustfmt aligns the comments after the items of a list one column after the longest item.
    let mut ids = BTreeMap::new();
    let mut items = Vec::with_capacity(scripts.len());
    for (first, last, script) in scripts {
        let next = ids.len();
        let id = ids.entry(script.as_str()).or_insert(next);
        items.push(format!("    (0x{first:04x}, 0x{last:04x}, {id}),"));
    }
    let width = items.iter().map(String::len).max().unwrap_or_default();
    for (item, (_, _, script)) in items.iter().zip(scripts) {
        let _ = writeln!(out, "{item:width$} // {script}");
    }
    out.push_str("];\n\n/// The script of characters outside [`SCRIPT_RUNS`] (Emacs: `nil`).\n");
    let nil = ids
        .get("nil")
        .context("unicode-script.json lacks the nil script")?;
    let _ = writeln!(out, "pub(super) const NO_SCRIPT: u8 = {nil};");
    Ok(out)
}

/// A paired delimiter's class is its first character.
fn standard_rs(runs: &[Run]) -> String {
    let mut out = String::from(STANDARD_HEADER);
    for (name, class, what) in STANDARD_CLASSES {
        let ours: Vec<(u32, u32)> = runs
            .iter()
            .filter(|(_, _, descriptor)| descriptor.starts_with(class))
            .map(|&(first, last, _)| (first, last))
            .collect();
        let _ = writeln!(
            out,
            "\n/// The {what} above ASCII: sorted, disjoint runs `(first, last)`."
        );
        write_ranges(&mut out, "static", name, &ours);
    }
    out
}

fn nonword_rs(runs: &[Run]) -> String {
    let mut gaps = Vec::new();
    let mut next = 0x80;
    for &(first, last, _) in runs
        .iter()
        .filter(|(_, _, descriptor)| descriptor.starts_with('w'))
    {
        if first > next {
            gaps.push((next, first - 1));
        }
        next = next.max(last + 1);
    }
    if next <= 0x10_ffff {
        gaps.push((next, 0x10_ffff));
    }
    let mut out = String::from(NONWORD_HEADER);
    write_ranges(&mut out, "const", "NON_WORD", &gaps);
    out
}

fn write_ranges(out: &mut String, kind: &str, name: &str, ranges: &[(u32, u32)]) {
    let _ = writeln!(
        out,
        "pub(super) {kind} {name}: [(u32, u32); {}] = [",
        ranges.len()
    );
    for (first, last) in ranges {
        let _ = writeln!(out, "    (0x{first:04x}, 0x{last:04x}),");
    }
    out.push_str("];\n");
}

const NONWORD_HEADER: &str = "\
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Non-ASCII characters outside words. These ranges complement the word ranges in the syntax dump
//! `tests/vectors/lang/data/unicode-syntax.json` used to generate `crates/ned-lang/src/syntax/unicode.rs`,
//! so initialisms find the word starts word motion finds. `tests/data/oracles/orderless/nonword.txt` holds
//! the same runs as Emacs printed them.
//! Generated by `cargo xtask unicode-tables --write`.

/// The non-ASCII characters that are no word constituents: sorted, disjoint, inclusive runs
/// `(first, last)`.
";

const STANDARD_CLASSES: [(&str, char, &str); 6] = [
    ("WORD", 'w', "word constituents"),
    ("SYMBOL", '_', "symbol constituents"),
    ("PUNCT", '.', "punctuation characters"),
    ("WHITESPACE", ' ', "whitespace characters"),
    ("OPEN", '(', "opening delimiters"),
    ("CLOSE", ')', "closing delimiters"),
];

const STANDARD_HEADER: &str = "\
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The classes of Emacs's standard syntax table above ASCII, as data: the runs of the dump
//! `crates/ned-lang/src/syntax/unicode.rs` is generated from (`tests/vectors/lang/data/unicode-syntax.json`),
//! so an Emacs regexp's `\\w`, `\\sC` and word and symbol boundaries agree with word motion. Unicode
//! properties approximate them badly: combining marks, emoji and most symbols are words to Emacs.
//! Generated by `cargo xtask unicode-tables --write`.
";

fn entry(descriptor: &str) -> Result<String> {
    let mut chars = descriptor.chars();
    Ok(match (chars.next(), chars.next(), chars.next()) {
        (Some(' '), None, _) => "WHITESPACE".to_owned(),
        (Some('.'), None, _) => "PUNCT".to_owned(),
        (Some('w'), None, _) => "WORD".to_owned(),
        (Some('_'), None, _) => "SYMBOL".to_owned(),
        (Some('('), Some(close), None) => format!("Entry::open('\\u{{{:04x}}}')", u32::from(close)),
        (Some(')'), Some(open), None) => format!("Entry::close('\\u{{{:04x}}}')", u32::from(open)),
        _ => bail!("no constant for the syntax descriptor {descriptor:?}"),
    })
}

const SYNTAX_RUNS_DOC: &str = "\
/// The syntax of every character above ASCII in Emacs's standard table: sorted, contiguous runs
/// `(first, last, entry)` from U+0080 to U+10FFFF.
";

const SCRIPT_RUNS_DOC: &str = "\
/// The script of every character up to U+2FFFF (Emacs `char-script-table`): sorted, contiguous runs
/// `(first, last, script)`. Scripts are numbered in order of first appearance; only their identity
/// matters, since word boundaries compare the scripts of two characters. Characters above the table
/// have no script.
";

const UNICODE_HEADER: &str = "\
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The standard syntax table above ASCII and the script table, as data.
//!
//! Both were dumped from GNU Emacs 32.0.50 in batch mode (`dump-unicode.el` in
//! `tests/vectors/lang/emacs/`): the standard syntax table run-length encoded over U+0080..=U+10FFFF,
//! and `char-script-table` over U+0000..=U+2FFFF. They are behaviour data, kept verbatim because
//! approximating them with Unicode general categories changes word motion on emoji and symbols.
//! Generated by `cargo xtask unicode-tables --write`.

use super::table::{Class, Entry};

const WHITESPACE: Entry = Entry::new(Class::Whitespace);
const PUNCT: Entry = Entry::new(Class::Punct);
const WORD: Entry = Entry::new(Class::Word);
const SYMBOL: Entry = Entry::new(Class::Symbol);

";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_unicode_tables_are_what_the_dumps_generate() {
        let repo = Repo::locate().unwrap();
        assert_eq!(run(&repo, Args::new(Vec::new())).unwrap(), Status::Pass);
    }
}
