// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use ned_base::{CancelToken, LanguageId, Version};
use ned_lang::grammar::dynamic::{CallResult, CompilerCall, LocalRunner, Runner};
use ned_lang::parse::InjectionSetup;
use ned_lang::query::QueryFiles;
use ned_lang::{
    GrammarConfig, Grammars, InjectionLayer, Languages, LoadedLanguages, ParseJob, ParseOutput, Parsed,
    Queries, run_parse,
};
use ned_text::{ChangeSet, Text, TxMap};

/// Parsing leaves pending languages unloaded. Load them and reparse to get their layers.
struct Engine {
    languages: Arc<Languages>,
    grammars: Grammars,
    queries: Arc<Queries>,
}

impl Engine {
    fn new(prepared: &[&str]) -> Self {
        let cache = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("ned-lang-grammars");
        Self::with(
            GrammarConfig::new(Some(cache), Arc::new(LocalRunner)),
            QueryFiles::embedded(),
            prepared,
        )
    }

    fn with(config: GrammarConfig, files: QueryFiles, prepared: &[&str]) -> Self {
        let engine = Self {
            languages: Arc::new(Languages::builtin().expect("built-in languages")),
            grammars: Grammars::new(config),
            queries: Arc::new(Queries::new(files)),
        };
        for name in prepared {
            engine.prepare(name);
        }
        engine
    }

    fn prepare(&self, name: &str) {
        self.queries
            .prepare(&self.def(name), &self.grammars)
            .expect("the language's queries compile");
    }

    fn define(&mut self, name: &str, manifest: &str) {
        let languages = Arc::make_mut(&mut self.languages);
        let def =
            ned_lang::LanguageDef::from_manifest(languages.id_for(name), name, manifest).expect("a language");
        languages.define(def).expect("valid patterns");
    }

    fn def(&self, name: &str) -> Arc<ned_lang::LanguageDef> {
        self.languages.get(self.id(name)).expect("a built-in language")
    }

    fn id(&self, name: &str) -> LanguageId {
        self.languages.by_name(name).expect("a built-in language")
    }

    fn job(&self, name: &str, text: &Text, version: u64) -> ParseJob {
        let def = self.def(name);
        let grammar = self
            .grammars
            .load(def.grammar.as_ref().expect("a grammar"))
            .expect("loads");
        let mut job = ParseJob::new(def.id, grammar, text.clone(), Version(version));
        job.injections = Some(InjectionSetup {
            queries: self.queries.prepare(&def, &self.grammars).expect("compiles"),
            resolver: Arc::new(LoadedLanguages {
                languages: self.languages.clone(),
                grammars: self.grammars.clone(),
                queries: self.queries.clone(),
            }),
        });
        job
    }

    fn parse(&self, name: &str, text: &Text) -> ParseOutput {
        run_parse(self.job(name, text, 1), &CancelToken::never()).expect("the parse ends")
    }

    fn reparse(&self, name: &str, text: &Text, previous: Parsed, edits: Vec<Arc<TxMap>>) -> ParseOutput {
        let mut job = self.job(name, text, 2);
        job.previous = Some(previous);
        job.edits = edits;
        run_parse(job, &CancelToken::never()).expect("the parse ends")
    }
}

/// Language, depth, byte ranges, range texts, root points and node dump.
type Described = (String, u8, Vec<(usize, usize)>, Vec<String>, String, String);

fn layers(engine: &Engine, parsed: &Parsed) -> Vec<Described> {
    let text = parsed.tree.text();
    let mut out: Vec<_> = parsed
        .injections
        .layers()
        .iter()
        .map(|l| {
            let name = engine
                .languages
                .get(l.tree().language())
                .map(|d| d.name.to_string())
                .unwrap_or_default();
            let ranges = l.ranges().map(|r| text.slice(r).to_cow().into_owned()).collect();
            let bytes: Vec<(usize, usize)> = l.ranges().map(|r| (r.start, r.end)).collect();
            let root = l.tree().root();
            let points = format!("{:?}..{:?}", root.start_position(), root.end_position());
            // Error recovery depends on surrounding text. Edits in gaps between ranges
            // can also change how the parser joins them.
            let tree = if root.has_error() || bytes.len() > 1 {
                String::new()
            } else {
                nodes(root)
            };
            (name, l.depth(), bytes, ranges, points, tree)
        })
        .collect();
    out.sort();
    out
}

