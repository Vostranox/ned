// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Build parse-state checkpoints before timing. An odd number of apostrophes in a comment
//! can trigger `Syntax::ppss`, whose first query builds checkpoints up to that position.

#![allow(clippy::expect_used, reason = "a bench stops at its first broken expectation")]

use std::fmt::Write as _;
use std::hint::black_box;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use ned_base::Pos;
use ned_base::budget::bench_report;
use ned_lang::grammar::dynamic::LocalRunner;
use ned_lang::syntax::{Overrides, PpssCache, Syntax};
use ned_lang::thing::{Nav, ThingIndex, TreeView};
use ned_lang::{GrammarConfig, Grammars, Languages};
use ned_text::Text;

const POSITIONS: usize = 4000;
const CORPUS_BYTES: usize = 1 << 20;

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n.max(1) as u64) as usize
    }
}

fn c_corpus(bytes: usize) -> String {
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    let mut out = String::from("#include <stdio.h>\n#include <stdlib.h>\n\n");
    let mut n = 0;
    while out.len() < bytes {
        n += 1;
        let fields = 2 + rng.below(4);
        let _ = writeln!(
            out,
            "/* Item {n}: a record with {fields} fields; don't reorder them. */\nstruct item_{n}\n{{"
        );
        for f in 0..fields {
            let _ = writeln!(out, "    int field_{f}; // field {f} of item {n}");
        }
        let _ = writeln!(out, "}};\n\n#if defined(ITEM_{n}_DEBUG) && ITEM_{n}_DEBUG > 1");
        let _ = writeln!(out, "#define ITEM_{n}_TRACE(x) printf(\"%d\\n\", (x))");
        let _ = writeln!(out, "#else\n#define ITEM_{n}_TRACE(x) ((void)0)\n#endif\n");
        let _ = writeln!(
            out,
            "/*\n * Computes the value of item {n}: it's the sum of the matches.\n * Returns a negative number on error.\n */"
        );
        let _ = writeln!(
            out,
            "static int compute_{n}(const struct item_{n} *item, int count,"
        );
        let _ = writeln!(
            out,
            "                       const char *label)\n{{\n    int total = 0;"
        );
        for l in 0..1 + rng.below(3) {
            let _ = writeln!(out, "    for (int i_{l} = 0; i_{l} < count; i_{l}++)\n    {{");
            let _ = writeln!(
                out,
                "        if (label[0] != '#' && item->field_0 > i_{l} && (i_{l} % 3) == {})",
                rng.below(3)
            );
            let _ = writeln!(out, "        {{\n            total += item->field_0 * i_{l};");
            let _ = writeln!(
                out,
                "            ITEM_{n}_TRACE(total);\n        }}\n        else\n        {{"
            );
            let _ = writeln!(out, "            // Can't happen when the label's empty.");
            let _ = writeln!(out, "            printf(\"%s: \\\"skip\\\" %d (%s)\\n\", label,");
            let _ = writeln!(
                out,
                "                   i_{l}, \"tab\\there\");\n        }}\n    }}"
            );
        }
        let _ = writeln!(out, "    return total > 0 ? total : -1;\n}}\n");
    }
    out
}

fn positions(text: &str, count: usize, seed: u64) -> Vec<Pos> {
    let mut rng = Rng(seed);
    (0..count)
        .map(|_| {
            let mut pos = rng.below(text.len());
            while !text.is_char_boundary(pos) {
                pos -= 1;
            }
            pos
        })
        .collect()
}

fn mean_us(positions: &[Pos], mut motion: impl FnMut(Pos) -> Pos) -> f64 {
    for &pos in positions.iter().take(positions.len() / 10) {
        black_box(motion(pos));
    }
    let start = Instant::now();
    for &pos in positions {
        black_box(motion(black_box(pos)));
    }
    start.elapsed().as_secs_f64() * 1e6 / positions.len() as f64
}

fn slowest(what: &str, results: &[(&str, f64)]) -> f64 {
    for (name, us) in results {
        println!("{what}: {name:28} {us:8.3} us");
    }
    results.iter().map(|(_, us)| *us).fold(0.0, f64::max)
}

