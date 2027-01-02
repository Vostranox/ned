// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use ned_base::{CancelToken, Version};
use ned_lang::grammar::dynamic::{CallResult, CompilerCall, LocalRunner, Runner};
use ned_lang::grammar::{Origin, libs};
use ned_lang::{
    Grammar, GrammarConfig, GrammarSource, GrammarSpec, Grammars, Languages, Link, ParseJob, ParseMode,
    Parsed, run_parse,
};
use ned_text::{ChangeSet, Text, TxMap};

fn grammars() -> Grammars {
    let cache = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("ned-lang-grammars");
    Grammars::new(GrammarConfig::new(Some(cache), Arc::new(LocalRunner)))
}

fn languages() -> Languages {
    Languages::builtin().expect("the built-in manifests define languages")
}

fn grammar(grammars: &Grammars, name: &str) -> Grammar {
    grammars.load(&GrammarSpec::new(name)).expect("the grammar loads")
}

fn parse_fresh(grammar: &Grammar, text: &Text, version: Version) -> Parsed {
    let job = ParseJob::new(ned_base::LanguageId(0), grammar.clone(), text.clone(), version);
    run_parse(job, &CancelToken::never())
        .expect("the parse ends")
        .parsed
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

/// The sources of this crate, concatenated: a real Rust file larger than a rope chunk, with non-ASCII text.
fn rust_corpus() -> String {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut text = String::new();
    for file in ["parse.rs", "highlight.rs", "registry.rs", "query/mod.rs"] {
        text.push_str(&fs::read_to_string(dir.join(file)).expect("a source of this crate"));
    }
    text
}

fn random_edit(rng: &mut Rng, text: &Text) -> ChangeSet {
    let s = text.rope().to_string();
    let snap = |mut p: usize| {
        while !s.is_char_boundary(p) {
            p -= 1;
        }
        p
    };
    let start = snap(rng.below(s.len()));
    let end = snap((start + rng.below(12)).min(s.len())).max(start);
    let inserts = ["", "x", "fn f() {}\n", "\"", "/* ", "}", "let a = 1;", "é"];
    let insert = inserts[rng.below(inserts.len())];
    let mut b = ChangeSet::builder(text.len());
    b.replace(start..end, insert);
    b.build()
}

/// Tree-sitter weighs reused subtrees during error recovery, so an incremental
/// parse can give an ERROR node a different shape.
#[test]
fn incremental_parses_replay_the_edits_and_agree_with_a_fresh_parse() {
    let grammars = grammars();
    let (mut rounds, mut differed) = (0, 0);
    for (name, source) in [
        ("rust", rust_corpus()),
        (
            "c",
            "#include <stdio.h>\n/* a comment */\nstatic int f(int x) { return x * 2; }\n\
             int main(void) {\n  for (int i = 0; i < 3; i++) printf(\"%d\\n\", f(i));\n  return 0;\n}\n"
                .repeat(40),
        ),
    ] {
        let grammar = grammar(&grammars, name);
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        let mut text = Text::from(source.as_str());
        let mut parsed = parse_fresh(&grammar, &text, Version(1));
        let mut version = 1;
        for round in 0..40 {
            let mut maps = Vec::new();
            for _ in 0..1 + rng.below(3) {
                let changes = random_edit(&mut rng, &text);
                maps.push(Arc::new(TxMap::new(&text, &changes)));
                changes.apply(&mut text);
                version += 1;
            }
            let mut job = ParseJob::new(
                parsed.tree.language(),
                grammar.clone(),
                text.clone(),
                Version(version),
            );
            job.previous = Some(parsed);
            job.edits = maps;
            let output = run_parse(job, &CancelToken::never()).expect("the parse ends");
            assert_eq!(output.mode, ParseMode::Incremental, "{name} round {round}");
            let fresh = parse_fresh(&grammar, &text, Version(version));
            rounds += 1;
            let (kept, found) = (output.parsed.tree.root().to_sexp(), fresh.tree.root().to_sexp());
            if kept != found && fresh.tree.root().has_error() {
                differed += 1;
                // Start from the fresh tree so one recovery difference cannot skew later rounds.
                parsed = fresh;
                continue;
            }
            assert_eq!(kept, found, "{name} round {round}");
            parsed = output.parsed;
        }
    }
    assert!(differed * 10 <= rounds, "{differed} of {rounds} rounds differed");
}

#[test]
fn a_shrinking_text_reparses_if_the_old_offsets_did_not_fit() {
    if usize::BITS <= u32::BITS {
        return;
    }
    let grammar = grammar(&grammars(), "json");
    let json = Text::from("[]");
    let parsed = parse_fresh(&grammar, &json, Version(1));
    let mut padding = Text::from(" ");
    for _ in 0..32 {
        padding = padding.appended(&padding);
    }
    let extended = json.appended(&padding);
    let mut changes = ChangeSet::builder(extended.len());
    changes.delete(json.len()..extended.len());
    let mut job = ParseJob::new(parsed.tree.language(), grammar, json, Version(3));
    job.previous = Some(parsed.extended(&extended, Version(2)));
    job.edits.push(Arc::new(TxMap::new(&extended, &changes.build())));
    let output = run_parse(job, &CancelToken::never()).expect("the small text parses");
    assert_eq!(output.mode, ParseMode::Full);
    assert_eq!(output.parsed.tree.root().to_sexp(), parsed.tree.root().to_sexp());
}

fn dynamic_spec(name: &str) -> GrammarSpec {
    GrammarSpec {
        link: Link::Dynamic,
        ..GrammarSpec::new(name)
    }
}

struct HeldCompiler {
    started: mpsc::Sender<()>,
    gate: Mutex<mpsc::Receiver<()>>,
}

impl Runner for HeldCompiler {
    fn run(&self, call: &CompilerCall) -> io::Result<CallResult> {
        let _ = self.started.send(());
        let _ = self.gate.lock().expect("the gate").recv();
        LocalRunner.run(call)
    }
}

#[test]
fn a_grammar_that_builds_does_not_hold_up_loading_another() {
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("ned-lang-held-build");
    let _ = fs::remove_dir_all(&root);
    let fork = root.join("fork");
    fork_of_comment(&fork);
    // A prebuilt library loads without the compiler: build one first, in the shared cache.
    let regex = grammars().load(&dynamic_spec("regex")).expect("regex builds");
    let Origin::Library(library) = regex.origin().clone() else {
        panic!("{regex:?}");
    };
    let (gate, held) = mpsc::channel::<()>();
    let (started, waiting) = mpsc::channel();
    let grammars = Grammars::new(GrammarConfig::new(
        Some(root.join("cache")),
        Arc::new(HeldCompiler {
            started,
            gate: Mutex::new(held),
        }),
    ));
    let mut slow = dynamic_spec("comment");
    slow.source = GrammarSource::Dir(fork);
    let building = {
        let grammars = grammars.clone();
        thread::spawn(move || grammars.load(&slow))
    };
    let limit = Duration::from_secs(10);
    waiting.recv_timeout(limit).expect("the compiler starts");
    let mut prebuilt = dynamic_spec("regex");
    prebuilt.source = GrammarSource::Library(library);
    let (send, recv) = mpsc::channel();
    let other = thread::spawn(move || send.send(grammars.load(&prebuilt)));
    let result = recv.recv_timeout(limit);
    drop(gate);
    other.join().expect("the load ends").expect("sent");
    assert!(building.join().expect("the build ends").is_ok());
    let loaded = result
        .expect("loaded while the compiler waited")
        .expect("the prebuilt library loads");
    assert!(matches!(loaded.origin(), Origin::Library(_)));
}

#[test]
fn files_are_detected_like_emacs_does() {
    let languages = languages();
    let name = |path: &str, first: &str| {
        languages
            .for_file(Path::new(path), first)
            .and_then(|id| languages.get(id))
            .map(|d| d.name.to_string())
    };
    let cases = [
        ("/src/main.rs", "", "rust"),
        ("/src/x.c", "", "c"),
        ("/src/x.h", "", "c"),
        ("/src/x.hpp", "", "cpp"),
        ("/src/X.C", "", "cpp"),
        ("/p/CMakeLists.txt", "", "cmake"),
        ("/p/Cargo.lock", "", "toml"),
        ("/p/PKGBUILD", "", "bash"),
        ("/home/u/.bashrc", "", "bash"),
        ("/bin/tool", "#!/usr/bin/env python3", "python"),
        ("/bin/tool", "#!/bin/sh", "bash"),
        ("/shaders/a.frag", "", "glsl"),
        ("/shaders/a.hlsl", "", "hlsl"),
        ("/shaders/a.slang", "", "slang"),
        ("/shaders/a.shader", "", "shaderlab"),
        ("/repo/.git/COMMIT_EDITMSG", "", "gitcommit"),
        ("/README.md", "", "markdown"),
        ("/x.patch", "", "diff"),
        ("/x.rs.orig", "", "rust"),
    ];
    for (path, first, expected) in cases {
        assert_eq!(name(path, first).as_deref(), Some(expected), "{path}");
    }
    assert_eq!(name("/notes", "plain text"), None);
    let head = |path: &str, head: &str| {
        languages
            .for_file_head(Path::new(path), head)
            .and_then(|id| languages.get(id))
            .map(|d| d.name.to_string())
    };
    assert_eq!(
        head("/src/mesh.h", "#pragma once\nnamespace geo {\nclass Mesh;\n}\n").as_deref(),
        Some("cpp")
    );
    assert_eq!(head("/src/x.h", "#include <vector>\n").as_deref(), Some("cpp"));
    assert_eq!(
        head("/src/x.h", "#include <stdio.h>\nstruct point { int x; };\n").as_deref(),
        Some("c")
    );
    assert_eq!(head("/src/x.c", "class Mesh {};\n").as_deref(), Some("c"));
    assert_eq!(head("/bin/tool", "#!/bin/sh\n").as_deref(), Some("bash"));
    let rust = languages.by_name("rust").expect("rust");
    assert_eq!(languages.for_injection("rs"), Some(rust));
    assert_eq!(
        languages.for_injection("markdown.inline"),
        languages.by_name("markdown.inline")
    );
}

/// The reload test edits the parser, so it needs a private copy of the grammar.
fn fork_of_comment(dir: &Path) {
    let from = ned_lang::grammar::vendored_dir()
        .expect("development build")
        .join("comment");
    copy_tree(&from, dir);
}

fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).expect("mkdir");
    for entry in fs::read_dir(from).expect("the vendored tree") {
        let path = entry.expect("an entry").path();
        let target = to.join(path.file_name().expect("a name"));
        if path.is_dir() {
            copy_tree(&path, &target);
        } else {
            fs::copy(&path, &target).expect("copy");
        }
    }
}

