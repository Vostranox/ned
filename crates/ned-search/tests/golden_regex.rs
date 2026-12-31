// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a test stops at its first broken expectation"
)]

use std::collections::BTreeSet;
use std::path::PathBuf;

use ned_base::CancelToken;
use ned_search::buffer::Searcher;
use ned_search::regex::casing::ReplaceCasing;
use ned_search::regex::syntax::{self, CaseRule};
use ned_search::regex::template::{Template, TemplateSyntax};
use ned_search::regex::{CaseMode, Context, Matcher, Pattern, Syntax, casing, charfold, python};
use ned_text::Text;
use serde_json::Value;

#[path = "support/replace_oracle.rs"]
mod replace_oracle;

/// The buffer of T1 and T3 (`flavor/isearch_qr.el`).
const BUFFER: &str = "Foo foo FOO fOO foo_bar foobar\n(defun buffer-name ()\n  (let ((buf (current-buffer)))\n    buf))\nmake-string make_string MAKE STRING\nfoo  x  bar | foo\nbar\n";

fn oracle(path: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/data/oracles")
        .join(path)
}

fn read(path: &str) -> String {
    std::fs::read_to_string(oracle(path)).unwrap()
}

fn char_spans(text: &str, spans: &[std::ops::Range<usize>]) -> String {
    let chars = |b: usize| text[..b].chars().count();
    spans
        .iter()
        .map(|r| format!("{}-{}", chars(r.start), chars(r.end)))
        .collect::<Vec<_>>()
        .join(",")
}

#[test]
fn t1_isearch_lax_whitespace_and_smart_case() {
    let text = Text::from(BUFFER);
    let mut checked = 0;
    for line in read("regex/flavor/isearch_qr.txt")
        .lines()
        .filter(|l| l.starts_with("LAX\t"))
    {
        let mut fields = line.splitn(3, '\t').skip(1);
        let (typed, want) = (fields.next().unwrap(), fields.next().unwrap_or(""));
        let searcher = Searcher::new(&Pattern::isearch(typed, true, CaseMode::Smart)).unwrap();
        let mut spans = Vec::new();
        searcher
            .for_each(&text, 0..text.len() + 1, &CancelToken::never(), |m| spans.push(m))
            .unwrap();
        assert_eq!(char_spans(BUFFER, &spans), want, "isearch {typed:?}");
        checked += 1;
    }
    assert_eq!(checked, 9);
}

#[test]
fn t2_emacs_regexps_match_as_in_emacs() {
    let cases: Value = serde_json::from_str(&read("regex/flavor/emacs_cases.json")).unwrap();
    let pats: Vec<&str> = cases["pats"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p.as_str().unwrap())
        .collect();
    let hays: Vec<&str> = cases["hays"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h.as_str().unwrap())
        .collect();
    let mut same = 0;
    let mut differences = Vec::new();
    for line in read("regex/flavor/emacs_spans.txt").lines() {
        let mut fields = line.splitn(3, '\t');
        let pi: usize = fields.next().unwrap().parse().unwrap();
        let hi: usize = fields.next().unwrap().parse().unwrap();
        let want = fields.next().unwrap_or("");
        let (pat, hay) = (pats[pi], hays[hi]);
        let got = match Pattern::compile(pat, Syntax::Emacs, CaseMode::Exact, Context::Buffer)
            .and_then(|p| p.matcher())
        {
            Err(e) => format!("ERR {e}"),
            Ok(m) => char_spans(hay, &m.find_all(hay.as_bytes()).unwrap()),
        };
        if got == want || (got.starts_with("ERR") && want.starts_with("ERR")) {
            same += 1;
        } else {
            differences.push(format!("{pat:?} on haystack {hi}: emacs [{want}] ned [{got}]"));
        }
    }
    assert_eq!(same, 224, "{differences:#?}");
}