fn nodes(root: tree_sitter::Node<'_>) -> String {
    let mut out = String::new();
    let mut cursor = root.walk();
    'walk: loop {
        let node = cursor.node();
        out.push_str(&format!(
            "{} {:?}-{:?};",
            node.kind(),
            node.start_position(),
            node.end_position()
        ));
        if cursor.goto_first_child() || cursor.goto_next_sibling() {
            continue;
        }
        while cursor.goto_parent() {
            if cursor.goto_next_sibling() {
                continue 'walk;
            }
        }
        break;
    }
    out
}

fn edit(text: &mut Text, range: std::ops::Range<usize>, insert: &str) -> Arc<TxMap> {
    let mut b = ChangeSet::builder(text.len());
    b.replace(range, insert);
    let changes = b.build();
    let map = Arc::new(TxMap::new(text, &changes));
    changes.apply(text);
    map
}

const MARKDOWN: &str = "# Title\n\nSome *text* here.\n\n```rust\nfn main() { println!(\"hi\"); }\n```\n\n\
                        Last paragraph with `code`.\n";

#[derive(Default)]
struct FailingCompiler(AtomicUsize);

impl Runner for FailingCompiler {
    fn run(&self, _: &CompilerCall) -> io::Result<CallResult> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(CallResult {
            success: false,
            output: "error: no compiler here".to_owned(),
        })
    }
}

#[test]
fn a_missing_static_grammar_does_not_keep_a_fence_pending() {
    let mut engine = Engine::new(&["markdown"]);
    engine.define("broken", "[grammar]\nname = 'missing'\nlink = 'static'");
    let text = Text::from("```broken\nint x;\n```\n");
    let output = engine.parse("markdown", &text);
    assert!(output.pending.is_empty(), "{:?}", output.pending);
}

#[test]
fn renaming_a_macro_replaces_the_injection_and_its_children() {
    let mut engine = Engine::new(&["rust"]);
    // A built-in grammar stands in for the HTML pack.
    engine.define("html", "[grammar]\nname = 'c'");
    engine.prepare("html");
    let mut text = Text::from("htmx! { fn demo() { inner!(x); } }\n");
    let first = engine.parse("rust", &text).parsed;
    assert!(first.injections.len() > 1);
    let map = edit(&mut text, 3..4, "l");
    let changed = engine.reparse("rust", &text, first, vec![map]).parsed;
    let fresh = engine.parse("rust", &text).parsed;
    assert_eq!(fresh.injections.len(), 1);
    assert_eq!(fresh.injections.layers()[0].tree().language(), engine.id("html"));
    assert_eq!(layers(&engine, &changed), layers(&engine, &fresh));
}

#[test]
fn a_failed_macro_grammar_restores_the_rust_injection_and_its_children() {
    let mut engine = Engine::new(&["rust"]);
    engine.define("html", "[grammar]\nlibrary = 'missing-html-library'");
    let mut text = Text::from("htmx! { fn demo() { inner!(x); } }\n");
    let first = engine.parse("rust", &text).parsed;
    let map = edit(&mut text, 3..4, "l");
    let waiting = engine.reparse("rust", &text, first, vec![map]);
    assert_eq!(waiting.pending, [Arc::from("html")]);
    assert!(waiting.parsed.injections.is_empty());
    let html = engine.def("html");
    assert!(
        engine
            .grammars
            .load(html.grammar.as_ref().expect("grammar"))
            .is_err()
    );
    let again = engine.reparse("rust", &text, waiting.parsed, Vec::new());
    let fresh = engine.parse("rust", &text).parsed;
    assert!(again.pending.is_empty());
    assert!(fresh.injections.len() > 1);
    assert_eq!(layers(&engine, &again.parsed), layers(&engine, &fresh));
}

