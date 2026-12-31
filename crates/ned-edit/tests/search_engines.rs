// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `BUFFER` must match the text used to record the Emacs vectors in `isearch_qr.txt`.

#![allow(clippy::unwrap_used, reason = "a test stops at its first broken expectation")]

use std::future::Future;
use std::pin::pin;
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};
use std::time::Instant;

use ned_base::{CancelToken, CpuPool, PoolConfig};
use ned_text::Text;

#[path = "../../ned-search/tests/support/replace_oracle.rs"]
mod replace_oracle;

const BUFFER: &str = "Foo foo FOO fOO foo_bar foobar\n(defun buffer-name ()\n  (let ((buf (current-buffer)))\n    \
                      buf))\nmake-string make_string MAKE STRING\nfoo  x  bar | foo\nbar\n";

fn oracle() -> &'static str {
    include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/data/oracles/regex/flavor/isearch_qr.txt"
    ))
}

#[expect(
    clippy::disallowed_methods,
    reason = "the test thread, no core, waits for the CPU pool"
)]
fn block_on<F: Future>(f: F) -> F::Output {
    struct Unpark(Thread);
    impl Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }
    let waker = Waker::from(Arc::new(Unpark(thread::current())));
    let mut cx = Context::from_waker(&waker);
    let mut f = pin!(f);
    loop {
        if let Poll::Ready(out) = f.as_mut().poll(&mut cx) {
            return out;
        }
        thread::park();
    }
}

mod isearch {
    use ned_edit::isearch::{Case, Outcome, Query, step};
    use ned_search::buffer::FailMemo;
    use ned_search::regex::Syntax;

    use super::*;

    fn query(text: &str) -> Query {
        Query {
            text: text.to_owned(),
            regexp: false,
            case: Case::Smart,
            lax: true,
            syntax: Syntax::Ned,
        }
    }

    /// The Emacs vectors use character offsets. Search returns byte offsets.
    fn char_spans(text: &str, q: &Query) -> String {
        let t = Text::from(text);
        let searcher = q.searcher().unwrap();
        let mut spans = Vec::new();
        searcher
            .for_each(&t, 0..t.len() + 1, &CancelToken::never(), |m| {
                let at = |b: usize| text[..b].chars().count();
                spans.push(format!("{}-{}", at(m.start), at(m.end)));
            })
            .unwrap();
        spans.join(",")
    }

    #[test]
    fn lax_spaces_and_smart_case_match_emacs() {
        let oracle = oracle();
        let mut checked = 0;
        for line in oracle.lines().filter(|l| l.starts_with("LAX\t")) {
            let mut fields = line.split('\t').skip(1);
            let (typed, want) = (fields.next().unwrap(), fields.next().unwrap());
            assert_eq!(char_spans(BUFFER, &query(typed)), want, "isearch {typed:?}");
            checked += 1;
        }
        assert_eq!(checked, 9, "the oracle's nine lax searches");
    }

    #[test]
    fn a_search_the_key_cannot_decide_goes_on_on_the_cpu_pool() {
        let mut big = "lorem ipsum dolor sit amet\n".repeat((16 << 20) / 27);
        let needle_at = big.len();
        big.push_str("needle\n");
        let text = Text::from(big.as_str());
        let searcher = query("needle").searcher().unwrap();
        let key = Instant::now();
        let outcome = step(&searcher, &FailMemo::default(), &text, 0, true, key).unwrap();
        let Outcome::Pending(rest) = outcome else {
            panic!("16 MiB is more than one key's 4 MiB");
        };
        let pool = CpuPool::new(PoolConfig::small());
        let hit = block_on(rest.continue_on(&pool, CancelToken::never())).unwrap();
        assert_eq!(hit.map(|h| h.range), Some(needle_at..needle_at + 6));
    }
}

mod replace {
    use ned_edit::replace::{Replacer, replace_all};
    use ned_search::regex::template::TemplateSyntax;
    use ned_search::regex::{CaseMode, Context, Pattern, Syntax};

    use super::*;

    fn replaced(from: &str, to: &str, regexp: bool) -> String {
        let pattern = if regexp {
            Pattern::compile(from, Syntax::Emacs, CaseMode::Smart, Context::Buffer).unwrap()
        } else {
            Pattern::literal(from, CaseMode::Smart)
        };
        let replacer = Replacer::new(pattern, to, regexp, TemplateSyntax::Emacs).unwrap();
        let mut text = Text::from(BUFFER);
        let replaced = replace_all(&replacer, &text, 0..text.len(), 0, &CancelToken::never()).unwrap();
        replaced.changes.apply(&mut text);
        text.slice(0..text.len()).to_cow().into_owned()
    }

    #[test]
    fn casing_and_templates_match_emacs() {
        replace_oracle::check(oracle(), replaced);
    }
}

mod occur {
    use ned_edit::results::{BatchLimit, collect};
    use ned_search::buffer::Searcher;
    use ned_search::regex::{CaseMode, Context, Pattern, Syntax};

    use super::*;

    #[test]
    fn batches_add_up_to_one_pass() {
        let source: String = (0..500)
            .map(|i| format!("line {i} {}\n", if i % 7 == 0 { "hit hit" } else { "miss" }))
            .collect();
        let text = Text::from(source.as_str());
        let pattern = Pattern::compile("hit", Syntax::Ned, CaseMode::Smart, Context::Buffer).unwrap();
        let searcher = Searcher::new(&pattern).unwrap();
        let never = CancelToken::never();
        let (all, _) = collect(
            &searcher,
            &text,
            0..text.len() + 1,
            BatchLimit::lines(usize::MAX),
            &never,
        )
        .unwrap();
        let mut batched = Vec::new();
        let mut from = 0;
        while from <= text.len() {
            let (lines, next) = collect(
                &searcher,
                &text,
                from..text.len() + 1,
                BatchLimit::lines(5),
                &never,
            )
            .unwrap();
            batched.extend(lines);
            from = next.max(from + 1);
        }
        assert_eq!(batched, all);
        assert_eq!(all.len(), 72);
        assert!(
            all.iter().all(|l| l.matches.len() == 2),
            "both hits of a line share it"
        );
    }
}

mod avy {
    use ned_edit::labels::{KEYS, labels};

    #[test]
    fn labels_are_distinct_and_prefix_free_at_any_count() {
        let keys: Vec<char> = KEYS.chars().collect();
        for n in [1, 2, 15, 16, 17, 31, 40, 255, 256, 257, 1000] {
            let all = labels(n, &keys);
            assert_eq!(all.len(), n);
            for (i, a) in all.iter().enumerate() {
                for b in &all[i + 1..] {
                    assert!(
                        !a.starts_with(b.as_str()) && !b.starts_with(a.as_str()),
                        "{a} and {b} for {n}"
                    );
                }
            }
        }
    }
}
