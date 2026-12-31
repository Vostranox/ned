// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `perf-ab` subtracts each setup count from its matching work count.
//! Keep corpus generation and grammar setup identical in each pair.

#![allow(clippy::expect_used, reason = "a bench stops at its first broken expectation")]

#[path = "fontify/corpus.rs"]
mod corpus;

use std::hint::black_box;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ned_base::budget::bench_report;
use ned_base::{CancelToken, Version};
use ned_lang::grammar::dynamic::LocalRunner;
use ned_lang::parse::{ChunkCheck, ChunkJob, InjectionSetup, construct_around, construct_at, run_chunk};
use ned_lang::query::QueryFiles;
use ned_lang::syntax::{Overrides, PpssCache, Region, Syntax};
use ned_lang::{
    GrammarConfig, Grammars, Highlighter, LanguageDef, Languages, LoadedLanguages, ParseJob, Parsed, Queries,
    QuerySet, run_parse,
};
use ned_text::{ChangeSet, Text, TxMap};

const HEAVY: usize = 10 * 1024 * 1024;

const VIEWPORT_MARGIN: usize = 8 * 1024;
const EDIT_MARGIN: usize = 2 * 1024;

const VIEWPORT_LINES: u32 = 80;

const TOP_RUNS: usize = 10;
const EDIT_PLACES: usize = 60;

struct Cpp {
    def: Arc<LanguageDef>,
    set: Arc<QuerySet>,
    resolver: Arc<LoadedLanguages>,
}

impl Cpp {
    fn new() -> Self {
        let cache = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("ned-lang-grammars");
        let grammars = Grammars::new(GrammarConfig::new(Some(cache), Arc::new(LocalRunner)));
        let languages = Arc::new(Languages::builtin().expect("built-in languages"));
        let queries = Arc::new(Queries::new(QueryFiles::embedded()));
        let def = languages
            .get(languages.by_name("cpp").expect("C++"))
            .expect("defined");
        let set = queries.prepare(&def, &grammars).expect("C++ prepares");
        let resolver = Arc::new(LoadedLanguages {
            languages,
            grammars,
            queries,
        });
        Self { def, set, resolver }
    }

    fn job(
        &self,
        text: &Text,
        window: Range<usize>,
        context: Vec<Range<usize>>,
        trusted: Range<usize>,
    ) -> ChunkJob {
        ChunkJob {
            language: self.def.id,
            grammar: self.set.grammar().clone(),
            text: text.clone(),
            version: Version(1),
            window,
            context,
            trusted,
            check: ChunkCheck::default(),
            injections: Some(InjectionSetup {
                queries: Arc::clone(&self.set),
                resolver: Arc::clone(&self.resolver) as Arc<dyn ned_lang::InjectionResolver>,
            }),
            overrides: self.def.syntax.syntax.overrides,
            fontify: Arc::clone(&self.def.fontify),
            predicted: Duration::from_secs(60),
            clock: || None,
        }
    }

    fn run(&self, job: ChunkJob) -> Duration {
        let started = Instant::now();
        let out = run_chunk(job, &CancelToken::never()).expect("the chunk parses");
        black_box(&out.parsed);
        started.elapsed()
    }
}

fn line_start(text: &Text, p: usize) -> usize {
    text.line_range(text.line_of(p)).start
}

/// The end of the line holding `p`, its line break included.
fn line_end(text: &Text, p: usize) -> usize {
    let line = text.line_of(p);
    if line + 1 < text.line_count() {
        text.line_range(line + 1).start
    } else {
        text.len()
    }
}

fn top_window(text: &Text) -> Range<usize> {
    let screen = text
        .line_range((VIEWPORT_LINES - 1).min(text.line_count().saturating_sub(1)))
        .end;
    0..line_end(text, (screen + VIEWPORT_MARGIN).min(text.len()))
}

fn median(samples: &mut [Duration]) -> Duration {
    samples.sort_unstable();
    samples[samples.len() / 2]
}

/// `samples` must already be sorted.
fn quantile(samples: &[Duration], q: f64) -> Duration {
    let i = ((samples.len() - 1) as f64 * q).round() as usize;
    samples[i]
}

