// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The vectors use character offsets from the Emacs configuration at ee91d77
//! (`tests/data/oracles/match/`). `overrides.json` records intentional differences.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "the test reads its vectors and parses on its own thread, not the core"
)]

use std::collections::HashMap;
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};

use ned_base::{BufferId, Pos};
use ned_core::buffer::{BufferKind, BufferSpec};
use ned_core::command::CmdError;
use ned_core::editor::Editor;
use ned_core::registry::{OwnerClass, Registrar};
use ned_core::syntax::matching;
use ned_core::syntax::sched::parse_blocking;
use ned_display::RouteEpoch;
use ned_edit::structure::{expression_mark, inside_bounds};
use ned_edit::textobj::{MatchMemo, jump_target, object_bounds, select_one};
use ned_text::{Selection, Text};
use serde_json::Value;

fn vectors_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/vectors/match")
}

fn editor() -> Editor {
    let mut ed = Editor::new(RouteEpoch::new());
    let unit = ed.units.open("textobj");
    ned_core::install(&mut Registrar::new(&mut ed, unit, OwnerClass::Base)).expect("the core registers");
    ned_edit::install(&mut Registrar::new(&mut ed, unit, OwnerClass::Base)).expect("the commands register");
    ed
}

#[test]
fn a_long_pair_reports_the_forward_scan_limit() {
    let mut ed = editor();
    let source = format!("[{}]", "x".repeat(matching::PAIR_SCAN_LIMIT));
    let b =
        ed.create_buffer(BufferSpec::new("long", BufferKind::File).with_text(Text::from(source.as_str())));
    let err = jump_target(&mut ed, b, 1, 0).expect_err("the closer is beyond the scan limit");
    assert!(err.to_string().contains("within 1 MiB"));
    assert_eq!(
        jump_target(&mut ed, b, 1, source.len() - 1).expect("from closer"),
        0
    );
}

fn parsed_buffer(ed: &mut Editor, file: &str, text: &str) -> BufferId {
    let spec = BufferSpec::new(file, BufferKind::File).with_text(Text::from(text));
    let buffer = ed.create_buffer(spec);
    let detected = ned_core::mode::detect::detect(ed, Some(Path::new(file)), &Text::from(text));
    if let Some(mode) = detected {
        ed.buffers.get_mut(buffer).expect("the buffer").major = mode;
    }
    let cache = Path::new(env!("CARGO_TARGET_TMPDIR")).join("ned-grammars");
    parse_blocking(ed, buffer, Some(&cache)).expect("the sample parses");
    buffer
}

#[test]
fn whole_functions_include_their_headers() {
    let mut ed = editor();
    let objects = matching::match_objects(&ed);
    for (file, source) in [
        ("twice.cpp", "template<class T>\nT twice(T x) { return x+x; }"),
        (
            "member.cpp",
            "template<class T>\ntemplate<class U>\nU C<T>::id(U x) { return x; }",
        ),
        (
            "CMakeLists.txt",
            "function(build name)\n  message(name)\nendfunction()",
        ),
        ("helpers.cmake", "macro(show name)\n  message(name)\nendmacro()"),
    ] {
        let buffer = parsed_buffer(&mut ed, file, source);
        let range = object_bounds(&mut ed, buffer, &objects, 'f', true, 1, source.len() - 1)
            .expect("the function object");
        assert_eq!(range, Some(0..source.len()), "{file}");
    }
}

struct Sample {
    file: String,
    buffer: BufferId,
    bytes: Vec<Pos>,
    vectors: Value,
    codes: HashMap<String, String>,
}

