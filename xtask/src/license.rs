// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Check licences and assemble notices. Source comments, the third-party records
//! and `docs/legal/CREDITS.md` must agree on the projects whose code ned uses.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use anyhow::{Context, Result, bail};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use regex::Regex;
use toml::{Table, Value};

use crate::args::Args;
use crate::cargo::{self, Graph};
use crate::date;
use crate::dist::notices::{self, Bundled};
use crate::repo::Repo;
use crate::report::{self, Status};
use crate::tree;

/// A dependency's SPDX expression must be satisfiable using these licences.
const ALLOWED: &[&str] = &[
    "MIT",
    "MIT-0",
    "Apache-2.0",
    "BSD-2-Clause",
    "BSD-3-Clause",
    "ISC",
    "Zlib",
    "MPL-2.0",
    "Unicode-3.0",
    "Unicode-DFS-2016",
    "CC0-1.0",
    "Unlicense",
    "0BSD",
    "BSL-1.0",
    "CDLA-Permissive-2.0",
    "NCSA",
    "LGPL-2.1-or-later",
    "LGPL-3.0-or-later",
    "GPL-3.0-only",
    "GPL-3.0-or-later",
];

pub const HOLDER: &str = "Vostranox";

const NED_HEADER: &str = include_str!("../templates/header-ned.txt");

pub fn ned_header(marker: &str) -> String {
    NED_HEADER
        .replace("{year}", &date::today()[..4])
        .replace("//", marker)
}

/// Files incorporating third-party code combine licences with `AND`.
const FILE_LICENSES: &[&str] = &[
    "GPL-3.0-or-later",
    "Apache-2.0",
    "MIT",
    "MIT-0",
    "MPL-2.0",
    "BSD-3-Clause",
];

const BANNED: &[&str] = &["nucleo", "flume", "git2", "cosmic-text", "glyphon", "fontdb"];

const OPTIONAL_ONLY: &[&str] = &["alacritty_terminal"];

const HEADER_ROOTS: &[&str] = &[
    "crates", "xtask", "runtime", "tests", "examples", ".github", ".cargo",
];

const HEADER_FILES: &[&str] = &[
    "Cargo.toml",
    ".clippy.toml",
    ".rustfmt.toml",
    ".gitignore",
    ".gitattributes",
];

/// Generated Lua stubs need no separate header.
const HEADER_EXEMPT: &[&str] = &["runtime/lua/meta/**", "tests/data/**"];

pub const CREDITS: &str = "docs/legal/CREDITS.md";

const NOTICES: &str = "THIRD_PARTY.md";

const TRACKED: &[&str] = &[
    "LICENSE",
    "docs/legal/LICENSES/**",
    "docs/legal/THIRD_PARTY.d/**",
    "xtask/dist/licenses/**",
    CREDITS,
    "**/LICENSE*",
    "**/COPYING*",
    "**/OFL-*.txt",
    "**/PROVENANCE.toml",
    "vendor/**/patches/**",
];

const OLD_HOLDER: &str = "The ned contributors";

/// Root Markdown files may quote the old holder.
const HISTORY: &[&str] = &["*.md"];

/// Exclude possessives such as `the user's example` from project names.
const NOT_PROJECTS: &[&str] = &["user", "author"];

#[expect(clippy::expect_used, reason = "the pattern is a valid literal")]
static NED_COPYRIGHT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"Copyright \(C\) \d{{4}}(-\d{{4}})? {HOLDER}$"))
        .expect("the pattern is a valid literal")
});

#[expect(clippy::expect_used, reason = "the pattern is a valid literal")]
static HERDR_NOTICE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"Copyright \(c\) the herdr contributors \(https://github\.com/herdrdev/herdr\), ",
        r"commit [0-9a-f]{7,40}\.$"
    ))
    .expect("the pattern is a valid literal")
});

/// The change notice Apache-2.0 §4(b) requires.
#[expect(clippy::expect_used, reason = "the pattern is a valid literal")]
static CHANGE_NOTICE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"Modifications Copyright \(C\) \d{{4}}(-\d{{4}})? {HOLDER}: .+\.$"
    ))
    .expect("the pattern is a valid literal")
});

#[expect(clippy::expect_used, reason = "the pattern is a valid literal")]
static LISTED_PATH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"`([A-Za-z0-9_.*-]+(?:/[A-Za-z0-9_.*-]+)+)`").expect("the pattern is a valid literal")
});

/// `after <project>'s` credits a design without claiming that code was copied.
#[expect(clippy::expect_used, reason = "the pattern is a valid literal")]
static PROVENANCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"\b(?i:derived from|ported from|port of|ports|adapted from|copied from)\s+",
        r"(?:(?i:GNU|the)\s+)?",
        r"([A-Za-z][\w.+-]*)(?:'s\b|'(?:[\s,.;:)]|$))",
    ))
    .expect("the pattern is a valid literal")
});

#[expect(clippy::expect_used, reason = "the pattern is a valid literal")]
static POSSESSIVE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:\b(?:GNU|The)\s+)?((?:[A-Z][\w.+-]*\s+)*[A-Za-z][\w.+-]*)'(?:s\b|\s|$)")
        .expect("the pattern is a valid literal")
});

#[expect(clippy::expect_used, reason = "the pattern is a valid literal")]
static OLD_COPYRIGHT: LazyLock<regex::bytes::Regex> = LazyLock::new(|| {
    regex::bytes::Regex::new(&format!(
        r"Copyright \(C\) (?:\d{{4}}(?:-\d{{4}})?|\{{year\}}) {OLD_HOLDER}"
    ))
    .expect("the pattern is a valid literal")
});