fn corpora() -> Vec<(&'static str, Text)> {
    vec![
        ("cpp_corpus", Text::from(corpus::cpp_corpus(HEAVY).as_str())),
        ("cpp_unity", Text::from(corpus::cpp_unity(HEAVY).as_str())),
        ("cpp_tables", Text::from(corpus::cpp_tables(HEAVY).as_str())),
    ]
}

fn mid_table(text: &Text, source: &str) -> (Range<usize>, Vec<Range<usize>>) {
    let head = source
        .find("static const std::uint8_t kBytes[] = {")
        .expect("the byte table");
    let close = head + source[head..].find("};").expect("its end");
    let middle = line_start(text, head + (close - head) / 2);
    let window = middle..line_end(text, middle + 2 * VIEWPORT_MARGIN);
    let context = vec![
        line_start(text, head)..line_end(text, head),
        line_start(text, close)..line_end(text, close),
    ];
    (window, context)
}

#[test]
#[ignore = "a bench: cargo xtask bench --report B42"]
fn b42_top_chunk() {
    let cpp = Cpp::new();
    let mut slowest = Duration::ZERO;
    for (name, text) in corpora() {
        let window = top_window(&text);
        let mut samples: Vec<Duration> = (0..TOP_RUNS)
            .map(|_| cpp.run(cpp.job(&text, window.clone(), Vec::new(), 0..window.end - VIEWPORT_MARGIN)))
            .collect();
        let took = median(&mut samples);
        println!(
            "{name}: top chunk of {} bytes: {:.2} ms",
            window.len(),
            took.as_secs_f64() * 1e3
        );
        slowest = slowest.max(took);
        if name == "cpp_tables" {
            let source = text.rope().to_string();
            let (window, context) = mid_table(&text, &source);
            let mut samples: Vec<Duration> = (0..TOP_RUNS)
                .map(|_| cpp.run(cpp.job(&text, window.clone(), context.clone(), window.clone())))
                .collect();
            let took = median(&mut samples);
            println!(
                "cpp_tables: mid-table chunk with context: {:.2} ms",
                took.as_secs_f64() * 1e3
            );
            slowest = slowest.max(took);
        }
    }
    bench_report("B42", "top_chunk", slowest.as_secs_f64() * 1e3, "ms");
}

fn places(text: &Text) -> Vec<usize> {
    let lines = text.line_count().saturating_sub(2).max(1);
    (1..=EDIT_PLACES as u32)
        .map(|i| text.line_range(lines / (EDIT_PLACES as u32 + 1) * i).end)
        .collect()
}

fn typed(text: &Text, at: usize, insert: &str) -> Text {
    let mut b = ChangeSet::builder(text.len());
    b.insert(at, insert);
    let mut out = text.clone();
    b.build().apply(&mut out);
    out
}

#[test]
#[ignore = "a bench: cargo xtask bench --report B44"]
fn b44_edit_chunk() {
    let cpp = Cpp::new();
    let mut samples = Vec::new();
    for (_, text) in corpora() {
        for at in places(&text) {
            let edited = typed(&text, at, "x");
            let window = line_start(&edited, at.saturating_sub(EDIT_MARGIN))
                ..line_end(&edited, (at + EDIT_MARGIN).min(edited.len()));
            let trusted = line_start(&edited, at)..line_end(&edited, at);
            samples.push(cpp.run(cpp.job(&edited, window, Vec::new(), trusted)));
        }
    }
    samples.sort_unstable();
    bench_report(
        "B44",
        "edit_chunk_p50",
        quantile(&samples, 0.5).as_secs_f64() * 1e3,
        "ms",
    );
    bench_report(
        "B44",
        "edit_chunk_p99",
        quantile(&samples, 0.99).as_secs_f64() * 1e3,
        "ms",
    );
}

fn measure_instructions(budget: &str, limit: &str, cpp: &Cpp, jobs: [ChunkJob; 2]) {
    let mut worst = 0;
    for (name, job) in ["cpp_corpus", "cpp_tables"].into_iter().zip(jobs) {
        let counter = match ned_platform::perf_counter::ThreadInstructions::start() {
            Ok(counter) => counter,
            Err(err) => {
                eprintln!("{budget} {limit}: hardware counter unavailable ({err})");
                return;
            }
        };
        cpp.run(job);
        let instructions = counter.read().expect("read the thread's instruction counter");
        println!("{name}: {instructions} instructions");
        worst = worst.max(instructions);
    }
    bench_report(budget, limit, worst as f64 / 1e6, "Minstr");
}

