// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a test stops at its first broken expectation"
)]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use ned_search::locus::{EndColumn, Locus, LocusParser, RuleSet};
use serde_json::Value;

/// A message in the oracle's terms: offsets in characters, `-1` for an end column at the line's end.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Message {
    end: usize,
    rule: Option<String>,
    file: String,
    dir: Option<String>,
    line: Option<i64>,
    col: Option<i64>,
    eline: Option<i64>,
    ecol: Option<i64>,
    kind: i64,
}

struct Doc {
    id: String,
    grep: bool,
    text: String,
}

fn oracle_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/data/oracles/locus")
}

fn docs() -> Vec<Doc> {
    let raw = std::fs::read_to_string(oracle_dir().join("docs.json")).unwrap();
    let docs: Value = serde_json::from_str(&raw).unwrap();
    docs.as_array()
        .unwrap()
        .iter()
        .map(|d| {
            let mut text = d["text"].as_str().unwrap().to_owned();
            // As the oracle's parse-docs.el: a document ends with a line feed.
            if !text.ends_with('\n') {
                text.push('\n');
            }
            Doc {
                id: d["id"].as_str().unwrap().to_owned(),
                grep: d["kind"] == "grep",
                text,
            }
        })
        .collect()
}

fn null_or<T>(v: &Value, f: impl Fn(&Value) -> Option<T>) -> Option<T> {
    if v.is_null() || v.as_str() == Some("null") {
        None
    } else {
        f(v)
    }
}

fn emacs_messages() -> BTreeMap<(String, usize), Message> {
    let raw = std::fs::read_to_string(oracle_dir().join("emacs-msgs.jsonl")).unwrap();
    raw.lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .filter(|m| m.get("dir") != Some(&Value::Bool(true)))
        .map(|m| {
            let key = (
                m["doc"].as_str().unwrap().to_owned(),
                m["start"].as_u64().unwrap() as usize,
            );
            let msg = Message {
                end: m["end"].as_u64().unwrap() as usize,
                rule: null_or(&m["rule"], |v| v.as_str().map(str::to_owned)),
                file: m["file"].as_str().unwrap().to_owned(),
                dir: null_or(&m["dir"], |v| v.as_str().map(str::to_owned)),
                line: null_or(&m["line"], Value::as_i64),
                col: null_or(&m["col"], Value::as_i64),
                eline: null_or(&m["eline"], Value::as_i64),
                ecol: null_or(&m["ecol"], Value::as_i64),
                kind: m["type"].as_i64().unwrap(),
            };
            (key, msg)
        })
        .collect()
}

fn to_message(rules: &RuleSet, text: &str, l: &Locus, grep: bool) -> (usize, Message) {
    let chars = |b: usize| text[..b].chars().count();
    let rule = rules.get(l.rule).map(|r| r.name().to_owned());
    let message = Message {
        end: chars(l.span.end),
        // Emacs' grep rules have no names.
        rule: if grep { None } else { rule },
        file: l.file.as_deref().unwrap_or("*unknown*").to_owned(),
        dir: l.dir.as_deref().map(str::to_owned),
        line: l.line.map(i64::from),
        col: l.col.map(i64::from),
        eline: l.end_line.map(i64::from),
        ecol: l.end_col.map(|c| match c {
            EndColumn::At(c) => i64::from(c),
            EndColumn::LineEnd => -1,
        }),
        kind: i64::from(l.severity.level()),
    };
    (chars(l.span.start), message)
}

fn rules_for(doc: &Doc, emacs_only: bool) -> Arc<RuleSet> {
    match (doc.grep, emacs_only) {
        (true, _) => RuleSet::grep(),
        (false, true) => RuleSet::emacs(),
        (false, false) => RuleSet::builtin(),
    }
}

fn parse_chunked(rules: Arc<RuleSet>, text: &str, size: usize) -> Vec<Locus> {
    let mut parser = LocusParser::new(rules);
    let mut out = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let mut cut = size.min(rest.len());
        while !rest.is_char_boundary(cut) {
            cut += 1;
        }
        out.extend(parser.feed(&rest[..cut]).loci);
        rest = &rest[cut..];
    }
    out.extend(parser.finish().loci);
    out
}

/// Skip only the nested messages from Emacs' second parse of makepp output.
fn expected_messages() -> BTreeMap<(String, usize), Message> {
    let mut emacs = emacs_messages();
    assert_eq!(emacs.len(), 252);
    for (id, start) in [("t126-makepp", 43), ("t128-nil", 34)] {
        let nested = emacs.remove(&(id.to_owned(), start)).unwrap();
        assert_eq!(nested.rule, None);
        assert_eq!(nested.file, "/foo/bar.h");
    }
    emacs
}

#[test]
fn emacs_rules_give_emacs_messages() {
    let emacs = expected_messages();
    let mut ours = BTreeMap::new();
    for doc in docs() {
        let rules = rules_for(&doc, true);
        for l in LocusParser::parse(Arc::clone(&rules), &doc.text).loci {
            let (start, m) = to_message(&rules, &doc.text, &l, doc.grep);
            ours.insert((doc.id.clone(), start), m);
        }
    }
    for (key, want) in &emacs {
        assert_eq!(ours.get(key), Some(want), "{key:?}");
    }
    assert_eq!(ours.len(), emacs.len());
}

#[test]
fn any_chunking_gives_the_whole_parse() {
    for doc in docs() {
        let rules = rules_for(&doc, false);
        let whole = LocusParser::parse(Arc::clone(&rules), &doc.text).loci;
        for size in [1, 2, 3, 7, 16, 61, 256, 4096] {
            let chunked = parse_chunked(Arc::clone(&rules), &doc.text, size);
            assert_eq!(chunked, whole, "{} in chunks of {size}", doc.id);
        }
    }
}

#[test]
fn ned_rules_only_add_messages() {
    let emacs = expected_messages();
    let melpa = ["rustc-colon", "rustc-backtrace", "rustc-refs", "go-test"];
    let mut ours = BTreeMap::new();
    for doc in docs().iter().filter(|d| !d.grep) {
        let rules = rules_for(doc, false);
        for l in LocusParser::parse(Arc::clone(&rules), &doc.text).loci {
            let (start, m) = to_message(&rules, &doc.text, &l, false);
            ours.insert((doc.id.clone(), start), m);
        }
    }
    for (key, want) in &emacs {
        if want.rule.is_some() {
            assert_eq!(ours.get(key), Some(want), "{key:?}");
        }
    }
    let added: Vec<_> = ours.iter().filter(|(key, _)| !emacs.contains_key(*key)).collect();
    for ((id, start), m) in &added {
        let rule = m.rule.as_deref().unwrap_or_default();
        assert!(melpa.contains(&rule), "{id} at {start}: {m:?}");
    }
    assert!(!added.is_empty());
}
