// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a bench stops at its first broken expectation")]

use std::fmt::Write as _;
use std::hint::black_box;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ned_base::budget::bench_report;
use ned_base::{CancelToken, Version};
use ned_lang::grammar::dynamic::LocalRunner;
use ned_lang::parse::InjectionSetup;
use ned_lang::query::QueryFiles;
use ned_lang::{
    GrammarConfig, Grammars, Highlighter, Languages, LoadedLanguages, ParseJob, Parsed, Queries, QuerySet,
    run_parse,
};
use ned_text::{ChangeSet, Text, TxMap};

const POSITIONS: usize = 200;
const VIEWPORT_LINES: u32 = 80;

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
                 write!(f, \"{{}} {{:?}}\", self.name, self.map.get(&{n}))\n    }}\n}}\n\n\
                 #[derive(Clone, Debug, PartialEq)]\npub struct Item{n} {{\n    name: String,\n    \
                 map: HashMap<u32, Vec<&'static str>>,\n}}\n"
            );
        }
    }
    out
}

fn c_corpus(bytes: usize) -> String {
    let mut out = String::from("#include <stdio.h>\n#include <stdlib.h>\n#define MAX_ITEMS 64\n\n");
    let mut n = 0;
    while out.len() < bytes {
        n += 1;
        let _ = writeln!(
            out,
            "/* Item {n}: walks the list and sums the values that pass the filter.\n   Returns -1 on error. */\n\
             struct item_{n} {{\n  int value;\n  const char *name;\n  struct item_{n} *next;\n}};\n\n\
             #if defined(HAVE_ITEM_{n}) && MAX_ITEMS > {n}\nstatic int\nsum_{n} (struct item_{n} *list, int limit)\n{{\n  \
             int total = 0;\n  for (struct item_{n} *it = list; it != NULL && limit-- > 0; it = it->next)\n    {{\n      \
             if (it->value < 0)\n        return -1; // a negative value is an error\n      total += it->value * {n};\n    }}\n  \
             printf (\"item %d: %s\\n\", total, list ? list->name : \"none\");\n  return total;\n}}\n#endif\n"
        );
    }
    out
}

/// Nested loops make the HLSL queries walk ancestors to check field accesses and intrinsics.
fn hlsl_corpus(bytes: usize) -> String {
    let mut out = String::from("#define MAX_LIGHTS 16\n#include \"common.hlsli\"\n\n");
    let mut n = 0;
    while out.len() < bytes {
        n += 1;
        let _ = writeln!(
            out,
            "struct Light{n}\n{{\n    float3 position : POSITION;\n    float3 color : COLOR0;\n    uint flags;\n}};\n\n\
             // Shades one pixel with light {n}.\nfloat4 shade{n}(PSInput input, Light{n} light) : SV_Target\n{{\n    \
             float4 acc = float4(0, 0, 0, 0);\n    for (int i = 0; i < MAX_LIGHTS; ++i)\n    {{\n        \
             if (input.uv.x > 0.5f)\n        {{\n            for (int j = 0; j < 4; ++j)\n            {{\n                \
             if (light.flags & (1u << j))\n                {{\n                    \
             acc.xyz += light.color.rgb * saturate(dot(input.normal.xyz, light.position.xyz)) * input.uv.y;\n                    \
             acc.w = max(acc.w, input.position.z * light.color.r);\n                }}\n            }}\n        }}\n    }}\n    \
             return acc * gAlbedo.Sample(gSampler, input.uv);\n}}\n"
        );
    }
    out
}

fn go_corpus(bytes: usize) -> String {
    let mut out = String::from(
        "// Package items keeps items.\npackage items\n\nimport (\n\t\"fmt\"\n\t\"strings\"\n)\n\n",
    );
    let mut n = 0;
    while out.len() < bytes {
        n += 1;
        let _ = writeln!(
            out,
            "// Item{n} is the item number {n}.\n// It holds a name and its values.\ntype Item{n} struct {{\n\t\
             Name   string\n\tValues []int\n}}\n\n// Sum{n} adds the values of the item\n// that pass the filter.\n\
             func (it *Item{n}) Sum{n}(limit int) (int, error) {{\n\ttotal := 0\n\tfor i, v := range it.Values {{\n\t\t\
             if i >= limit {{\n\t\t\tbreak\n\t\t}}\n\t\ttotal += v * {n}\n\t}}\n\tif total < 0 {{\n\t\t\
             return 0, fmt.Errorf(\"item %d: negative total %d\", {n}, total)\n\t}}\n\t\
             fmt.Println(strings.ToUpper(it.Name), total)\n\treturn total, nil\n}}\n"
        );
    }
    out
}