fn flat_text() -> Text {
    Text::from(corpus::cpp_corpus(64 * 1024).as_str())
}

#[test]
#[ignore = "a bench: perf-ab subtracts it from b42_top_chunk_work"]
fn b42_top_chunk_setup() {
    black_box((Cpp::new(), flat_text()));
}

#[test]
#[ignore = "a bench: perf-ab counts its instructions, b42_top_chunk_setup's subtracted"]
fn b42_top_chunk_work() {
    let cpp = Cpp::new();
    let text = flat_text();
    cpp.run(b42_top_chunk_job(&cpp, &text));
}

fn b42_top_chunk_job(cpp: &Cpp, text: &Text) -> ChunkJob {
    let window = top_window(text);
    cpp.job(text, window.clone(), Vec::new(), window)
}

#[test]
#[ignore = "bench: hardware instructions on the calling thread"]
fn b42_top_chunk_instructions() {
    let cpp = Cpp::new();
    let text = flat_text();
    let (tables, source) = table_text();
    let jobs = [
        b42_top_chunk_job(&cpp, &text),
        b42_table_chunk_job(&cpp, &tables, &source),
    ];
    measure_instructions("B42", "top_chunk_instructions", &cpp, jobs);
}

#[test]
#[ignore = "a bench: perf-ab subtracts it from b44_edit_chunk_work"]
fn b44_edit_chunk_setup() {
    black_box((Cpp::new(), flat_text()));
}

#[test]
#[ignore = "a bench: perf-ab counts its instructions, b44_edit_chunk_setup's subtracted"]
fn b44_edit_chunk_work() {
    let cpp = Cpp::new();
    let text = flat_text();
    cpp.run(b44_edit_chunk_job(&cpp, &text));
}

fn b44_edit_chunk_job(cpp: &Cpp, text: &Text) -> ChunkJob {
    let at = text.line_range(text.line_count() / 2).end;
    let edited = typed(text, at, "x");
    let window = line_start(&edited, at - EDIT_MARGIN)..line_end(&edited, at + EDIT_MARGIN);
    let trusted = line_start(&edited, at)..line_end(&edited, at);
    cpp.job(&edited, window, Vec::new(), trusted)
}

#[test]
#[ignore = "bench: hardware instructions on the calling thread"]
fn b44_edit_chunk_instructions() {
    let cpp = Cpp::new();
    let text = flat_text();
    let (tables, source) = table_text();
    let jobs = [
        b44_edit_chunk_job(&cpp, &text),
        b44_table_edit_job(&cpp, &tables, &source),
    ];
    measure_instructions("B44", "edit_chunk_instructions", &cpp, jobs);
}

fn table_text() -> (Text, String) {
    let source = corpus::cpp_tables(1024 * 1024);
    (Text::from(source.as_str()), source)
}

#[test]
#[ignore = "a bench: perf-ab subtracts it from b42_table_chunk_work"]
fn b42_table_chunk_setup() {
    black_box((Cpp::new(), table_text()));
}

#[test]
#[ignore = "a bench: perf-ab counts its instructions, b42_table_chunk_setup's subtracted"]
fn b42_table_chunk_work() {
    let cpp = Cpp::new();
    let (text, source) = table_text();
    cpp.run(b42_table_chunk_job(&cpp, &text, &source));
}

fn b42_table_chunk_job(cpp: &Cpp, text: &Text, source: &str) -> ChunkJob {
    let (window, context) = mid_table(text, source);
    cpp.job(text, window.clone(), context, window)
}

#[test]
#[ignore = "a bench: perf-ab subtracts it from b44_table_edit_work"]
fn b44_table_edit_setup() {
    black_box((Cpp::new(), table_text()));
}