#[test]
fn a_language_whose_grammar_failed_is_not_pending_and_not_built_again() {
    let cache = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("ned-lang-failed-builds");
    let _ = fs::remove_dir_all(&cache);
    let compiler = Arc::new(FailingCompiler::default());
    let mut engine = Engine::with(
        GrammarConfig::new(Some(cache), compiler.clone()),
        QueryFiles::embedded(),
        &["rust"],
    );
    engine.define("regex", "injection = 'regex'\n[grammar]\nlink = 'dynamic'");
    let source = "fn f() { let r = Regex::new(r\"a+b\").unwrap(); }\n";
    let text = Text::from(source);
    let first = engine.parse("rust", &text);
    assert_eq!(first.pending, [Arc::from("regex")]);

    let spec = engine.def("regex").grammar.clone().expect("a grammar");
    assert!(engine.grammars.load(&spec).is_err());
    let runs = compiler.0.load(Ordering::SeqCst);
    assert!(runs > 0);
    assert!(
        matches!(
            engine.grammars.load(&spec),
            Err(ned_lang::GrammarError::Failed { .. })
        ),
        "the failure is remembered"
    );
    assert_eq!(
        compiler.0.load(Ordering::SeqCst),
        runs,
        "and the compiler is not run again"
    );
    let again = engine.reparse("rust", &text, first.parsed, Vec::new());
    assert!(again.pending.is_empty(), "{:?}", again.pending);
}

#[test]
fn the_layers_of_any_range_are_those_meeting_it_even_past_a_wide_layer() {
    let engine = Engine::new(&["rust", "markdown-rustdoc", "markdown.inline"]);
    let item = "/// Adds `a` and `b`.\n///\n/// ```\n/// assert_eq!(add(1, 2), 3);\n/// ```\n\
                fn add(a: i32, b: i32) -> i32 { println!(\"{a}\"); a + b }\n\n";
    // A macro around a whole module is one layer wider than the index's running end allows.
    let source = format!(
        "{}cfg_if::cfg_if! {{\n{}}}\n{}",
        item.repeat(3),
        item.repeat(150),
        item.repeat(3)
    );
    let output = engine.parse("rust", &Text::from(source.as_str()));
    let injections = &output.parsed.injections;
    assert!(
        injections.layers().iter().any(|l| l.span().len() > 16 * 1024),
        "the macro's layer is wide"
    );
    let key = |l: &InjectionLayer| (l.span(), l.depth(), l.tree().language());
    for start in (0..source.len()).step_by(37) {
        for len in [1, 30, 200, 3000] {
            let range = start..(start + len).min(source.len());
            let meets = |l: &&InjectionLayer| l.span().start < range.end && l.span().end > range.start;
            let expected: Vec<_> = injections.layers().iter().filter(meets).map(key).collect();
            let found: Vec<_> = injections.overlapping(range.clone()).map(key).collect();
            assert_eq!(found, expected, "{range:?}");
        }
    }
}

#[test]
fn a_user_offset_that_ends_the_content_before_a_child_breaks_nothing() {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("ned-lang-offset-queries");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("helix/markdown")).expect("mkdir");
    fs::write(
        dir.join("helix/markdown/injections.scm"),
        "((fenced_code_block) @injection.content\n (#set! injection.language \"rust\")\n \
         (#offset! @injection.content 0 0 -3 0))\n",
    )
    .expect("write");
    let cache = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("ned-lang-grammars");
    let engine = Engine::with(
        GrammarConfig::new(Some(cache), Arc::new(LocalRunner)),
        QueryFiles::with_dirs(vec![dir]),
        &["markdown", "markdown.inline", "rust"],
    );
    let source = "Text.\n\n```rust\nfn main() {}\n```\n\nMore text.\n";
    let output = engine.parse("markdown", &Text::from(source));
    let queries = engine.queries.get(engine.id("markdown")).expect("prepared");
    let query = queries
        .get(ned_lang::query::QueryKind::Injections)
        .expect("the override compiled");
    let tree = &output.parsed.tree;
    assert!(
        !query
            .matches(
                &mut tree_sitter::QueryCursor::new(),
                tree.root(),
                tree.text(),
                0..source.len()
            )
            .is_empty(),
        "the fence matched before adjusting the range"
    );
    for layer in output.parsed.injections.layers() {
        let ranges: Vec<_> = layer.ranges().collect();
        assert!(
            ranges.iter().all(|r| r.start < r.end && r.end <= source.len()),
            "{ranges:?}"
        );
        assert!(ranges.windows(2).all(|w| w[0].end <= w[1].start));
    }
}

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n.max(1) as u64) as usize
    }
}