fn syntax_motion_us() -> f64 {
    let source = c_corpus(CORPUS_BYTES);
    let text = Text::from(source.as_str());
    let lang = ned_lang::syntax::lang::builtin("c").expect("C's syntax");
    let overrides = Overrides::new();
    let cache = PpssCache::new();
    let syntax = Syntax::new(&text, &lang.syntax, &overrides, &cache);
    syntax.ppss(text.len());
    let at = positions(&source, POSITIONS, 0x9e37_79b9_7f4a_7c15);
    let or_stay = |result: Result<Pos, ned_lang::syntax::ScanError>, pos: Pos| result.unwrap_or(pos);
    slowest(
        "syntax",
        &[
            ("forward-word", mean_us(&at, |p| syntax.forward_word(p, 1))),
            ("backward-word", mean_us(&at, |p| syntax.forward_word(p, -1))),
            (
                "forward-sexp (syntax)",
                mean_us(&at, |p| or_stay(syntax.forward_sexp(p, 1), p)),
            ),
            (
                "backward-sexp (syntax)",
                mean_us(&at, |p| or_stay(syntax.forward_sexp(p, -1), p)),
            ),
        ],
    )
}

fn tree_motion_us() -> f64 {
    let language = c_grammar();
    let source = c_corpus(CORPUS_BYTES);
    let text = Text::from(source.as_str());
    let mut parser = ::tree_sitter::Parser::new();
    parser.set_language(&language).expect("a compatible grammar");
    let tree = parser.parse(&source, None).expect("a parse without a timeout");
    let lang = ned_lang::syntax::lang::builtin("c").expect("C's syntax");
    let structure = ned_lang::thing::lang::builtin("c").expect("C's structure");
    let things = structure.compile(&language).expect("C's things compile");
    let started = Instant::now();
    let index = ThingIndex::build(tree.root_node(), &things, &text);
    println!(
        "tree: thing index of {} KiB built in {:.1} ms",
        source.len() / 1024,
        started.elapsed().as_secs_f64() * 1e3
    );
    let overrides = Overrides::new();
    let cache = PpssCache::new();
    let syntax = Syntax::new(&text, &lang.syntax, &overrides, &cache);
    syntax.ppss(text.len());
    let view = TreeView {
        root: tree.root_node(),
        things: &things,
        index: Some(&index),
    };
    let widths = ned_lang::indent::lang::builtin("c")
        .expect("C's indentation")
        .widths();
    let nav = Nav::new(&syntax, structure, widths, Some(view));
    let at = positions(&source, POSITIONS, 0x0123_4567_89ab_cdef);
    slowest(
        "tree",
        &[
            (
                "forward-sexp",
                mean_us(&at, |p| nav.forward_sexp(p, 1).unwrap_or(p)),
            ),
            (
                "backward-sexp",
                mean_us(&at, |p| nav.forward_sexp(p, -1).unwrap_or(p)),
            ),
            (
                "backward-up-list",
                mean_us(&at, |p| nav.backward_up_list(p).unwrap_or(p)),
            ),
            ("down-list-or-out", mean_us(&at, |p| nav.down_list_or_out(p))),
            (
                "beginning-of-defun",
                mean_us(&at, |p| nav.beginning_of_defun(p, 1)),
            ),
            (
                "end-of-defun",
                mean_us(&at, |p| nav.end_of_defun(p, 1).unwrap_or(p)),
            ),
        ],
    )
}

fn c_grammar() -> ::tree_sitter::Language {
    let cache = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("ned-lang-grammars");
    let grammars = Grammars::new(GrammarConfig::new(Some(cache), Arc::new(LocalRunner)));
    let languages = Languages::builtin().expect("the built-in manifests");
    let def = languages
        .get(languages.by_name("c").expect("the built-in C language"))
        .expect("a registered language");
    let spec = def.grammar.as_ref().expect("the C manifest names a grammar");
    let grammar = grammars.load(spec).expect("the C grammar loads");
    grammar.language().clone()
}

#[test]
#[ignore = "a bench: cargo xtask bench --report B10"]
fn b10_syntax_motion() {
    bench_report("B10", "syntax_motion", syntax_motion_us(), "us");
}

#[test]
#[ignore = "a bench: cargo xtask bench --report B10"]
fn b10_tree_motion_per_cursor() {
    bench_report("B10", "tree_motion_per_cursor", tree_motion_us(), "us");
}