#[test]
#[ignore = "a bench: perf-ab counts its instructions, b44_table_edit_setup's subtracted"]
fn b44_table_edit_work() {
    let cpp = Cpp::new();
    let (text, source) = table_text();
    cpp.run(b44_table_edit_job(&cpp, &text, &source));
}

fn b44_table_edit_job(cpp: &Cpp, text: &Text, source: &str) -> ChunkJob {
    let (middle, context) = mid_table(text, source);
    let at = text.line_range(text.line_of(middle.start)).end;
    let inserted = " 0x00,";
    let edited = typed(text, at, inserted);
    // The insertion shifts the closing line but leaves the table header in place.
    let context: Vec<Range<usize>> = context
        .into_iter()
        .map(|r| {
            if r.start > at {
                r.start + inserted.len()..r.end + inserted.len()
            } else {
                r
            }
        })
        .collect();
    let window = line_start(&edited, at - EDIT_MARGIN)..line_end(&edited, at + EDIT_MARGIN);
    let trusted = line_start(&edited, at)..line_end(&edited, at);
    cpp.job(&edited, window, context, trusted)
}

fn viewports(text: &Text) -> Vec<Range<usize>> {
    let lines = text.line_count().saturating_sub(VIEWPORT_LINES).max(1);
    (0..200u32)
        .map(|i| {
            let top = lines / 200 * i;
            text.line_range(top).start..text.line_range(top + VIEWPORT_LINES - 1).end
        })
        .collect()
}

#[test]
#[ignore = "a bench: cargo xtask bench --report B10"]
fn b10_syntactic_viewport() {
    let cpp = Cpp::new();
    let text = Text::from(corpus::cpp_corpus(HEAVY).as_str());
    let cache = PpssCache::new();
    let overrides = Overrides::new();
    let syntax = Syntax::fontifying(&text, &cpp.def.syntax.syntax, &overrides, Some(&cache));
    let built = syntax
        .build_checkpoints(None, text.len(), None, &[], &CancelToken::never())
        .expect("built");
    assert!(cache.merge(built, &syntax, &ChangeSet::empty(text.len())));
    let mut regions: Vec<Region> = Vec::new();
    let views = viewports(&text);
    let started = Instant::now();
    for view in &views {
        regions.clear();
        let state = syntax.fontify_state(view.start, 4096).expect("a near checkpoint");
        syntax.syntactic_regions(view.clone(), &state, &cpp.def.fontify, &mut regions);
        black_box(&regions);
    }
    let mean = started.elapsed() / u32::try_from(views.len()).expect("few");
    bench_report("B10", "syntactic_viewport", mean.as_secs_f64() * 1e3, "ms");
}

fn correct_run(
    cpp: &Cpp,
    parsed: &Parsed,
    syntax: &Syntax<'_>,
    text: &Text,
    first: u32,
    lines: u32,
) -> usize {
    let fontify = &cpp.def.fontify;
    let root = parsed.tree.root();
    let run = text.line_range(first).start..text.line_range(first + lines - 1).end;
    let start = construct_around(root, run.start, fontify)
        .and_then(|node| syntax.opened(node.start_byte()))
        .unwrap_or_default();
    let mut regions: Vec<Region> = Vec::new();
    let end = syntax.syntactic_regions(run.clone(), &start, fontify, &mut regions);
    let theirs = regions
        .iter()
        .filter(|r| construct_at(root, r.whole.start, fontify).is_some())
        .count();
    let inside = construct_around(root, run.end, fontify).is_some();
    black_box((end.in_construct(), inside));
    theirs
}

#[test]
#[ignore = "a bench: cargo xtask bench --report B43"]
fn b43_correction() {
    let cpp = Cpp::new();
    let text = Text::from(corpus::cpp_corpus(HEAVY).as_str());
    let parsed = whole(&cpp, &text);
    let overrides = Overrides::new();
    let syntax = Syntax::fontifying(&text, &cpp.def.syntax.syntax, &overrides, None);
    let views = viewports(&text);
    let time = |lines: u32| {
        let mut samples: Vec<Duration> = views
            .iter()
            .map(|view| {
                let first = text.line_of(view.start) + 10;
                let started = Instant::now();
                black_box(correct_run(&cpp, &parsed, &syntax, &text, first, lines));
                started.elapsed()
            })
            .collect();
        median(&mut samples)
    };
    // A keystroke affects one line. A frame can contain one run of 60 edited lines.
    let run = time(1);
    let frame = time(VIEWPORT_LINES - 20);
    bench_report("B43", "correction_run", run.as_secs_f64() * 1e6, "us");
    bench_report("B43", "correction_frame", frame.as_secs_f64() * 1e3, "ms");
}

