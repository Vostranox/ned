// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The fresh-tree barrier waits only when the predicted parse time, including injections, is ≤ 8 ms.

#![allow(clippy::expect_used, reason = "a bench stops at its first broken expectation")]

use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use ned_base::budget::bench_report;
use ned_base::{CancelToken, Version};
use ned_lang::grammar::dynamic::LocalRunner;
use ned_lang::parse::InjectionSetup;
use ned_lang::query::QueryFiles;
use ned_lang::{
    GrammarConfig, Grammars, Languages, LoadedLanguages, ParseJob, ParseMode, Queries, run_parse,
};
use ned_text::{ChangeSet, Text, TxMap};

const KEYS: usize = 100;

const KEYS_PER_PLACE: usize = 5;

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n.max(1) as u64) as usize
    }
}

fn rust_corpus(bytes: usize) -> String {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let mut out = String::from("use std::collections::HashMap;\nuse std::fmt;\n\n");
    let mut n = 0;
    while out.len() < bytes {
        n += 1;
        let _ = writeln!(
            out,
            "/// Computes the `value` of item {n}.\n///\n/// # Errors\n///\n/// ```\n/// let v = item_{n}(3)?;\n\
             /// assert_eq!(v, {n});\n/// ```\n#[inline]\npub fn item_{n}(input: u32) -> Result<u64, Error> {{\n    \
             let mut total: u64 = 0;\n    for i in 0..input {{\n        total += u64::from(i) * {n};\n    }}\n    \
             let label = format!(\"item {{}}: {{}}\\n\", {n}, total);\n    println!(\"{{label}}\");\n    \
             match total % 3 {{\n        0 => Ok(total),\n        1 if input > 2 => Err(Error::Odd(\"one\")),\n        \
             _ => Ok(total + 1), // the rest\n    }}\n}}\n"
        );
        if rng.below(4) == 0 {
            let _ = writeln!(
                out,
                "impl fmt::Display for Item{n} {{\n    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {{\n        \
                 write!(f, \"{{}} {{:?}}\", self.name, self.map.get(&{n}))\n    }}\n}}\n"
            );
        }
    }
    out
}

fn c_corpus(bytes: usize) -> String {
    let mut out = String::from("#include <stdio.h>\n#define MAX_ITEMS 64\n\n");
    let mut n = 0;
    while out.len() < bytes {
        n += 1;
        let _ = writeln!(
            out,
            "/* Item {n}: walks the list. */\nstatic int\nsum_{n} (struct item *list, int limit)\n{{\n  int total = 0;\n  \
             for (struct item *it = list; it != NULL && limit-- > 0; it = it->next)\n    total += it->value * {n}; \
             // scaled\n  printf (\"item %d\\n\", total);\n  return total;\n}}\n"
        );
    }
    out
}

/// One large macro makes both the host and the injected Rust layer process the edit.
fn macro_corpus(bytes: usize) -> String {
    let mut body = String::new();
    let mut n = 0;
    while body.len() < bytes {
        n += 1;
        let _ = writeln!(
            body,
            "        pub fn f{n}(x: u32) -> u32 {{\n            let v = vec![x, {n}];\n            \
             println!(\"{{}}\", v[0]);\n            v[0] + {n}\n        }}\n"
        );
    }
    format!("cfg_if::cfg_if! {{\n    if #[cfg(feature = \"full\")] {{\n{body}    }}\n}}\n")
}

