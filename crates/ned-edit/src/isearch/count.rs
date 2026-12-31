// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use super::*;

pub(super) struct Counting {
    query: Query,
    version: Version,
    pub(super) cancel: CancelToken,
}

/// Repeats can outpace a large count. Let it finish while the query and text version match.
/// Without saved match starts, a repeat needs a recount to find the new index.
pub(super) fn start_count(cx: &mut Cx<'_>, generation: u64, searcher: Searcher, top: &Frame) {
    let ed = cx.editor();
    let Some(s) = session(ed) else {
        return;
    };
    let (current, version, buffer, bound) = (top.last_match_start(), s.version, s.buffer, s.bound.clone());
    let same = |query: &Query, at: Version| *query == top.query && at == version;
    if let Some(counted) = s.counted.as_ref().filter(|c| same(&c.query, c.version)) {
        let shown = shown_at(counted, current);
        s.count = Some((generation, shown));
        if counted.starts.is_some() {
            echo_prompt(cx);
            return;
        }
    }
    match s.counting.take() {
        // A count cancelled by quit may still be here, but it won't report a result.
        Some(running) if same(&running.query, running.version) && !running.cancel.is_cancelled() => {
            s.counting = Some(running);
            echo_prompt(cx);
            return;
        }
        Some(running) => running.cancel.cancel(),
        None => {}
    }
    let Some(text) = ed.buffers.get(buffer).map(|b| b.text().clone()) else {
        return;
    };
    let query = top.query.clone();
    let scope = bound.unwrap_or(0..text.len());
    if scope.len() <= COUNT_ON_CORE && searcher.pattern().engine() == Engine::Rust {
        match count_matches(&searcher, &text, scope, current, &CancelToken::never()) {
            Ok((count, starts)) => {
                let counted = Counted {
                    query,
                    version,
                    total: count.total,
                    starts,
                };
                counted_matches(cx, generation, counted, count);
            }
            // An engine that gives up leaves the prompt without a count.
            Err(_) => echo_prompt(cx),
        }
        return;
    }
    echo_prompt(cx);
    let cancel = CancelToken::quit_scoped(&cx.services().interrupt.quit);
    if let Some(s) = session(cx.editor()) {
        s.counting = Some(Counting {
            query: query.clone(),
            version,
            cancel: cancel.clone(),
        });
    }
    let job = cx
        .services()
        .cpu
        .run(Prio::Interactive, cancel.clone(), move |tok| {
            count_matches(&searcher, &text, scope, current, tok)
        });
    cx.spawn(TaskScope::Detached, "isearch.count", move |core| {
        Box::pin(async move {
            let result = job.await;
            let _ = core.update(|cx| {
                let Some(s) = session(cx.editor()) else {
                    return;
                };
                if s.counting
                    .take_if(|running| running.cancel.same(&cancel))
                    .is_none()
                    || cancel.is_cancelled()
                {
                    return;
                }
                let Ok(Ok((count, starts))) = result else {
                    return;
                };
                let counted = Counted {
                    query,
                    version,
                    total: count.total,
                    starts,
                };
                counted_matches(cx, generation, counted, count);
            });
        })
    });
}

type Tallied = (Count, Option<Arc<[Pos]>>);

/// Keep all match starts up to [`COUNT_STARTS`], then discard them all.
pub(super) fn count_matches(
    searcher: &Searcher,
    text: &Text,
    scope: Range<Pos>,
    current: Option<Pos>,
    cancel: &CancelToken,
) -> Result<Tallied, SearchError> {
    let (mut total, mut before) = (0, 0);
    let (mut starts, mut kept) = (Vec::new(), true);
    searcher.for_each_bounded(text, scope, cancel, |m| {
        total += 1;
        if current.is_some_and(|c| m.start <= c) {
            before += 1;
        }
        if kept && starts.len() < COUNT_STARTS {
            starts.push(m.start);
        } else if kept {
            kept = false;
            starts = Vec::new();
        }
    })?;
    let count = Count {
        total,
        index: current.map(|_| before),
    };
    Ok((count, kept.then(|| Arc::from(starts))))
}

/// After a repeat, only the total is still valid. Recover the new index from the
/// stored starts or show `?/n`.
fn counted_matches(cx: &mut Cx<'_>, generation: u64, counted: Counted, count: Count) {
    let ed = cx.editor();
    let Some(s) = session(ed) else {
        return;
    };
    if s.version != counted.version {
        return;
    }
    let shown = if s.generation == generation {
        Some(Shown::of(count))
    } else if s.top().query == counted.query {
        Some(shown_at(&counted, s.top().last_match_start()))
    } else {
        None
    };
    if let Some(shown) = shown {
        s.count = Some((s.generation, shown));
    }
    s.counted = Some(counted);
    echo_prompt(cx);
}

fn shown_at(counted: &Counted, current: Option<Pos>) -> Shown {
    counted.at(current).map_or(
        Shown {
            total: counted.total,
            index: None,
        },
        Shown::of,
    )
}
