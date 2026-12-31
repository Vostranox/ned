// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a test stops at its first broken expectation"
)]

use std::future::Future;
use std::pin::pin;
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};
use std::time::Duration;

use ned_base::{CancelToken, CpuPool, PoolConfig};
use ned_search::buffer::{Direction, Progress, SearchError, Searcher, StepLimit, count};
use ned_search::regex::{CaseMode, Context as SearchContext, Pattern, Syntax};
use ned_text::Text;

struct Unpark(Thread);

impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

fn block_on<F: Future>(future: F) -> F::Output {
    let waker = Waker::from(Arc::new(Unpark(thread::current())));
    let mut cx = Context::from_waker(&waker);
    let mut future = pin!(future);
    loop {
        if let Poll::Ready(out) = future.as_mut().poll(&mut cx) {
            return out;
        }
        thread::park_timeout(Duration::from_millis(10));
    }
}

fn big_text() -> Text {
    let line = "(defun buffer-name () (let ((buf (current-buffer))) buf))\n";
    Text::from(line.repeat((24 << 20) / line.len()).as_str())
}

#[test]
fn the_next_key_cancels_the_continuation() {
    let text = big_text();
    let pattern = Pattern::compile(
        r"(\w+)\s+\1zz",
        Syntax::Ned,
        CaseMode::Exact,
        SearchContext::Buffer,
    )
    .unwrap();
    let search = Searcher::new(&pattern)
        .unwrap()
        .search(&text, 0, Direction::Forward, false);
    let pool = CpuPool::new(PoolConfig::small());
    let token = CancelToken::detached();
    let job = search.continue_on(&pool, token.clone());
    token.cancel();
    assert_eq!(block_on(job), Err(SearchError::Cancelled));
    let cancelled = CancelToken::detached();
    cancelled.cancel();
    let counted = count(
        &Searcher::new(&Pattern::literal("buf", CaseMode::Exact)).unwrap(),
        &text,
        None,
        &cancelled,
    );
    assert_eq!(counted, Err(SearchError::Cancelled));
}

#[test]
fn a_match_found_on_the_pool_is_the_one_a_whole_search_finds() {
    let mut text = "x".repeat(10 << 20);
    text.push_str("\nfoo  bar\n");
    let text = Text::from(text.as_str());
    let searcher = Searcher::new(&Pattern::isearch("foo bar", true, CaseMode::Smart)).unwrap();
    let mut search = searcher.search(&text, 0, Direction::Forward, false);
    assert_eq!(search.step(StepLimit::KEYSTROKE).unwrap(), Progress::Pending);
    let pool = CpuPool::new(PoolConfig::small());
    let hit = block_on(search.continue_on(&pool, CancelToken::detached()))
        .unwrap()
        .unwrap();
    assert_eq!(hit.range, (10 << 20) + 1..(10 << 20) + 9);
}