#[expect(clippy::expect_used, reason = "the pattern is a valid literal")]
static SPDX_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9.+-]*$").expect("the pattern is a valid literal"));

pub fn run(repo: &Repo, args: Args) -> Result<Status> {
    args.finish()?;
    let out = repo.target_dir().join(NOTICES);
    Ok(report::problems("license", &check(repo, &out)?))
}

pub fn check(repo: &Repo, out: &Path) -> Result<Vec<String>> {
    let (mut problems, untracked) = check_into(repo, out)?;
    problems.extend(untracked);
    Ok(problems)
}

/// [`check`]'s problems, with untracked licence files listed separately.
/// `cargo xtask ci` runs before commit, so it lists those files without failing on them.
pub fn check_apart(repo: &Repo) -> Result<(Vec<String>, Vec<String>)> {
    check_into(repo, &repo.target_dir().join(NOTICES))
}

fn check_into(repo: &Repo, out: &Path) -> Result<(Vec<String>, Vec<String>)> {
    let mut problems = Vec::new();
    let all_files = tree::files(&repo.root)?;
    let mut licences = BTreeMap::new();
    let mut failed = BTreeSet::new();
    let mut sources = BTreeSet::new();
    let mut comments = BTreeMap::new();
    let mut used = BTreeSet::from(["GPL-3.0-or-later".to_owned()]);
    for (path, file) in header_files(&all_files)? {
        let text = fs::read_to_string(file).with_context(|| format!("cannot read {}", file.display()))?;
        match header(path, &text) {
            Ok(expression) => {
                used.extend(expression_ids(&expression).unwrap_or_default());
                licences.insert(path.clone(), expression);
            }
            Err(problem) => {
                problems.push(format!("{path}: {problem}"));
                failed.insert(path.as_str());
            }
        }
        sources.extend(provenance(path, &text).map(|project| (path.clone(), project)));
        comments.insert(path.clone(), comment_paragraphs(path, &text));
    }
    old_holders(&all_files, &failed, &mut problems)?;
    authors(repo, &mut problems)?;
    if !repo.path("LICENSE").is_file() {
        problems.push("LICENSE is missing".to_owned());
    }
    let foreign: BTreeMap<_, _> = licences
        .iter()
        .filter(|(_, expression)| *expression != "GPL-3.0-or-later")
        .collect();
    let known = known_licences(repo)?;
    let sections = third_party(repo, out, &all_files, &foreign, &known, &mut used, &mut problems)?;
    sourced(&sections, &sources, &mut problems);
    named(&sections, &comments, &sources, &licences, &mut problems);
    licensed(&sections, &sources, &licences, &mut problems);
    credits(repo, &sources, &mut problems)?;
    dependencies(repo, &mut used, &mut problems)?;
    vendored(repo, &mut used, &mut problems)?;
    bundled(&notices::bundled(repo)?, &mut used, &mut problems);
    problems.extend(missing_texts(&repo.path("docs/legal/LICENSES"), &used));
    let mut untracked = Vec::new();
    tracked(&repo.root, &all_files, &mut untracked)?;
    Ok((problems, untracked))
}

/// Compiles globs where `*` stays within a path segment.
fn glob_set(globs: &[impl AsRef<str>]) -> Result<GlobSet> {
    let mut set = GlobSetBuilder::new();
    for glob in globs {
        let glob = glob.as_ref();
        let pattern = GlobBuilder::new(glob)
            .literal_separator(true)
            .build()
            .with_context(|| format!("invalid glob `{glob}`"))?;
        set.add(pattern);
    }
    set.build().context("cannot build a glob set")
}

fn header_files(all_files: &BTreeMap<String, PathBuf>) -> Result<Vec<(&String, &PathBuf)>> {
    let exempt = glob_set(HEADER_EXEMPT)?;
    let extensions = ["rs", "lua", "toml", "wgsl", "yml", "yaml", "sh", "py", "scm"];
    Ok(all_files
        .iter()
        .filter(|(path, _)| {
            let top = path.split('/').next().unwrap_or_default();
            let checked_dir = HEADER_ROOTS.contains(&top) && path.contains('/');
            let ext = path.rsplit('.').next().unwrap_or_default();
            (HEADER_FILES.contains(&path.as_str()) || (checked_dir && extensions.contains(&ext)))
                && !exempt.is_match(path)
        })
        .collect())
}

fn comment_marker(path: &str) -> &'static str {
    match path.rsplit('.').next().unwrap_or_default() {
        "rs" | "wgsl" => "//",
        "lua" => "--",
        "scm" => ";",
        _ => "#",
    }
}

fn header(path: &str, text: &str) -> Result<String, String> {
    let marker = comment_marker(path);
    let mut lines = text.lines().skip_while(|l| l.starts_with("#!")).map(str::trim);
    let Some(id) = lines
        .next()
        .and_then(|l| l.strip_prefix(marker))
        .and_then(|l| l.trim().strip_prefix("SPDX-License-Identifier:"))
        .map(|id| id.trim().to_owned())
    else {
        return Err(format!(
            "does not start with `{marker} SPDX-License-Identifier: …`"
        ));
    };
    let Some(ids) = expression_ids(&id).filter(|ids| ids.iter().all(|i| FILE_LICENSES.contains(&i.as_str())))
    else {
        return Err(format!(
            "licence `{id}` is not an SPDX expression over {}",
            FILE_LICENSES.join(", ")
        ));
    };
    let second = lines.next().unwrap_or_default();
    if ids.contains("GPL-3.0-or-later") && !NED_COPYRIGHT.is_match(second) {
        return Err(format!(
            "the line after the SPDX line must read `{marker} Copyright (C) <year> {HOLDER}`"
        ));
    }
    if id == "Apache-2.0" && path.ends_with(".rs") {
        let third = lines.next().unwrap_or_default();
        if !HERDR_NOTICE.is_match(second) || !CHANGE_NOTICE.is_match(third) {
            return Err(format!(
                "an Apache-2.0 file needs the herdr notice and a change notice naming {HOLDER}"
            ));
        }
    }
    Ok(id)
}