/// The Emacs oracle enables `case-fold-search`, `case-replace` and `search-upper-case`.
fn query_replace(from: &str, to: &str, regexp: bool) -> String {
    let rule = if regexp {
        CaseRule::EmacsRegexp
    } else {
        CaseRule::Literal
    };
    let fold = !syntax::has_uppercase(from, rule);
    let case = if fold { CaseMode::Fold } else { CaseMode::Exact };
    let pattern = if regexp {
        Pattern::compile(from, Syntax::Emacs, case, Context::Buffer).unwrap()
    } else {
        Pattern::literal(from, case)
    };
    let Matcher::Rust(re) = pattern.matcher().unwrap() else {
        panic!("a Rust pattern")
    };
    let names: Vec<Option<&str>> = re.capture_names().collect();
    let template = regexp.then(|| Template::parse(to, TemplateSyntax::Emacs, &names[..]).unwrap());
    let casing = ReplaceCasing {
        case_replace: true,
        search_folded: fold,
    };
    let mut out = String::new();
    let mut last = 0;
    for (count, caps) in re.captures_iter(BUFFER.as_bytes()).enumerate() {
        let whole = caps.get(0).unwrap();
        out.push_str(&BUFFER[last..whole.start()]);
        let mut replacement = String::new();
        match &template {
            Some(t) => t.expand(
                |i| caps.get(i).map(|m| &BUFFER[m.range()]),
                count,
                &mut replacement,
            ),
            None => replacement.push_str(to),
        }
        out.push_str(&casing::apply(
            casing.action(&BUFFER[whole.range()]),
            &replacement,
        ));
        last = whole.end();
    }
    out.push_str(&BUFFER[last..]);
    out
}

#[test]
fn t3_query_replace_casing() {
    replace_oracle::check(&read("regex/flavor/isearch_qr.txt"), query_replace);
}

fn python_captures<'t>(
    re: &fancy_regex::Regex,
    nonempty: Option<&fancy_regex::Regex>,
    text: &'t str,
    span: &std::ops::Range<usize>,
) -> fancy_regex::Captures<'t, str> {
    let matcher = if span.is_empty() {
        re
    } else {
        nonempty.unwrap_or(re)
    };
    let captures = matcher.captures_from_pos(text, span.start).unwrap().unwrap();
    assert_eq!(captures.get(0).unwrap().range(), *span);
    captures
}

#[test]
fn lazy_python_groups_use_the_nonempty_match_at_the_same_offset() {
    let re = fancy_regex::Regex::new("(a*?)").unwrap();
    let nonempty = fancy_regex::RegexBuilder::new("(a*?)")
        .find_not_empty(true)
        .build()
        .unwrap();
    let spans = python::finditer(&re, Some(&nonempty), "a", &CancelToken::never()).unwrap();
    let groups: Vec<_> = spans
        .iter()
        .map(|span| {
            python_captures(&re, Some(&nonempty), "a", span)
                .get(1)
                .unwrap()
                .range()
        })
        .collect();
    assert_eq!(groups, [0..0, 0..1, 1..1]);
}