/// Keep large samples to test tree reuse. Layers with small old and new spans start from scratch.
/// On broken code, error recovery can change the host tree and thus its injections.
#[test]
fn incremental_layers_are_what_a_full_parse_finds() {
    let engine = Engine::new(&["markdown", "markdown.inline", "rust", "markdown-rustdoc", "toml"]);
    let big_fence = format!(
        "# Big\n\nText `x` here.\n\n```rust\n{}```\n\nAfter *it*.\n",
        "fn f(a: u32) -> u32 { let v = vec![a, 2]; println!(\"{a}\"); v[0] }\n".repeat(64)
    );
    let big_docs = format!(
        "{}fn documented() {{}}\n\nfn g() {{ let w = vec![{}]; }}\n",
        "/// Some `docs` with *emphasis* and [a link](x).\n".repeat(90),
        "1, ".repeat(1400)
    );
    let documents = [
        ("markdown", MARKDOWN.repeat(6)),
        (
            "rust",
            "/// Doc `x`.\n/// ```\n/// let y = vec![1];\n/// ```\nfn f() { println!(\"{}\", 1); }\n// plain\n"
                .repeat(8),
        ),
        ("markdown", big_fence),
        ("rust", big_docs),
    ];
    let inserts = [
        "",
        "x",
        "\n",
        "```",
        "```rust\nfn g() {}\n```\n",
        "/// d\n",
        "*",
        "`",
        "vec![2]",
        "/* ",
        " */",
        "{",
        "}",
        "\"",
        "<!-- ",
        "# ",
        "    ",
    ];
    let (mut rounds, mut restarts) = (0, 0);
    for seed in 1..=3u64 {
        for (name, source) in &documents {
            let mut rng = Rng(0x2545_f491_4f6c_dd1d ^ seed.wrapping_mul(0x9e37_79b9));
            let mut text = Text::from(source.as_str());
            let mut parsed = engine.parse(name, &text).parsed;
            for round in 0..50 {
                let mut maps = Vec::new();
                let mut described = Vec::new();
                for _ in 0..1 + rng.below(3) {
                    let s = text.rope().to_string();
                    let start = s.floor_char_boundary(rng.below(s.len().max(1)));
                    let end = s.floor_char_boundary((start + rng.below(6)).min(s.len()));
                    let insert = inserts[rng.below(inserts.len())];
                    described.push(format!(
                        "{start}..{end} -> {insert:?} in {:?}",
                        &s[s.floor_char_boundary(start.saturating_sub(30))
                            ..s.floor_char_boundary((end + 30).min(s.len()))]
                    ));
                    maps.push(edit(&mut text, start..end, insert));
                }
                let incremental = engine.reparse(name, &text, parsed, maps).parsed;
                let full = engine.parse(name, &text).parsed;
                rounds += 1;
                if incremental.tree.root().to_sexp() != full.tree.root().to_sexp() {
                    assert!(
                        full.tree.root().has_error(),
                        "a clean fresh tree differed for {name}, {described:?}"
                    );
                    restarts += 1;
                    parsed = full;
                    continue;
                }
                let (kept, found) = (layers(&engine, &incremental), layers(&engine, &full));
                let only_kept: Vec<_> = kept.iter().filter(|l| !found.contains(l)).collect();
                let only_found: Vec<_> = found.iter().filter(|l| !kept.contains(l)).collect();
                assert!(
                    kept == found,
                    "seed {seed} {name} round {round}, {described:?}: \
                     only incremental {only_kept:#?}\nonly full {only_found:#?}"
                );
                parsed = incremental;
            }
        }
    }
    assert!(
        restarts * 20 <= rounds,
        "{restarts} of {rounds} rounds started over"
    );
}