/// Only comments count. A string can quote a provenance claim.
fn provenance<'a>(path: &str, text: &'a str) -> impl Iterator<Item = String> + 'a {
    let marker = comment_marker(path);
    text.lines()
        .filter(move |line| line.trim_start().starts_with(marker))
        .flat_map(|line| PROVENANCE.captures_iter(line).map(|c| c[1].to_owned()))
        .filter(|project| {
            let lower = project.to_lowercase();
            !lower.starts_with("ned") && !NOT_PROJECTS.contains(&lower.as_str())
        })
}

/// Pad words with spaces so substring searches match whole words only.
fn words(text: &str) -> String {
    let mut words = String::from(" ");
    for word in text.split(|c: char| !(c.is_alphanumeric() || "_.+-".contains(c))) {
        let word = word.trim_matches('.');
        if !word.is_empty() {
            words.push_str(&word.to_lowercase());
            words.push(' ');
        }
    }
    words
}

/// End the paragraph at ned's copyright so the SPDX line cannot qualify a later source mention.
fn comment_paragraphs(path: &str, text: &str) -> Vec<String> {
    let marker = comment_marker(path);
    let mut paragraphs = Vec::new();
    let mut paragraph = String::new();
    for line in text.lines() {
        let comment = line.trim().strip_prefix(marker).unwrap_or_default();
        let words = words(comment);
        if words.trim().is_empty() || NED_COPYRIGHT.is_match(comment) {
            paragraphs.push(std::mem::take(&mut paragraph));
        } else {
            paragraph.push_str(&words);
        }
    }
    paragraphs.push(paragraph);
    paragraphs.retain(|paragraph| !paragraph.is_empty());
    paragraphs
}

fn old_holders(
    all_files: &BTreeMap<String, PathBuf>,
    failed: &BTreeSet<&str>,
    problems: &mut Vec<String>,
) -> Result<()> {
    let history = glob_set(HISTORY)?;
    for (path, file) in all_files {
        let regular = file.symlink_metadata().is_ok_and(|m| m.is_file());
        if !regular || history.is_match(path) || failed.contains(path.as_str()) {
            continue;
        }
        let bytes = fs::read(file).with_context(|| format!("cannot read {}", file.display()))?;
        if OLD_COPYRIGHT.is_match(&bytes) {
            problems.push(format!(
                "{path}: names the old holder; the copyright line reads `Copyright (C) <year> {HOLDER}`"
            ));
        }
    }
    Ok(())
}

fn authors(repo: &Repo, problems: &mut Vec<String>) -> Result<()> {
    let manifest: Table = fs::read_to_string(repo.path("Cargo.toml"))
        .context("cannot read Cargo.toml")?
        .parse()
        .context("Cargo.toml is not TOML")?;
    let authors = manifest
        .get("workspace")
        .and_then(|w| w.get("package"))
        .and_then(|p| p.get("authors"))
        .and_then(Value::as_array);
    let holder_alone = authors.is_some_and(|a| a.len() == 1 && a[0].as_str() == Some(HOLDER));
    if !holder_alone {
        problems.push(format!(
            "Cargo.toml: `[workspace.package] authors` must be [\"{HOLDER}\"]"
        ));
    }
    Ok(())
}

#[derive(Debug)]
struct Section {
    entry: String,
    heading: String,
    licences: Vec<String>,
    listed: GlobSet,
}

fn sections(text: &str) -> Vec<(String, Vec<String>)> {
    let mut sections = vec![(String::new(), Vec::new())];
    for line in text.lines() {
        if let Some(heading) = line.strip_prefix("## ") {
            sections.push((heading.trim().to_owned(), Vec::new()));
        } else if let Some((_, listed)) = sections.last_mut() {
            listed.extend(LISTED_PATH.captures_iter(line).map(|c| c[1].to_owned()));
        }
    }
    sections
}

/// A heading can list several licences separated by `;` for different parts of the source.
fn heading_licences(heading: &str) -> Option<Vec<&str>> {
    let inner = heading.strip_suffix(')')?;
    let at = inner.rfind('(')?;
    Some(inner[at + 1..].split(';').map(str::trim).collect())
}

fn known_licences(repo: &Repo) -> Result<BTreeSet<String>> {
    let mut known: BTreeSet<String> = ALLOWED.iter().map(|id| (*id).to_owned()).collect();
    let dir = repo.path("docs/legal/LICENSES");
    let Ok(entries) = fs::read_dir(&dir) else {
        return Ok(known);
    };
    for entry in entries {
        let path = entry
            .with_context(|| format!("cannot list {}", dir.display()))?
            .path();
        if path.extension().is_some_and(|x| x == "txt")
            && let Some(stem) = path.file_stem()
        {
            known.insert(stem.to_string_lossy().into_owned());
        }
    }
    Ok(known)
}

fn known_ids(expression: &str, known: &BTreeSet<String>) -> Option<BTreeSet<String>> {
    expression_ids(expression).filter(|ids| ids.iter().all(|id| known.contains(id)))
}