#[test]
fn t4_python_patterns_and_templates() {
    let cases: Value = serde_json::from_str(&read("regex/flavor/py_cases.json")).unwrap();
    let texts: Vec<&str> = cases["texts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t.as_str().unwrap())
        .collect();
    let templates: Vec<&str> = cases["templates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t.as_str().unwrap())
        .collect();
    let (mut same, mut expansions) = (0, 0);
    let mut differences = Vec::new();
    for case in cases["cases"].as_array().unwrap() {
        let full = case["full"].as_str().unwrap();
        let text = texts[case["text"].as_u64().unwrap() as usize];
        let compiled =
            Pattern::compile(full, Syntax::Python, CaseMode::Exact, Context::Buffer).and_then(|p| {
                let re = fancy_regex::RegexBuilder::new(p.as_str())
                    .build()
                    .map_err(|e| ned_search::regex::RegexError::Syntax(e.to_string()))?;
                let nonempty = fancy_regex::RegexBuilder::new(p.as_str())
                    .find_not_empty(true)
                    .build()
                    .ok();
                Ok((re, nonempty))
            });
        let (re, nonempty) = match (compiled, case.get("error")) {
            (Err(_), Some(_)) => {
                same += 1;
                continue;
            }
            (Ok(c), None) => c,
            (got, _) => {
                differences.push(format!("{full:?}: compile {:?}", got.err()));
                continue;
            }
        };
        let spans = python::finditer(&re, nonempty.as_ref(), text, &CancelToken::never()).unwrap();
        let want: Vec<(u64, u64)> = case["spans"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| (s[0].as_u64().unwrap(), s[1].as_u64().unwrap()))
            .collect();
        let got: Vec<(u64, u64)> = spans.iter().map(|r| (r.start as u64, r.end as u64)).collect();
        let captures: Vec<fancy_regex::Captures<'_, str>> = spans
            .iter()
            .map(|r| python_captures(&re, nonempty.as_ref(), text, r))
            .collect();
        let groups_same = case["groups"]
            .as_array()
            .unwrap()
            .iter()
            .zip(&captures)
            .all(|(g, caps)| {
                g.as_array().unwrap().iter().enumerate().all(|(k, span)| {
                    match (span.as_array(), caps.get(k + 1)) {
                        (None, None) => true,
                        (Some(s), Some(m)) => {
                            (s[0].as_u64(), s[1].as_u64()) == (Some(m.start() as u64), Some(m.end() as u64))
                        }
                        _ => false,
                    }
                })
            });
        if got == want && groups_same {
            same += 1;
        } else {
            differences.push(format!(
                "{full:?} on text {}: python {want:?} ned {got:?}",
                case["text"]
            ));
        }
        let names: Vec<Option<&str>> = re.capture_names().collect();
        for t in &templates {
            let want = &case["expand"][*t];
            // Python parses a template at its first expansion: without matches it is never checked.
            let parsed = if captures.is_empty() {
                Template::parse("", TemplateSyntax::Python, &names[..])
            } else {
                Template::parse(t, TemplateSyntax::Python, &names[..])
            };
            let got: Result<Vec<String>, _> = parsed.map(|template| {
                captures
                    .iter()
                    .map(|caps| {
                        let mut out = String::new();
                        template.expand(|i| caps.get(i).map(|m| m.as_str()), 0, &mut out);
                        out
                    })
                    .collect()
            });
            let ok = match (want.as_str(), got) {
                (Some(error), Err(_)) => error.starts_with("ERR"),
                (None, Ok(got)) => want
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|v| v.as_str().unwrap())
                    .eq(got.iter().map(String::as_str)),
                _ => false,
            };
            expansions += usize::from(ok);
        }
    }
    // The three differences are fancy-regex's: case-insensitive backreferences across
    // characters of different UTF-8 length, and `(?a)` with `(?i)`.
    println!("T4: {same}/128 cases equal Python's, {expansions}/1280 template expansions");
    assert!(same >= 125, "{same}/128: {differences:#?}");
    assert!(expansions >= 1258, "{expansions}/1280 template expansions");
}

#[test]
fn t5_emacs_components_and_char_fold_over_candidates() {
    let candidates = read("orderless/cands.txt");
    let items: Vec<&str> = candidates.lines().collect();
    let emacs_out = read("orderless/emacs.out");
    let emacs: std::collections::HashMap<&str, usize> = emacs_out
        .lines()
        .filter_map(|l| {
            let mut f = l.split('\t');
            Some((f.next()?, f.next()?.parse().ok()?))
        })
        .collect();
    // Without orderless dispatchers an invalid regexp matches only as a literal.
    let components = [
        "foo",
        "Foo",
        "a.b",
        "a+b",
        "x.y",
        "lib.*py",
        "[0-9]+",
        "b{2}",
        "a|b",
        r"\(foo\)",
        "(foo",
        "foo)",
        "[abc",
        r"\bfoo",
        r"\<lib",
        "_case",
        "window.*point",
        "el:1[0-9]+:",
        r"\w+_",
        r"a\\b",
        r"tab\twith",
        "[:upper:]",
        "fo+",
        r"o\{2\}",
        r"\'",
        "k",
        "K",
        "café",
        "CAFÉ",
        "straße",
    ];
    for query in components {
        let fold = !syntax::has_uppercase(query, CaseRule::EmacsRegexp);
        let case = if fold { CaseMode::Fold } else { CaseMode::Exact };
        let literal = Pattern::literal(query, case).matcher().unwrap();
        let regexp = Pattern::compile(query, Syntax::Emacs, case, Context::Picker)
            .and_then(|p| p.matcher())
            .ok();
        let count = items
            .iter()
            .filter(|item| {
                literal.is_match(item.as_bytes()).unwrap()
                    || regexp
                        .as_ref()
                        .is_some_and(|r| r.is_match(item.as_bytes()).unwrap_or(false))
            })
            .count();
        assert_eq!(count, emacs[query], "{query:?}");
    }
    let fold = Pattern::compile(
        &charfold::to_regex("cafe", false),
        Syntax::Ned,
        CaseMode::Fold,
        Context::Picker,
    )
    .unwrap()
    .matcher()
    .unwrap();
    let folded = items
        .iter()
        .filter(|item| fold.is_match(item.as_bytes()).unwrap())
        .count();
    assert_eq!(folded, emacs["%cafe"]);
}

#[test]
fn the_char_fold_table_is_emacs_dump() {
    let compiled =
        std::fs::read_to_string(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/regex/charfold.txt"))
            .unwrap();
    assert!(
        compiled == read("regex/charfold/table.txt"),
        "src/regex/charfold.txt differs from the oracle's table.txt"
    );
    let lines: BTreeSet<&str> = compiled.lines().map(|l| &l[..1]).collect();
    assert_eq!(lines, BTreeSet::from(["M", "T"]));
}