impl Sample {
    fn load(ed: &mut Editor, path: &Path) -> Self {
        let source = fs::read_to_string(path).expect("a vector file");
        let vectors: Value = serde_json::from_str(&source).expect("valid JSON");
        let file = vectors["file"].as_str().expect("a file name").to_owned();
        let text = vectors["text"].as_str().expect("a text").to_owned();
        let mut bytes: Vec<Pos> = text.char_indices().map(|(i, _)| i).collect();
        bytes.push(text.len());
        let buffer = parsed_buffer(ed, &file, &text);
        let codes = vectors["codes"]
            .as_object()
            .map(|codes| {
                codes
                    .iter()
                    .map(|(code, message)| {
                        (
                            code.clone(),
                            format!("ERR:{}", message.as_str().unwrap_or_default()),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        Self {
            file,
            buffer,
            bytes,
            vectors,
            codes,
        }
    }

    fn byte(&self, c: u64) -> Pos {
        self.bytes[usize::try_from(c).expect("small")]
    }

    fn char_of(&self, p: Pos) -> u64 {
        self.bytes.partition_point(|b| *b < p) as u64
    }

    fn positions(&self, key: &str) -> Vec<Pos> {
        self.vectors[key]
            .as_array()
            .expect("positions")
            .iter()
            .map(|p| self.byte(p.as_u64().expect("a position")))
            .collect()
    }

    /// Each vector file has its own `codes` table for common errors.
    fn expected(&self, value: &Value) -> Value {
        match value {
            // The oracle records the Emacs wording for an empty expression selection.
            Value::String(message) if message == "ERR:No sexp to select" => {
                Value::String("ERR:No expression to select".to_owned())
            }
            Value::String(code) => self
                .codes
                .get(code)
                .map_or_else(|| value.clone(), |message| Value::String(message.clone())),
            Value::Array(items) => Value::Array(items.iter().map(|v| self.expected(v)).collect()),
            _ => value.clone(),
        }
    }

    fn region(&self, range: &Range<Pos>) -> Value {
        serde_json::json!([self.char_of(range.start), self.char_of(range.end)])
    }
}

fn error(err: &CmdError) -> Value {
    Value::String(format!("ERR:{err}"))
}

#[derive(Clone, Debug)]
enum Override {
    Answer(Value),
    /// Skip only when ned lacks the feature needed to produce an answer.
    Skip,
}

/// An entry covers one index, an inclusive range ending at `through`, or the entire kind.
fn overrides() -> HashMap<(String, String, Option<usize>), Override> {
    let path = vectors_dir().join("overrides.json");
    let source = fs::read_to_string(&path).expect("tests/vectors/match/overrides.json");
    let entries: Vec<Value> = serde_json::from_str(&source).expect("valid overrides");
    let mut overrides = HashMap::new();
    for entry in entries {
        assert!(entry["reason"].is_string(), "an override needs a reason: {entry}");
        let field = |name: &str| entry[name].as_str().expect("a field").to_owned();
        let index = |name: &str| {
            entry
                .get(name)
                .map(|v| usize::try_from(v.as_u64().expect("an index")).expect("small"))
        };
        let what = match entry.get("ned") {
            Some(answer) => Override::Answer(answer.clone()),
            None => {
                assert_eq!(
                    entry["skip"],
                    Value::Bool(true),
                    "an override has `ned` or `skip`: {entry}"
                );
                Override::Skip
            }
        };
        let key = |i| (field("file"), field("kind"), i);
        if let Some(last) = index("through") {
            let first = index("index").expect("the start of the range");
            assert!(first <= last, "bad range: {entry}");
            for i in first..=last {
                overrides.insert(key(Some(i)), what.clone());
            }
        } else {
            overrides.insert(key(index("index")), what);
        }
    }
    overrides
}

#[derive(Default)]
struct Score {
    checked: usize,
    failures: Vec<String>,
}

impl Score {
    fn check(&mut self, sample: &Sample, kind: &str, index: usize, golden: &Value, ours: Value) {
        let found = OVERRIDES.with(|o| {
            o.get(&(sample.file.clone(), kind.to_owned(), Some(index)))
                .or_else(|| o.get(&(sample.file.clone(), kind.to_owned(), None)))
                .cloned()
        });
        let golden = match found {
            Some(Override::Skip) => return,
            Some(Override::Answer(answer)) => answer,
            None => sample.expected(golden),
        };
        self.checked += 1;
        if golden != ours {
            self.failures.push(format!(
                "{} {kind}[{index}]: Emacs {golden}, ned {ours}",
                sample.file
            ));
        }
    }

    fn finish(self, what: &str) {
        for failure in &self.failures {
            println!("DIFF {failure}");
        }
        let shown: Vec<&String> = self.failures.iter().take(40).collect();
        assert!(
            self.failures.is_empty(),
            "{what}: {} of {} vectors differ:\n{}",
            self.failures.len(),
            self.checked,
            shown.iter().map(|s| s.as_str()).collect::<Vec<_>>().join("\n")
        );
        println!("{what}: {} vectors match", self.checked);
    }
}

thread_local! {
    static OVERRIDES: HashMap<(String, String, Option<usize>), Override> = overrides();
}

fn samples(ed: &mut Editor) -> Vec<Sample> {
    let mut paths: Vec<PathBuf> = fs::read_dir(vectors_dir())
        .expect("the vectors directory")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|e| e == "json") && !p.ends_with("overrides.json"))
        .collect();
    paths.sort();
    assert!(
        paths.len() >= 26,
        "the corpus and the extra samples: {}",
        paths.len()
    );
    paths.iter().map(|path| Sample::load(ed, path)).collect()
}

/// The around flag, object and count of a vector key like `i(1`.
fn parse_key(key: &str) -> (bool, char, usize) {
    let mut chars = key.chars();
    let around = chars.next() == Some('a');
    let object = chars.next().expect("an object");
    let count = chars.as_str().parse().expect("a count");
    (around, object, count)
}

#[test]
fn match_objects_at_every_sampled_position() {
    let mut ed = editor();
    let objects = matching::match_objects(&ed);
    let mut score = Score::default();
    for sample in samples(&mut ed) {
        let positions = sample.positions("positions");
        let cases = sample.vectors["objects"].as_object().expect("objects");
        for (key, answers) in cases {
            let (around, object, count) = parse_key(key);
            assert_eq!(
                answers.as_array().expect("answers").len(),
                positions.len(),
                "{} {}",
                sample.file,
                key
            );
            for (i, (pos, golden)) in positions
                .iter()
                .zip(answers.as_array().expect("answers"))
                .enumerate()
            {
                let ours = match object_bounds(&mut ed, sample.buffer, &objects, object, around, count, *pos)
                {
                    Ok(Some(range)) => sample.region(&range),
                    Ok(None) => Value::String("ERR:No matching text object here".into()),
                    Err(err) => error(&err),
                };
                score.check(&sample, key, i, golden, ours);
            }
        }
    }
    score.finish("match objects");
}

#[test]
fn match_jump_mark_inside_and_select_expression() {
    let mut ed = editor();
    let mut score = Score::default();
    for sample in samples(&mut ed) {
        let positions = sample.positions("positions");
        for count in [1, 2] {
            let kind = format!("jump{count}");
            let answers = sample.vectors[&kind].as_array().expect("jumps").clone();
            assert_eq!(answers.len(), positions.len(), "{} {}", sample.file, kind);
            for (i, (pos, golden)) in positions.iter().zip(&answers).enumerate() {
                let ours = match jump_target(&mut ed, sample.buffer, count, *pos) {
                    Ok(to) => serde_json::json!(sample.char_of(to)),
                    Err(err) => error(&err),
                };
                score.check(&sample, &kind, i, golden, ours);
            }
        }
        let inside = sample.vectors["mark_inside"]
            .as_array()
            .expect("mark_inside")
            .clone();
        assert_eq!(inside.len(), positions.len(), "{} {}", sample.file, "mark_inside");
        for (i, (pos, golden)) in positions.iter().zip(&inside).enumerate() {
            let ours = match inside_bounds(&mut ed, sample.buffer, *pos) {
                Some(range) => sample.region(&range),
                None => Value::String("ERR:No enclosing bracket pair or quotes".into()),
            };
            score.check(&sample, "mark_inside", i, golden, ours);
        }
        let expressions = sample.vectors["mark_sexp"].as_array().expect("mark_sexp").clone();
        assert_eq!(
            expressions.len(),
            positions.len(),
            "{} {}",
            sample.file,
            "mark_sexp"
        );
        for (i, (pos, golden)) in positions.iter().zip(&expressions).enumerate() {
            let ours = match expression_mark(&mut ed, sample.buffer, *pos, 1, false) {
                Ok(mark) => serde_json::json!([sample.char_of(*pos), sample.char_of(mark)]),
                Err(err) => error(&err),
            };
            score.check(&sample, "mark_sexp", i, golden, ours);
        }
    }
    score.finish("jumps, insides and expressions");
}

/// The presses of a sequence kind (`twice(`, `around_insidef`): their around flags, and the object.
fn steps(kind: &str) -> (&'static [bool], char) {
    let object = kind.chars().last().expect("an object");
    let presses: &'static [bool] = match &kind[..kind.len() - object.len_utf8()] {
        "twice" => &[false, false],
        "thrice" => &[false, false, false],
        "around_twice" => &[true, true],
        "around_inside" => &[true, false],
        other => panic!("an unknown sequence {other}"),
    };
    (presses, object)
}

#[test]
fn repeated_presses_grow_to_the_enclosing_scope() {
    let mut ed = editor();
    let objects = matching::match_objects(&ed);
    let mut score = Score::default();
    for sample in samples(&mut ed) {
        let positions = sample.positions("sequence_positions");
        let sequences = sample.vectors["sequences"]
            .as_object()
            .expect("sequences")
            .clone();
        let version = ed.buffers.get(sample.buffer).expect("the buffer").version();
        for (kind, answers) in &sequences {
            let (presses, object) = steps(kind);
            assert_eq!(
                answers.as_array().expect("answers").len(),
                positions.len(),
                "{} {}",
                sample.file,
                kind
            );
            for (i, (pos, golden)) in positions
                .iter()
                .zip(answers.as_array().expect("answers"))
                .enumerate()
            {
                let mut sel = Selection::at(*pos);
                let mut active = false;
                let mut memo: Option<MatchMemo> = None;
                let mut ours = Vec::new();
                for &around in presses {
                    match select_one(
                        &mut ed,
                        sample.buffer,
                        &objects,
                        object,
                        around,
                        1,
                        &sel,
                        active,
                        memo.as_ref(),
                    ) {
                        Ok(range) => {
                            ours.push(sample.region(&range));
                            sel = Selection {
                                head: range.start,
                                mark: Some(range.end),
                                goal: None,
                            };
                            active = true;
                            memo = Some(MatchMemo {
                                key: matching::pair_of(object).0,
                                around,
                                version,
                                ranges: vec![range],
                            });
                        }
                        Err(err) => {
                            ours.push(error(&err));
                            break;
                        }
                    }
                }
                score.check(&sample, kind, i, golden, Value::Array(ours));
            }
        }
    }
    score.finish("repeated presses");
}