fn third_party(
    repo: &Repo,
    out: &Path,
    all_files: &BTreeMap<String, PathBuf>,
    foreign: &BTreeMap<&String, &String>,
    known: &BTreeSet<String>,
    used: &mut BTreeSet<String>,
    problems: &mut Vec<String>,
) -> Result<Vec<Section>> {
    let dir = repo.path("docs/legal/THIRD_PARTY.d");
    if !dir.is_dir() {
        bail!("{} is missing", dir.display());
    }
    let entries: Vec<_> = tree::dir_entries(&dir)?
        .into_iter()
        .filter(|p| p.extension().is_some_and(|x| x == "md"))
        .collect();
    let mut listed = Vec::new();
    let mut found = Vec::new();
    let mut assembled = String::from(
        "# Third-party notices\n\nAssembled by `cargo xtask license` from `docs/legal/THIRD_PARTY.d/`.\n",
    );
    for entry in &entries {
        let name = tree::file_name(entry);
        if name == "README.md" {
            continue;
        }
        let text = fs::read_to_string(entry).with_context(|| format!("cannot read {}", entry.display()))?;
        for (heading, globs) in sections(&text) {
            let licences = heading_licences(&heading).unwrap_or_default();
            for expression in &licences {
                match known_ids(expression, known) {
                    Some(ids) => used.extend(ids),
                    None => problems.push(format!(
                        "docs/legal/THIRD_PARTY.d/{name}: `## {heading}` does not end in an SPDX licence \
                         expression (of licences with a text in docs/legal/LICENSES/ or allowed ones)"
                    )),
                }
            }
            let licences = licences.into_iter().map(str::to_owned).collect();
            for pattern in &globs {
                let set = glob_set(std::slice::from_ref(pattern))?;
                if !all_files.keys().any(|f| set.is_match(f)) {
                    problems.push(format!(
                        "docs/legal/THIRD_PARTY.d/{name} lists `{pattern}`, which matches no file"
                    ));
                }
            }
            listed.extend(globs.iter().cloned());
            found.push(Section {
                entry: name.clone(),
                heading,
                licences,
                listed: glob_set(&globs)?,
            });
        }
        assembled.push_str(&format!(
            "\n<!-- docs/legal/THIRD_PARTY.d/{name} -->\n\n{}\n",
            text.trim_end()
        ));
    }
    let listed = glob_set(&listed)?;
    for (path, id) in foreign {
        if !listed.is_match(path) {
            problems.push(format!("{path} ({id}) is not listed in any THIRD_PARTY.d entry"));
        }
    }
    if let Some(parent) = out.parent() {
        fs::create_dir_all(parent).with_context(|| format!("cannot create {}", parent.display()))?;
    }
    fs::write(out, assembled).with_context(|| format!("cannot write {}", out.display()))?;
    Ok(found)
}

fn names(heading: &str, project: &str) -> bool {
    heading
        .split(|c: char| !(c.is_alphanumeric() || "_.+-".contains(c)))
        .any(|word| word.eq_ignore_ascii_case(project))
}

fn sourced(sections: &[Section], sources: &BTreeSet<(String, String)>, problems: &mut Vec<String>) {
    for (path, project) in sources {
        let covered = sections
            .iter()
            .any(|s| names(&s.heading, project) && s.listed.is_match(path));
        if !covered {
            let on_project = sections
                .iter()
                .filter(|s| names(&s.heading, project))
                .map(|s| format!("docs/legal/THIRD_PARTY.d/{}", s.entry))
                .collect::<BTreeSet<_>>();
            let hint = if on_project.is_empty() {
                format!("no THIRD_PARTY.d section names {project}")
            } else {
                format!(
                    "the sections on {project} ({}) do not list it",
                    on_project.into_iter().collect::<Vec<_>>().join(", ")
                )
            };
            problems.push(format!(
                "{path}: a comment names {project} as its source, but {hint}"
            ));
        }
    }
}

const HEADING_ARTICLES: &[&str] = &["the", "gnu"];

/// Recorded data needs only a source mention even when the file carries the project's licence.
const NO_CODE: &[&str] = &["measured", "recorded"];

/// Prefer the source after `from` in headings such as `Lisp indentation tables recorded from GNU Emacs`.
/// Otherwise use possessives and the leading name. Allow `prescient.el` to match `prescient` too.
fn source_names(heading: &str) -> BTreeSet<String> {
    let name = heading_licences(heading)
        .and_then(|_| heading.rfind('('))
        .map_or(heading, |at| &heading[..at]);
    let words: Vec<&str> = name
        .split(|c: char| c.is_whitespace() || c == ',' || c == '\'')
        .filter(|word| !word.is_empty())
        .collect();
    let first = |words: &[&str]| {
        words
            .iter()
            .find(|word| !HEADING_ARTICLES.contains(&word.to_lowercase().as_str()))
            .map(|word| (*word).to_owned())
    };
    let mut names: BTreeSet<String> = words
        .iter()
        .enumerate()
        .filter(|(_, word)| word.eq_ignore_ascii_case("from"))
        .filter_map(|(at, _)| first(&words[at + 1..]))
        .filter(|word| word.starts_with(char::is_uppercase))
        .map(|word| word.to_lowercase())
        .collect();
    if names.is_empty() {
        names.extend(POSSESSIVE.captures_iter(name).map(|c| c[1].to_lowercase()));
        if let Some(word) = first(&words).map(|word| word.to_lowercase())
            && !names.iter().any(|name| name.starts_with(&word))
        {
            names.insert(word);
        }
    }
    let stems: Vec<String> = names
        .iter()
        .filter_map(|name| name.split_once('.').map(|(stem, _)| stem.to_owned()))
        .collect();
    names.extend(stems);
    names
}