fn markdown_corpus(bytes: usize) -> String {
    let mut out = String::from("# Notes\n\n");
    let mut n = 0;
    while out.len() < bytes {
        n += 1;
        let _ = writeln!(
            out,
            "## Section {n}\n\nSome *emphasis*, some **strong** text, `code` and [a link](https://example.org/{n}).\n\
             A second line of the paragraph with more words in it.\n\n- first item\n- [x] done item {n}\n\
             - [ ] open item\n\n> A quoted line {n}.\n\n```rust\nfn section_{n}(x: u32) -> u32 {{\n    \
             let v = vec![x, {n}];\n    println!(\"{{}}\", v[0]);\n    v[0] * 2\n}}\n```\n\n```toml\n[section]\n\
             number = {n}\nname = \"s{n}\"\n```\n"
        );
    }
    out
}

fn python_corpus(bytes: usize) -> String {
    let mut out = String::from("import os\nfrom dataclasses import dataclass\n\n");
    let mut n = 0;
    while out.len() < bytes {
        n += 1;
        let _ = writeln!(
            out,
            "@dataclass\nclass Item{n}:\n    \"\"\"Item number {n}, with its values.\"\"\"\n\n    name: str\n    \
             values: list[int]\n\n    def total(self, limit: int = 10) -> int:\n        \
             \"\"\"Sums the first values.\"\"\"\n        kept = [v * {n} for v in self.values[:limit] if v > 0]\n        \
             print(f\"item {{self.name}}: {{sum(kept)}}\")  # report\n        return sum(kept) if kept else None\n"
        );
    }
    out
}

fn in_macro(source: &str) -> String {
    format!("cfg_if::cfg_if! {{\n    if #[cfg(feature = \"full\")] {{\n{source}\n    }}\n}}\n")
}

struct Workload {
    name: &'static str,
    text: Text,
    parsed: Parsed,
    queries: Arc<QuerySet>,
    /// One-key transactions typed in each viewport since the parse.
    pending: usize,
}

fn workload(name: &'static str, language: &str, source: &str, prepared: &[&str]) -> Workload {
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
    let text = Text::from(source);
    let mut job = ParseJob::new(def.id, set.grammar().clone(), text.clone(), Version(1));
    job.injections = Some(InjectionSetup {
        queries: set.clone(),
        resolver: Arc::new(LoadedLanguages {
            languages,
            grammars,
            queries,
        }),
    });
    let parsed = run_parse(job, &CancelToken::never())
        .expect("the parse ends")
        .parsed;
    Workload {
        name,
        text,
        parsed,
        queries: set,
        pending: 0,
    }
}

fn typing(text: &Text, at: usize, count: usize) -> Vec<TxMap> {
    let mut text = text.clone();
    let mut maps = Vec::with_capacity(count);
    for i in 0..count {
        let mut b = ChangeSet::builder(text.len());
        b.insert(at + i, "x");
        let changes = b.build();
        maps.push(TxMap::new(&text, &changes));
        changes.apply(&mut text);
    }
    maps
}

fn viewports(w: &Workload) -> (Duration, Duration) {
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    let mut highlighter = Highlighter::new();
    let mut out = Vec::new();
    let lines = w.text.line_count();
    // Warm the cursor and the scratch memory once, as a running editor has.
    highlighter.highlight_viewport(&w.parsed, &w.queries, &[] as &[TxMap], 0..1000, &mut out);
    let mut times = Vec::with_capacity(POSITIONS);
    let mut spans = 0;
    for _ in 0..POSITIONS {
        let top = u32::try_from(rng.below((lines - VIEWPORT_LINES) as usize)).unwrap_or(0);
        let range = w.text.line_range(top).start..w.text.line_range(top + VIEWPORT_LINES - 1).end;
        // The corpora are ASCII: any byte is a character boundary to type at.
        let maps = typing(&w.text, range.start + rng.below(range.len()), w.pending);
        let now = range.start..range.end + w.pending;
        let start = Instant::now();
        highlighter.highlight_viewport(&w.parsed, &w.queries, &maps, now, &mut out);
        times.push(start.elapsed());
        spans += out.len();
        black_box(&out);
    }
    times.sort_unstable();
    let mean = times.iter().sum::<Duration>() / POSITIONS as u32;
    let p99 = times[POSITIONS * 99 / 100];
    println!(
        "b10: {}: {} bytes, {} injection layers, {} pending, {} spans per viewport, mean {:.3} ms, p99 {:.3} ms",
        w.name,
        w.text.len(),
        w.parsed.injections.len(),
        w.pending,
        spans / POSITIONS,
        mean.as_secs_f64() * 1e3,
        p99.as_secs_f64() * 1e3
    );
    (mean, p99)
}