fn whole(cpp: &Cpp, text: &Text) -> Parsed {
    let mut job = ParseJob::new(cpp.def.id, cpp.set.grammar().clone(), text.clone(), Version(1));
    job.injections = Some(InjectionSetup {
        queries: Arc::clone(&cpp.set),
        resolver: Arc::clone(&cpp.resolver) as Arc<dyn ned_lang::InjectionResolver>,
    });
    run_parse(job, &CancelToken::never()).expect("parsed").parsed
}

fn composed_edits(text: &Text, view: &Range<usize>, count: usize) -> TxMap {
    let mut b = ChangeSet::builder(text.len());
    let sample = text.slice(view.clone()).to_cow();
    let offsets: Vec<_> = sample.char_indices().map(|(i, _)| i).collect();
    assert!(offsets.len() >= count, "viewport too short for {count} edits");
    for i in 0..count {
        b.insert(view.start + offsets[i * offsets.len() / count], "x");
    }
    let changes = b.build();
    assert_eq!(changes.edits().len(), count);
    TxMap::new(text, &changes)
}

#[test]
#[ignore = "a bench: cargo xtask bench --report B10"]
fn b10_viewport_highlight_composed() {
    let mut worst: f64 = 0.0;
    each_viewport_corpus(|cpp, name, parsed, views, typed| {
        let mut highlighter = Highlighter::new();
        let mut spans = Vec::new();
        let mut call = |maps: &[TxMap], view: &Range<usize>| {
            let started = Instant::now();
            highlighter.highlight_viewport(parsed, &cpp.set, maps, view.clone(), &mut spans);
            black_box(&spans);
            started.elapsed()
        };
        let (mut single, mut composed) = (Duration::ZERO, [Duration::ZERO; 2]);
        for (view, typed) in views.iter().zip(typed) {
            single += call(&[], view);
            for (sum, (map, shown)) in composed.iter_mut().zip(typed) {
                *sum += call(std::slice::from_ref(map), shown);
            }
        }
        for (count, sum) in [64, 256].into_iter().zip(composed) {
            let ratio = sum.as_secs_f64() / single.as_secs_f64().max(1e-9);
            println!("{name}: {count} edits through one map: {ratio:.3}× the single-tree call");
            worst = worst.max(ratio);
        }
    });
    bench_report("B10", "viewport_highlight_composed_ratio", worst, "x");
}

type Typed = [(TxMap, Range<usize>); 2];

fn each_viewport_corpus(mut run: impl FnMut(&Cpp, &str, &Parsed, &[Range<usize>], &[Typed])) {
    let cpp = Cpp::new();
    for (name, text) in [
        ("cpp_corpus", Text::from(corpus::cpp_corpus(HEAVY).as_str())),
        ("cpp_unity", Text::from(corpus::cpp_unity(HEAVY).as_str())),
    ] {
        let parsed = whole(&cpp, &text);
        let views = viewports(&text);
        let typed: Vec<Typed> = views
            .iter()
            .map(|view| {
                [64, 256].map(|count| {
                    let map = composed_edits(&text, view, count);
                    let shown = map.forward(view.start)..map.forward(view.end);
                    (map, shown)
                })
            })
            .collect();
        run(&cpp, name, &parsed, &views, &typed);
    }
}