fn fenced_corpus(bytes: usize) -> String {
    let mut out = String::from("# Examples\n\n");
    let mut n = 0;
    while out.len() < bytes {
        n += 1;
        let _ = write!(
            out,
            "## Example {n}\n\nWhat *this* does, with `code`.\n\n```rust\n"
        );
        for i in 0..120 {
            let _ = writeln!(
                out,
                "fn step_{n}_{i}(x: u32) -> u32 {{ let v = vec![x]; v[0] + {i} }}"
            );
        }
        out.push_str("```\n\n");
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Lines {
    Any,
    Code,
    Docs,
}

fn place(rng: &mut Rng, text: &str, lines: Lines) -> usize {
    let bytes = text.as_bytes();
    for _ in 0..text.len().saturating_sub(1).min(4096) {
        let at = 1 + rng.below(text.len() - 1);
        if !(bytes[at - 1].is_ascii_lowercase() && bytes[at].is_ascii_lowercase()) {
            continue;
        }
        let line = text[..at].rfind('\n').map_or(0, |i| i + 1);
        let start = text[line..].trim_start();
        let fits = match lines {
            Lines::Any => true,
            Lines::Code => !start.starts_with("//"),
            Lines::Docs => start.starts_with("///"),
        };
        if fits {
            return at;
        }
    }
    // Sparse or absent matches must not make a benchmark spin forever.
    let mut start = 0;
    for line in text.split_inclusive('\n') {
        let fits = match lines {
            Lines::Any => true,
            Lines::Code => !line.trim_start().starts_with("//"),
            Lines::Docs => line.trim_start().starts_with("///"),
        };
        if fits
            && let Some(at) = line
                .as_bytes()
                .windows(2)
                .position(|p| p.iter().all(u8::is_ascii_lowercase))
        {
            return start + at + 1;
        }
        start += line.len();
    }
    panic!("the corpus has no matching pair of lowercase letters");
}

fn keystrokes(name: &str, language: &str, source: &str, prepared: &[&str], lines: Lines) -> Vec<Duration> {
    let cache = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("ned-lang-grammars");
    let grammars = Grammars::new(GrammarConfig::new(Some(cache), Arc::new(LocalRunner)));
    let languages = Arc::new(Languages::builtin().expect("built-in languages"));
    let queries = Arc::new(Queries::new(QueryFiles::embedded()));
    for prepared in prepared {
        let def = languages
            .get(languages.by_name(prepared).expect("a built-in language"))
            .expect("defined");
        queries.prepare(&def, &grammars).expect("the grammar loads");
    }
    let def = languages
        .get(languages.by_name(language).expect("a built-in language"))
        .expect("defined");
    let set = queries.prepare(&def, &grammars).expect("the grammar loads");
    let setup = InjectionSetup {
        queries: set.clone(),
        resolver: Arc::new(LoadedLanguages {
            languages,
            grammars,
            queries,
        }),
    };
    let job = |text: &Text, version: u64| {
        let mut job = ParseJob::new(def.id, set.grammar().clone(), text.clone(), Version(version));
        job.injections = Some(setup.clone());
        job
    };
    let mut text = Text::from(source);
    let mut parsed = run_parse(job(&text, 0), &CancelToken::never())
        .expect("the parse ends")
        .parsed;
    let layers = parsed.injections.len();
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    let mut times = Vec::with_capacity(KEYS);
    let mut key = 0;
    while key < KEYS {
        // The corpora are ASCII: any byte is a character boundary to type at.
        let at = place(&mut rng, &text.rope().to_string(), lines);
        let typed = (0..KEYS_PER_PLACE).map(|i| (at + i, "x", 0..0));
        let deleted = (0..KEYS_PER_PLACE)
            .rev()
            .map(|i| (at + i, "", at + i..at + i + 1));
        for (at, insert, delete) in typed.chain(deleted) {
            key += 1;
            let mut b = ChangeSet::builder(text.len());
            if delete.is_empty() {
                b.insert(at, insert);
            } else {
                b.replace(delete, insert);
            }
            let changes = b.build();
            let map = Arc::new(TxMap::new(&text, &changes));
            changes.apply(&mut text);
            let mut next = job(&text, key as u64);
            next.previous = Some(parsed);
            next.edits = vec![map];
            let output = run_parse(next, &CancelToken::never()).expect("the parse ends");
            assert_eq!(output.mode, ParseMode::Incremental);
            times.push(output.took);
            parsed = output.parsed;
        }
    }
    times.sort_unstable();
    let mean = times.iter().sum::<Duration>() / KEYS as u32;
    println!(
        "b10 parse: {name}: {} bytes, {layers} injection layers, mean {:.3} ms, p99 {:.3} ms per key",
        text.len(),
        mean.as_secs_f64() * 1e3,
        times[KEYS * 99 / 100].as_secs_f64() * 1e3
    );
    times
}

#[test]
#[ignore = "bench: cargo xtask bench --report B10"]
fn b10_parse_keystroke() {
    let markdown = ["markdown", "markdown.inline", "markdown-rustdoc", "rust"];
    let rust = rust_corpus(200_000);
    let workloads = [
        keystrokes("documented rust, code", "rust", &rust, &markdown, Lines::Code),
        keystrokes("documented rust, docs", "rust", &rust, &markdown, Lines::Docs),
        keystrokes("c", "c", &c_corpus(1_000_000), &[], Lines::Any),
        keystrokes(
            "markdown fences",
            "markdown",
            &fenced_corpus(100_000),
            &markdown,
            Lines::Any,
        ),
        keystrokes(
            "rust in one macro",
            "rust",
            &macro_corpus(100_000),
            &[],
            Lines::Any,
        ),
    ];
    let mean = workloads
        .iter()
        .map(|t| t.iter().sum::<Duration>() / KEYS as u32)
        .max()
        .unwrap_or_default();
    let p99 = workloads
        .iter()
        .map(|t| t[KEYS * 99 / 100])
        .max()
        .unwrap_or_default();
    bench_report("B10", "parse_keystroke", mean.as_secs_f64() * 1e3, "ms");
    bench_report("B10", "parse_keystroke_p99", p99.as_secs_f64() * 1e3, "ms");
}