fn carries(expression: &str, section: &Section) -> bool {
    let ids = expression_ids(expression).unwrap_or_default();
    section
        .licences
        .iter()
        .any(|licence| Parser::new(licence, &|id| ids.contains(id)).verdict())
}

/// A listed file must name its source. When it takes code, a passing mention is insufficient.
/// Require a provenance claim or pair the source with its licence or notice path in one paragraph.
fn named(
    sections: &[Section],
    comments: &BTreeMap<String, Vec<String>>,
    sources: &BTreeSet<(String, String)>,
    licences: &BTreeMap<String, String>,
    problems: &mut Vec<String>,
) {
    for section in sections {
        let source = source_names(&section.heading);
        if source.is_empty() {
            continue;
        }
        let source_words: Vec<String> = source.iter().map(|name| words(name)).collect();
        let source = source.into_iter().collect::<Vec<_>>().join(" or ");
        let entry = format!("docs/legal/THIRD_PARTY.d/{}", section.entry);
        let evidence: Vec<String> = section
            .licences
            .iter()
            .flat_map(|licence| expression_ids(licence).unwrap_or_default())
            .chain([entry.clone()])
            .map(|text| words(&text))
            .collect();
        let has = |paragraph: &str, any: &[String]| any.iter().any(|words| paragraph.contains(words));
        let no_code = NO_CODE.iter().any(|word| names(&section.heading, word));
        for (path, paragraphs) in comments.iter().filter(|(path, _)| section.listed.is_match(path)) {
            let naming: Vec<&String> = paragraphs.iter().filter(|p| has(p, &source_words)).collect();
            let takes_code = !no_code && licences.get(path).is_some_and(|header| carries(header, section));
            let stated = || {
                naming.iter().any(|p| has(p, &evidence))
                    || sources
                        .iter()
                        .any(|(file, project)| file == path && names(&section.heading, project))
            };
            let missing = if naming.is_empty() {
                format!("none of its comments names {source}")
            } else if takes_code && !stated() {
                format!(
                    "no comment states {source} as its source (`ported from …`, or the name beside the \
                     licence or `{entry}`)"
                )
            } else {
                continue;
            };
            problems.push(format!(
                "{path}: {entry} lists it under `## {}`, but {missing}",
                section.heading
            ));
        }
    }
}

/// Each matching section requires one of the licences in its heading.
fn licensed(
    sections: &[Section],
    sources: &BTreeSet<(String, String)>,
    licences: &BTreeMap<String, String>,
    problems: &mut Vec<String>,
) {
    for (path, project) in sources {
        let Some(expression) = licences.get(path) else {
            continue;
        };
        let lacking = sections.iter().filter(|s| {
            names(&s.heading, project)
                && s.listed.is_match(path)
                && !s.licences.is_empty()
                && !carries(expression, s)
        });
        for section in lacking {
            problems.push(format!(
                "{path}: its code comes from {project}, but its header's `{expression}` lacks `{}`, \
                 the licence of `## {}` in docs/legal/THIRD_PARTY.d/{}",
                section.licences.join("; "),
                section.heading,
                section.entry
            ));
        }
    }
}

fn credits(repo: &Repo, sources: &BTreeSet<(String, String)>, problems: &mut Vec<String>) -> Result<()> {
    let read = |relative: &str| -> Result<Option<String>> {
        let path = repo.path(relative);
        if !path.is_file() {
            return Ok(None);
        }
        fs::read_to_string(&path)
            .map(Some)
            .with_context(|| format!("cannot read {}", path.display()))
    };
    problems.extend(credit_problems(read(CREDITS)?.as_deref(), sources));
    Ok(())
}

fn credit_problems(text: Option<&str>, sources: &BTreeSet<(String, String)>) -> Vec<String> {
    let Some(text) = text else {
        return vec![format!("{CREDITS} holds the credits; it is missing")];
    };
    let mut problems = Vec::new();
    let lower = text.to_lowercase();
    let projects: BTreeSet<&str> = sources.iter().map(|(_, project)| project.as_str()).collect();
    for project in projects {
        if !lower.contains(&project.to_lowercase()) {
            problems.push(format!(
                "{CREDITS} does not name {project}, whose code ned's files name as their source"
            ));
        }
    }
    problems
}

fn tracked(root: &Path, all_files: &BTreeMap<String, PathBuf>, problems: &mut Vec<String>) -> Result<()> {
    let Some(listing) = tree::git_files(root, &[])? else {
        return Ok(());
    };
    if !listing.not_utf8.is_empty() {
        problems.push(format!(
            "git tracks names that are not UTF-8, which cannot be matched to the tree's files; rename them: {}",
            listing.not_utf8.join(", ")
        ));
    }
    let known: BTreeSet<&str> = listing.paths.iter().map(String::as_str).collect();
    let licensing = glob_set(TRACKED)?;
    let untracked = untracked(all_files.keys().map(String::as_str), &known, &licensing);
    if !untracked.is_empty() {
        problems.push(format!(
            "git does not track these licence, notice or credits files; commit them: {}",
            untracked.join(", ")
        ));
    }
    Ok(())
}

fn untracked<'a>(
    files: impl Iterator<Item = &'a str>,
    known: &BTreeSet<&str>,
    licensing: &GlobSet,
) -> Vec<&'a str> {
    files
        .filter(|path| licensing.is_match(path) && !known.contains(path))
        .collect()
}