#[test]
fn a_fence_becoming_ready_during_discovery_is_revisited() {
    use ned_lang::inject::{InjectionResolver, Resolution};
    struct Delayed(AtomicUsize, Arc<dyn InjectionResolver>);
    impl InjectionResolver for Delayed {
        fn resolve(&self, name: &str) -> Resolution {
            if name == "rust" && self.0.fetch_add(1, Ordering::SeqCst) == 0 {
                Resolution::Pending
            } else {
                self.1.resolve(name)
            }
        }
    }
    let engine = Engine::new(&["markdown", "rust"]);
    let text = Text::from("\x60\x60\x60rust\nfn f() {}\n\x60\x60\x60\n");
    let mut job = engine.job("markdown", &text, 1);
    let setup = job.injections.as_mut().unwrap();
    setup.resolver = Arc::new(Delayed(AtomicUsize::new(0), setup.resolver.clone()));
    let first = run_parse(job, &CancelToken::never()).unwrap();
    assert!(first.pending.iter().any(|s| &**s == "rust"));
    let next = engine.reparse("markdown", &text, first.parsed, vec![]);
    assert!(
        next.parsed
            .injections
            .layers()
            .iter()
            .any(|l| l.tree().language() == engine.id("rust"))
    );
}

#[test]
fn a_chunk_past_32_bit_offsets_is_too_large_to_parse() {
    use ned_lang::parse::{ChunkJob, MAX_TREE_BYTES, ParseError, run_chunk};
    if usize::BITS <= u32::BITS {
        return;
    }
    let engine = Engine::new(&["rust"]);
    // Shared rope nodes make a text past 4 GiB without allocating it.
    let mut text = Text::from("fn a() {}\n");
    while text.len() <= MAX_TREE_BYTES {
        text = text.appended(&text);
    }
    let job = engine.job("rust", &text, 1);
    let end = text.len();
    let chunk = ChunkJob {
        language: job.language,
        grammar: job.grammar,
        version: job.version,
        window: end - 20..end,
        trusted: end - 20..end,
        text,
        context: Vec::new(),
        check: Default::default(),
        injections: None,
        overrides: None,
        fontify: engine.def("rust").fontify.clone(),
        predicted: Duration::from_secs(1),
        clock: || None,
    };
    assert!(matches!(
        run_chunk(chunk, &CancelToken::never()),
        Err(ParseError::TooLarge { len, .. }) if len == end
    ));
}

#[test]
fn tiny_injected_layers_still_observe_the_chunk_deadline() {
    use ned_lang::parse::{ChunkJob, ParseError, run_chunk};
    static READS: AtomicUsize = AtomicUsize::new(0);
    let engine = Engine::new(&["markdown", "rust"]);
    let text = Text::from("```rust\nfn a() {}\n```\n");
    let job = engine.job("markdown", &text, 1);
    let chunk = ChunkJob {
        language: job.language,
        grammar: job.grammar,
        version: job.version,
        window: 0..text.len(),
        trusted: 0..text.len(),
        text,
        context: Vec::new(),
        check: Default::default(),
        injections: job.injections,
        overrides: None,
        fontify: engine.def("markdown").fontify.clone(),
        predicted: Duration::from_secs(1),
        clock: || {
            Some(Duration::from_secs(
                if READS.fetch_add(1, Ordering::Relaxed) == 0 {
                    0
                } else {
                    3
                },
            ))
        },
    };
    assert!(matches!(
        run_chunk(chunk, &CancelToken::never()),
        Err(ParseError::Stopped)
    ));
}

#[test]
fn nested_parent_injections_share_the_layer_limit_on_initial_and_incremental_parses() {
    use ned_lang::inject::MAX_LAYERS;
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("nested-parent-queries");
    fs::create_dir_all(dir.join("helix/rust")).expect("rust queries");
    fs::write(
        dir.join("helix/rust/injections.scm"),
        "((identifier) @injection.content (#set! injection.parent))\n",
    )
    .expect("a custom query");
    let engine = Engine::with(
        GrammarConfig::new(None, Arc::new(LocalRunner)),
        QueryFiles::with_dirs(vec![dir]),
        &["markdown", "rust"],
    );
    let source = format!("```rust\n{}```\n\nEnd.\n", "fn x() {}\n".repeat(MAX_LAYERS));
    let mut text = Text::from(source.as_str());
    let parsed = engine.parse("markdown", &text).parsed;
    assert!(
        parsed
            .injections
            .layers()
            .iter()
            .any(|l| l.tree().language() == engine.id("markdown"))
    );
    assert_eq!(parsed.injections.layers().len(), MAX_LAYERS);
    let end = text.len() - 2;
    let change = edit(&mut text, end..end + 1, "!");
    let again = engine.reparse("markdown", &text, parsed, vec![change]).parsed;
    assert_eq!(again.injections.layers().len(), MAX_LAYERS);
}