#[test]
#[ignore = "a bench: cargo xtask bench --report B43"]
fn b43_viewport_highlight_recorded() {
    let mut recorded = Duration::ZERO;
    let mut frames = 0u32;
    each_viewport_corpus(|cpp, _, parsed, views, typed| {
        let mut spans = Vec::new();
        // Time only replays of the recording made by the first frame.
        let mut decorator = Highlighter::new();
        for (view, typed) in views.iter().zip(typed) {
            decorator.highlight_recorded(parsed, &cpp.set, &[] as &[TxMap], view.clone(), &mut spans);
            for (map, shown) in typed {
                let started = Instant::now();
                decorator.highlight_recorded(
                    parsed,
                    &cpp.set,
                    std::slice::from_ref(map),
                    shown.clone(),
                    &mut spans,
                );
                recorded += started.elapsed();
                frames += 1;
                black_box(&spans);
            }
        }
    });
    bench_report(
        "B43",
        "viewport_highlight_recorded",
        (recorded / frames.max(1)).as_secs_f64() * 1e3,
        "ms",
    );
}

/// `syntax.whole_tree_max_bytes = auto` uses the manifest's `[fontify] tree_bytes_per_byte`.
/// `NED_TREE_SAMPLE=<language>=<file>` measures that language on a real source file repeated to 20 MB.
/// Run each sample in a fresh process to avoid reusing freed memory.
#[test]
#[ignore = "a measure for the manifests, run by hand with --nocapture"]
fn tree_bytes_per_byte() {
    const BYTES: usize = 20 * 1024 * 1024;
    let cache = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("ned-lang-grammars");
    let resolver = Arc::new(LoadedLanguages {
        languages: Arc::new(Languages::builtin().expect("built-in languages")),
        grammars: Grammars::new(GrammarConfig::new(Some(cache), Arc::new(LocalRunner))),
        queries: Arc::new(Queries::new(QueryFiles::embedded())),
    });
    let corpora = match std::env::var("NED_TREE_SAMPLE") {
        Ok(sample) => {
            let (name, file) = sample.split_once('=').expect("NED_TREE_SAMPLE=<language>=<file>");
            let unit = std::fs::read_to_string(file).expect("a UTF-8 sample");
            assert!(!unit.is_empty(), "empty sample: {file}");
            vec![(name.to_owned(), unit.repeat(BYTES.div_ceil(unit.len())))]
        }
        Err(_) => {
            let c_unit = "/* A unit of the corpus. */\nstruct item { int id; const char *name; double v; };\n\
                          static int sum(const struct item *items, int n) {\n    int total = 0;\n    \
                          for (int i = 0; i < n; i++) {\n        if (items[i].v > 0.5) total += items[i].id; // kept\n    \
                          }\n    return total;\n}\n\n";
            let json_unit =
                "  {\"id\": 1, \"name\": \"item\", \"ok\": true, \"tags\": [\"a\", \"b\"], \"v\": 1.5},\n";
            vec![
                ("c".to_owned(), c_unit.repeat(BYTES / c_unit.len())),
                ("cpp".to_owned(), corpus::cpp_corpus(BYTES)),
                (
                    "json".to_owned(),
                    format!("[\n{}  {{}}\n]\n", json_unit.repeat(BYTES / json_unit.len())),
                ),
            ]
        }
    };
    // Keep earlier trees alive so their allocations cannot hide growth in resident memory.
    let mut alive = Vec::new();
    for (name, source) in corpora {
        let text = Text::from(source.as_str());
        let languages = &resolver.languages;
        let def = languages
            .get(languages.by_name(&name).expect("a built-in language"))
            .expect("defined");
        let set = resolver
            .queries
            .prepare(&def, &resolver.grammars)
            .expect("the language prepares");
        let before = ned_platform::mem::resident_bytes();
        let mut job = ParseJob::new(def.id, set.grammar().clone(), text.clone(), Version(1));
        job.injections = Some(InjectionSetup {
            queries: Arc::clone(&set),
            resolver: Arc::clone(&resolver) as Arc<dyn ned_lang::InjectionResolver>,
        });
        let parsed = run_parse(job, &CancelToken::never()).expect("the parse ends");
        let Some((before, after)) = before.zip(ned_platform::mem::resident_bytes()) else {
            eprintln!("TREE {name}: resident memory unavailable");
            continue;
        };
        let used = after.saturating_sub(before);
        let ratio = used as f64 / text.len() as f64;
        println!(
            "TREE {name}: {:.1} bytes a byte ({} MB of tree)",
            ratio,
            used / 1_000_000
        );
        alive.push((source, text, parsed));
    }
    black_box(&alive);
}