fn dependencies(repo: &Repo, used: &mut BTreeSet<String>, problems: &mut Vec<String>) -> Result<()> {
    let metadata = cargo::metadata(&repo.root, Graph::AllFeatures)?;
    for package in metadata.dependencies() {
        if BANNED.contains(&package.name.as_str()) {
            problems.push(format!(
                "{} {} is banned: no ned crate may depend on it",
                package.name, package.version
            ));
        }
        match &package.license {
            Some(expression) if allowed(expression) => {
                used.extend(expression_ids(expression).unwrap_or_default());
            }
            Some(expression) => {
                problems.push(format!(
                    "{} {}: licence `{expression}` is not GPL-3-compatible",
                    package.name, package.version
                ));
            }
            None => problems.push(format!(
                "{} {}: no SPDX licence expression{}",
                package.name,
                package.version,
                package
                    .license_file
                    .as_ref()
                    .map_or_else(String::new, |f| format!(" (licence file {})", f.display()))
            )),
        }
    }
    problems.extend(optional_only(&metadata));
    Ok(())
}

/// Cargo resolves renames, target tables and workspace inheritance to package names.
fn optional_only(metadata: &cargo::Metadata) -> Vec<String> {
    let mut problems = Vec::new();
    for member in metadata.members() {
        for dep in &member.dependencies {
            if OPTIONAL_ONLY.contains(&dep.name.as_str()) && !dep.optional {
                problems.push(format!(
                    "{} depends on {}; it may only be an optional dependency",
                    member.name, dep.name
                ));
            }
        }
    }
    problems
}

/// Each grammar under `vendor/grammars` has its own provenance record.
fn vendored(repo: &Repo, used: &mut BTreeSet<String>, problems: &mut Vec<String>) -> Result<()> {
    for dir in tree::dir_entries(&repo.path("vendor"))? {
        let trees: Vec<_> = if dir.file_name().is_some_and(|n| n == "grammars") {
            let mut trees = Vec::new();
            for path in tree::dir_entries(&dir)? {
                if tree::is_dir(&path)? {
                    trees.push(path);
                }
            }
            trees
        } else if tree::is_dir(&dir)? {
            vec![dir]
        } else {
            continue;
        };
        for tree in trees {
            let shown = repo.display_path(&tree).to_string();
            let record = tree.join("PROVENANCE.toml");
            if !record.is_file() {
                problems.push(format!("{shown} has no PROVENANCE.toml"));
                continue;
            }
            let table: Table = fs::read_to_string(&record)
                .with_context(|| format!("cannot read {}", record.display()))?
                .parse()
                .with_context(|| format!("{shown}/PROVENANCE.toml is not TOML"))?;
            let licence = ["licence", "license"]
                .iter()
                .find_map(|key| table.get(*key)?.as_str());
            match licence.map(without_note).and_then(expression_ids) {
                Some(ids) => used.extend(ids),
                None => problems.push(format!(
                    "{shown}/PROVENANCE.toml names no licence as an SPDX expression"
                )),
            }
        }
    }
    Ok(())
}

fn bundled(bundles: &[(String, Bundled)], used: &mut BTreeSet<String>, problems: &mut Vec<String>) {
    for (name, Bundled { code, licence }) in bundles {
        if allowed(licence) {
            used.extend(expression_ids(licence).unwrap_or_default());
        } else {
            problems.push(format!(
                "{name} bundles {code}: licence `{licence}` is not GPL-3-compatible"
            ));
        }
    }
}

fn missing_texts(licenses: &Path, used: &BTreeSet<String>) -> Vec<String> {
    used.iter()
        .filter(|id| !licenses.join(format!("{id}.txt")).is_file())
        .map(|id| format!("docs/legal/LICENSES/{id}.txt is missing"))
        .collect()
}

/// `MIT (Unicode data: Unicode-3.0)` without its note: `MIT`. An expression that parses whole, such as
/// `MIT OR (Apache-2.0 AND ISC)`, has no note.
fn without_note(licence: &str) -> &str {
    if expression_ids(licence).is_some() {
        return licence;
    }
    match licence.split_once(" (") {
        Some((expression, note)) if note.ends_with(')') => expression,
        _ => licence,
    }
}

fn allowed(expression: &str) -> bool {
    Parser::new(expression, &|id| ALLOWED.contains(&id)).verdict()
}

/// Collect every licence and `WITH` exception for `docs/legal/LICENSES/`, including both sides of `OR`.
fn expression_ids(expression: &str) -> Option<BTreeSet<String>> {
    if !Parser::new(expression, &|id| SPDX_ID.is_match(id)).verdict() {
        return None;
    }
    Some(
        tokenize(expression)
            .into_iter()
            .filter(|t| !is_operator(t))
            .map(|t| t.trim_end_matches('+').to_owned())
            .collect(),
    )
}

fn is_operator(token: &str) -> bool {
    ["(", ")", "OR", "AND", "WITH"]
        .iter()
        .any(|o| token.eq_ignore_ascii_case(o))
}

fn tokenize(expression: &str) -> Vec<String> {
    expression
        .replace('(', " ( ")
        .replace(')', " ) ")
        .replace('/', " OR ")
        .split_whitespace()
        .map(str::to_owned)
        .collect()
}

/// In SPDX expressions, `WITH` binds tighter than `AND`, which binds tighter than `OR`.
struct Parser<'a> {
    tokens: Vec<String>,
    at: usize,
    accept: &'a dyn Fn(&str) -> bool,
}