#[test]
fn a_rebuilt_grammar_reload_loads_under_a_new_name_while_old_trees_live() {
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("ned-lang-reload");
    let _ = fs::remove_dir_all(&root);
    let fork = root.join("fork");
    fork_of_comment(&fork);
    let grammars = Grammars::new(GrammarConfig::new(
        Some(root.join("cache")),
        Arc::new(LocalRunner),
    ));
    let mut spec = dynamic_spec("comment");
    spec.source = GrammarSource::Dir(fork.clone());

    let old = grammars.load(&spec).expect("the fork builds and loads");
    let Origin::Library(old_library) = old.origin().clone() else {
        panic!("a dynamic grammar comes from a library: {old:?}");
    };
    let text = Text::from("TODO(ned): rebuild the grammar, see https://example.org #12");
    let old_tree = parse_fresh(&old, &text, Version(1)).tree;
    let old_sexp = old_tree.root().to_sexp();
    assert!(old_sexp.contains("tag"), "{old_sexp}");
    assert_eq!(
        grammars.reload(&spec).expect("unchanged sources").serial(),
        old.serial(),
        "a reload of unchanged sources keeps the grammar"
    );

    let parser = fork.join("src/parser.c");
    let mut source = fs::read_to_string(&parser).expect("the fork's parser");
    source.push_str("\n/* rebuilt by ned's reload test */\n");
    fs::write(&parser, source).expect("the fork's parser is written");
    let new = grammars.reload(&spec).expect("the changed fork builds and loads");
    let Origin::Library(new_library) = new.origin().clone() else {
        panic!("{new:?}");
    };
    assert_ne!(
        new_library, old_library,
        "the rebuilt grammar has a versioned name of its own"
    );
    assert_ne!(new.serial(), old.serial());
    assert!(
        old_library.is_file() && new_library.is_file(),
        "the old library stays"
    );
    let loaded = libs::loaded();
    assert!(
        loaded.contains(&old_library) && loaded.contains(&new_library),
        "neither is closed"
    );
    assert_eq!(
        grammars.get(&spec).map(|g| g.serial()),
        Some(new.serial()),
        "lookups see the new one"
    );

    // Node kind names still come from the old library after reload.
    let mut cursor = old_tree.root().walk();
    let mut kinds = 0;
    loop {
        assert!(!cursor.node().kind().is_empty());
        kinds += 1;
        if cursor.goto_first_child() || cursor.goto_next_sibling() {
            continue;
        }
        while cursor.goto_parent() && !cursor.goto_next_sibling() {}
        if cursor.node() == old_tree.root() {
            break;
        }
    }
    assert!(kinds > 3);
    assert_eq!(old_tree.root().to_sexp(), old_sexp);
    let new_tree = parse_fresh(&new, &text, Version(2)).tree;
    assert_eq!(new_tree.root().to_sexp(), old_sexp);
    drop(old);
    assert_eq!(
        old_tree.root().to_sexp(),
        old_sexp,
        "the tree outlives its grammar handle"
    );
}