#[test]
#[ignore = "bench: cargo xtask bench --report B10"]
fn b10_viewport_highlight() {
    let markdown = ["markdown", "markdown.inline", "markdown-rustdoc", "rust", "toml"];
    let rust = || workload("rust", "rust", &rust_corpus(200_000), &markdown);
    let workloads = [
        rust(),
        Workload {
            name: "rust, 10 pending",
            pending: 10,
            ..rust()
        },
        Workload {
            name: "rust, 30 pending",
            pending: 30,
            ..rust()
        },
        workload("c", "c", &c_corpus(1_000_000), &[]),
        workload("hlsl", "hlsl", &hlsl_corpus(200_000), &[]),
        workload("go", "go", &go_corpus(200_000), &markdown),
        workload("markdown", "markdown", &markdown_corpus(100_000), &markdown),
        workload("python", "python", &python_corpus(200_000), &[]),
        workload(
            "rust in a macro",
            "rust",
            &in_macro(&rust_corpus(100_000)),
            &markdown,
        ),
    ];
    let (mut mean, mut p99) = (Duration::ZERO, Duration::ZERO);
    for w in &workloads {
        let (m, p) = viewports(w);
        mean = mean.max(m);
        p99 = p99.max(p);
    }
    bench_report("B10", "viewport_highlight", mean.as_secs_f64() * 1e3, "ms");
    bench_report("B10", "viewport_highlight_p99", p99.as_secs_f64() * 1e3, "ms");
}

/// The bytes a view of 60 rows wrapped at 100 columns shows of a minified line.
const LONG_LINE_SHOWN: usize = 60 * 100;

#[test]
#[ignore = "bench: cargo xtask bench --report B10"]
fn b10_viewport_highlight_long_line() {
    let mut line = String::from("[");
    for n in 0.. {
        if line.len() >= 4 << 20 {
            break;
        }
        let _ = write!(
            line,
            "{{\"id\":{n},\"name\":\"item {n}\",\"ok\":true,\"tags\":[\"a\",null,{}.5]}},",
            n % 97
        );
    }
    line.push_str("{}]\n");
    let w = workload("json, one 4 MiB line", "json", &line, &[]);
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    let mut highlighter = Highlighter::new();
    let mut out = Vec::new();
    highlighter.highlight_viewport(&w.parsed, &w.queries, &[] as &[TxMap], 0..1000, &mut out);
    let mut times = Vec::with_capacity(POSITIONS);
    let mut spans = 0;
    for _ in 0..POSITIONS {
        // The corpus is ASCII: any byte starts a row.
        let start = rng.below(w.text.len() - LONG_LINE_SHOWN);
        let at = Instant::now();
        highlighter.highlight_viewport(
            &w.parsed,
            &w.queries,
            &[] as &[TxMap],
            start..start + LONG_LINE_SHOWN,
            &mut out,
        );
        times.push(at.elapsed());
        spans += out.len();
        black_box(&out);
    }
    times.sort_unstable();
    let mean = times.iter().sum::<Duration>() / POSITIONS as u32;
    let p99 = times[POSITIONS * 99 / 100];
    println!(
        "b10: {}: {} spans per view, mean {:.3} ms, p99 {:.3} ms",
        w.name,
        spans / POSITIONS,
        mean.as_secs_f64() * 1e3,
        p99.as_secs_f64() * 1e3
    );
    bench_report(
        "B10",
        "viewport_highlight_long_line",
        mean.as_secs_f64() * 1e3,
        "ms",
    );
    bench_report(
        "B10",
        "viewport_highlight_long_line_p99",
        p99.as_secs_f64() * 1e3,
        "ms",
    );
}