impl<'a> Parser<'a> {
    fn new(expression: &str, accept: &'a dyn Fn(&str) -> bool) -> Parser<'a> {
        Parser {
            tokens: tokenize(expression),
            at: 0,
            accept,
        }
    }

    fn verdict(mut self) -> bool {
        let verdict = self.or();
        verdict.is_some_and(|ok| ok && self.at == self.tokens.len())
    }

    fn peek(&self) -> Option<&str> {
        self.tokens.get(self.at).map(String::as_str)
    }

    fn eat(&mut self, word: &str) -> bool {
        let found = self.peek().is_some_and(|t| t.eq_ignore_ascii_case(word));
        if found {
            self.at += 1;
        }
        found
    }

    fn or(&mut self) -> Option<bool> {
        let mut ok = self.and()?;
        while self.eat("OR") {
            ok |= self.and()?;
        }
        Some(ok)
    }

    fn and(&mut self) -> Option<bool> {
        let mut ok = self.with()?;
        while self.eat("AND") {
            ok &= self.with()?;
        }
        Some(ok)
    }

    fn with(&mut self) -> Option<bool> {
        let ok = self.atom()?;
        if self.eat("WITH") {
            // An exception only grants more permissions (LLVM-exception, Classpath-exception-2.0, …).
            if is_operator(self.peek()?) {
                return None;
            }
            self.at += 1;
        }
        Some(ok)
    }

    fn atom(&mut self) -> Option<bool> {
        if self.eat("(") {
            let ok = self.or()?;
            return self.eat(")").then_some(ok);
        }
        let id = self.peek()?.to_owned();
        if is_operator(&id) {
            return None;
        }
        self.at += 1;
        Some((self.accept)(id.trim_end_matches('+')))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testdir::TestDir;

    #[test]
    fn a_license_check_cannot_replace_the_notices_being_packed() {
        let dir = TestDir::new("license-dist");
        let mut repo = Repo::locate().unwrap();
        let target = dir.path().join("target");
        let packed = target.join(crate::dist::NOTICES);
        let shared = target.join(NOTICES);
        for (name, out) in [("release", &packed), ("other", &shared)] {
            repo.root = dir.path().join(name);
            dir.write(&repo.path("docs/legal/THIRD_PARTY.d/note.md"), name);
            third_party(
                &repo,
                out,
                &BTreeMap::new(),
                &BTreeMap::new(),
                &BTreeSet::new(),
                &mut BTreeSet::new(),
                &mut Vec::new(),
            )
            .unwrap();
        }
        assert!(fs::read_to_string(packed).unwrap().ends_with("release\n"));
        assert!(fs::read_to_string(shared).unwrap().ends_with("other\n"));
    }

    #[test]
    fn optional_only_packages_are_found_renamed_and_inherited() {
        let dir = TestDir::new("license-optional");
        dir.write(
            &dir.path().join("Cargo.toml"),
            r#"[workspace]
members = ["a"]
resolver = "3"

[workspace.dependencies]
term = { package = "alacritty_terminal", version = "=0.26.0" }
"#,
        );
        dir.write(
            &dir.path().join("a/Cargo.toml"),
            r#"[package]
name = "a"
version = "0.0.0"
edition = "2024"

[dependencies]
alacritty_terminal = { version = "=0.26.0", optional = true }
term.workspace = true

[target.'cfg(unix)'.dependencies]
unix_term = { package = "alacritty_terminal", version = "=0.26.0" }
"#,
        );
        dir.write(&dir.path().join("a/src/lib.rs"), "");
        let metadata = cargo::metadata(dir.path(), Graph::MembersOnly).unwrap();
        assert_eq!(
            optional_only(&metadata),
            [
                "a depends on alacritty_terminal; it may only be an optional dependency",
                "a depends on alacritty_terminal; it may only be an optional dependency",
            ]
        );
    }

    #[test]
    fn an_expression_names_its_licences_and_exceptions() {
        let ids = |e: &str| expression_ids(e).map(|s| s.into_iter().collect::<Vec<_>>());
        assert_eq!(
            ids("Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT"),
            Some(vec!["Apache-2.0".into(), "LLVM-exception".into(), "MIT".into()])
        );
        assert_eq!(
            ids("MIT/Apache-2.0"),
            Some(vec!["Apache-2.0".into(), "MIT".into()])
        );
        assert_eq!(ids("GPL-2.0+"), Some(vec!["GPL-2.0".into()]));
        assert_eq!(ids("fetched, not vendored"), None);
        assert_eq!(ids("MIT AND"), None);
        assert_eq!(ids("MIT WITH OR"), None, "an operator is no exception");
        assert_eq!(ids("MIT WITH ("), None);
        assert_eq!(without_note("MIT (Unicode data: Unicode-3.0)"), "MIT");
        assert_eq!(
            without_note("MIT OR (Apache-2.0 AND ISC)"),
            "MIT OR (Apache-2.0 AND ISC)"
        );
        assert_eq!(
            without_note("Apache-2.0 OR BSD-3-Clause"),
            "Apache-2.0 OR BSD-3-Clause"
        );
        assert_eq!(heading_licences("herdr (Apache-2.0)"), Some(vec!["Apache-2.0"]));
        assert_eq!(
            heading_licences("Zed's look (measured) (GPL-3.0-or-later)"),
            Some(vec!["GPL-3.0-or-later"])
        );
        assert_eq!(
            heading_licences("tree-sitter grammars (MIT; WTFPL)"),
            Some(vec!["MIT", "WTFPL"])
        );
        assert_eq!(heading_licences("Zig packages of libghostty-vt's build"), None);
        assert!(names("Zed's gpui_wgpu shaders (Apache-2.0)", "zed"));
        assert!(names("cmake-ts-mode of GNU Emacs (GPL-3.0-or-later)", "Emacs"));
        assert!(names(
            "rust-mode's compilation rules (MIT OR Apache-2.0)",
            "rust-mode"
        ));
        assert!(!names("Themes, customized (MIT)", "zed"));
        assert!(!names("rust-mode's rules", "rust"));
    }

    fn test_sections(entry: &str) -> Vec<Section> {
        sections(entry)
            .into_iter()
            .map(|(heading, globs)| Section {
                entry: "terminal.md".to_owned(),
                licences: heading_licences(&heading)
                    .unwrap_or_default()
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
                heading,
                listed: glob_set(&globs).unwrap(),
            })
            .collect()
    }

    #[test]
    fn a_derived_file_carries_its_sources_licence() {
        let entry = concat!(
            "## Zed's gpui_wgpu shaders (Apache-2.0)\n\n- `crates/ned-render/src/shaders/*.wgsl`\n\n",
            "## Zed's completion menu (GPL-3.0-or-later)\n\n- `crates/ned-code/src/completion/label.rs`\n\n",
            "## rust-mode's rules (MIT OR Apache-2.0)\n\n- `crates/ned-search/src/locus/builtin.rs`\n",
        );
        let sections = test_sections(entry);
        let sources = BTreeSet::from([
            (
                "crates/ned-render/src/shaders/quad.wgsl".to_owned(),
                "Zed".to_owned(),
            ),
            (
                "crates/ned-render/src/shaders/quad_dual.wgsl".to_owned(),
                "Zed".to_owned(),
            ),
            (
                "crates/ned-code/src/completion/label.rs".to_owned(),
                "Zed".to_owned(),
            ),
            (
                "crates/ned-search/src/locus/builtin.rs".to_owned(),
                "rust-mode".to_owned(),
            ),
        ]);
        let licences = BTreeMap::from([
            (
                "crates/ned-render/src/shaders/quad.wgsl".to_owned(),
                "GPL-3.0-or-later".to_owned(),
            ),
            (
                "crates/ned-render/src/shaders/quad_dual.wgsl".to_owned(),
                "GPL-3.0-or-later AND Apache-2.0 AND MIT".to_owned(),
            ),
            (
                "crates/ned-code/src/completion/label.rs".to_owned(),
                "GPL-3.0-or-later".to_owned(),
            ),
            (
                "crates/ned-search/src/locus/builtin.rs".to_owned(),
                "GPL-3.0-or-later AND MIT AND BSD-3-Clause".to_owned(),
            ),
        ]);
        let mut problems = Vec::new();
        licensed(&sections, &sources, &licences, &mut problems);
        assert_eq!(
            problems,
            [
                "crates/ned-render/src/shaders/quad.wgsl: its code comes from Zed, but its header's \
              `GPL-3.0-or-later` lacks `Apache-2.0`, the licence of `## Zed's gpui_wgpu shaders \
              (Apache-2.0)` in docs/legal/THIRD_PARTY.d/terminal.md"
            ]
        );
    }

    #[test]
    fn bundled_code_needs_its_licence_texts() {
        let bundles = notices::bundled(&Repo::locate().unwrap()).unwrap();
        let (mut used, mut problems) = (BTreeSet::new(), Vec::new());
        bundled(&bundles, &mut used, &mut problems);
        assert!(problems.is_empty(), "{problems:?}");
        let dir = TestDir::new("license-bundled");
        for id in ["BSD-2-Clause", "BSD-3-Clause", "MIT"] {
            dir.write(&dir.path().join(format!("{id}.txt")), "text\n");
        }
        assert_eq!(
            missing_texts(dir.path(), &used),
            ["docs/legal/LICENSES/PCRE2-exception.txt is missing"]
        );
        dir.write(&dir.path().join("PCRE2-exception.txt"), "text\n");
        assert!(missing_texts(dir.path(), &used).is_empty());

        let closed = Bundled {
            code: "X 1.0".to_owned(),
            licence: "SSPL-1.0".to_owned(),
        };
        bundled(&[("x-sys".to_owned(), closed)], &mut used, &mut problems);
        assert_eq!(
            problems,
            ["x-sys bundles X 1.0: licence `SSPL-1.0` is not GPL-3-compatible"]
        );
    }

    #[test]
    fn a_git_work_tree_tracks_its_licence_files() {
        let dir = TestDir::new("license-git");
        dir.git(&["init", "-q"]);
        for path in [
            "LICENSE",
            "docs/legal/LICENSES/MIT.txt",
            "vendor/x/PROVENANCE.toml",
            "src/lib.rs",
        ] {
            dir.write(&dir.path().join(path), "text\n");
        }
        dir.git(&["add", "LICENSE"]);
        let all_files = tree::files(dir.path()).unwrap();
        let mut problems = Vec::new();
        tracked(dir.path(), &all_files, &mut problems).unwrap();
        assert_eq!(
            problems,
            [
                "git does not track these licence, notice or credits files; commit them: \
              docs/legal/LICENSES/MIT.txt, vendor/x/PROVENANCE.toml"
            ]
        );
        let mut none = Vec::new();
        let copy = dir.path().join("src");
        tracked(&copy, &all_files, &mut none).unwrap();
        assert!(none.is_empty(), "no repository at the root, nothing to check");
        fs::create_dir(copy.join(".git")).unwrap();
        tracked(&copy, &all_files, &mut none).unwrap();
        assert!(none.is_empty(), "an empty .git must not pick up the parent index");
    }
}
