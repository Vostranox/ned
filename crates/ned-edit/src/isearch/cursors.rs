// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Search from the non-primary cursors with the time left after the primary search.

use super::*;

pub(super) fn other_cursors(sels: &ned_text::SelectionSet) -> OtherCursors {
    if sels.len() < 2 {
        return OtherCursors::default();
    }
    let primary = sels.primary_index();
    let cursors = sels
        .as_slice()
        .iter()
        .enumerate()
        .filter(|&(i, _)| i != primary)
        .map(|(_, s)| OtherCursor {
            point: s.head,
            mark: s.mark,
            backward_limit: s.head,
            matched: None,
            retry_origin: None,
        })
        .collect();
    OtherCursors {
        cursors,
        ..OtherCursors::default()
    }
}

/// A repeat skips the current match. Editing the query lets the same text match again.
pub(super) fn other_origin(cursor: &OtherCursor, step: Option<bool>, forward: bool, text: &Text) -> Pos {
    let Some(m) = &cursor.matched else {
        return cursor.retry_origin.unwrap_or(cursor.point);
    };
    match step {
        Some(true) if m.is_empty() => next_char(text, m.end),
        Some(true) => m.end,
        Some(false) => m.start,
        None if forward => m.start,
        None => cursor.backward_limit,
    }
}

pub(super) fn in_search_order(mut order: Vec<(usize, Pos)>, forward: bool) -> Vec<(usize, Pos)> {
    if forward {
        order.sort_by_key(|&(_, origin)| origin);
    } else {
        order.sort_by_key(|&(_, origin)| std::cmp::Reverse(origin));
    }
    order
}

/// Starting threads can cost more than a short search.
const NEAR: StepLimit = StepLimit {
    bytes: 1 << 20,
    time: Duration::from_millis(5),
};

const MAX_GROUPS: usize = 8;

/// Closer cursors share a thread because starting another costs more than searching the gap.
const MIN_GROUP_SPAN: usize = 1 << 20;

/// Bytes between cancellation checks.
const GROUP_CHUNK: usize = 4 << 20;

/// `failed_from` is set only if the first cursor missed, so all cursors missed.
#[derive(Clone, Debug, Default)]
pub(super) struct Passed {
    pub(super) found: OthersFound,
    pub(super) failed_from: Option<Pos>,
}

/// In search order, a match is also the next cursor's first match if it still lies ahead.
/// A miss applies to every remaining cursor.
pub(super) struct Pass {
    pub(super) bound: Option<Range<Pos>>,
    pub(super) searcher: Searcher,
    pub(super) text: Text,
    pub(super) forward: bool,
    /// Cursor indices and origins in search order.
    pub(super) order: Vec<(usize, Pos)>,
    pub(super) next: usize,
    pub(super) running: Option<Search>,
    /// `Some(None)` is a shared miss. Engine errors leave `None` so later cursors still search.
    pub(super) last: Option<Option<Range<Pos>>>,
    pub(super) passed: Passed,
}

impl Pass {
    pub(super) fn new(searcher: Searcher, text: Text, forward: bool, order: Vec<(usize, Pos)>) -> Pass {
        Pass {
            bound: None,
            searcher,
            text,
            forward,
            order,
            next: 0,
            running: None,
            last: None,
            passed: Passed::default(),
        }
    }

    /// Advances the next cursor if it can reuse the previous result.
    pub(super) fn shares(&mut self) -> bool {
        let (Some(&(i, origin)), Some(last)) = (self.order.get(self.next), &self.last) else {
            return false;
        };
        let holds = match last {
            None => true,
            Some(m) if self.forward => m.start >= origin,
            Some(m) => m.start < origin && m.end <= origin,
        };
        if holds {
            self.passed.found.push((i, last.clone()));
            self.next += 1;
        }
        holds
    }

    pub(super) fn decide(&mut self, found: Result<Option<Range<Pos>>, SearchError>) {
        let Some(&(i, origin)) = self.order.get(self.next) else {
            return;
        };
        if self.next == 0 && matches!(found, Ok(None)) {
            self.passed.failed_from = Some(origin);
        }
        self.passed
            .found
            .push((i, found.as_ref().ok().cloned().flatten()));
        self.last = found.ok();
        self.next += 1;
    }

    pub(super) fn search(&mut self) -> Option<Search> {
        let &(_, origin) = self.order.get(self.next)?;
        Some(self.running.take().unwrap_or_else(|| {
            if let Some(bound) = &self.bound {
                let range = if self.forward {
                    origin..bound.end
                } else {
                    bound.start..origin
                };
                self.searcher
                    .search_within(&self.text, range, direction(self.forward))
            } else {
                self.searcher
                    .search(&self.text, origin, direction(self.forward), false)
            }
        }))
    }

    /// Check the deadline first. Each step searches at least one window.
    /// Returns true when every cursor is decided.
    pub(super) fn on_core(&mut self, deadline: Instant) -> bool {
        loop {
            if self.shares() {
                continue;
            }
            let now = Instant::now();
            if self.next >= self.order.len() {
                return true;
            }
            if now >= deadline {
                return false;
            }
            let Some(mut search) = self.search() else {
                return true;
            };
            let limit = StepLimit {
                time: deadline.saturating_duration_since(now),
                ..StepLimit::KEYSTROKE
            };
            match search.step_interruptible(limit) {
                Ok(Progress::Found(hit)) => self.decide(Ok(Some(hit.range))),
                Ok(Progress::NotFound) => self.decide(Ok(None)),
                Ok(Progress::Pending) => {
                    self.running = Some(search);
                    return false;
                }
                Err(e) => self.decide(Err(e)),
            }
        }
    }

    /// Cancellation can leave cursors undecided.
    pub(super) fn on_pool(self, budget: &CpuBudget, cancel: &CancelToken) -> Passed {
        self.on_pool_apart(budget, cancel, MIN_GROUP_SPAN)
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "a CPU-pool job waits for its groups' scoped threads, never the core or the UI thread"
    )]
    pub(super) fn on_pool_apart(
        mut self,
        budget: &CpuBudget,
        cancel: &CancelToken,
        min_span: usize,
    ) -> Passed {
        while self.shares() {}
        let wanted = if self.forward {
            self.group_starts(min_span, MAX_GROUPS).len()
        } else {
            1
        };
        let permits: Vec<ned_base::CpuPermit> = std::iter::from_fn(|| budget.try_acquire(Prio::Interactive))
            .take(wanted - 1)
            .collect();
        if permits.is_empty() {
            self.alone(budget, cancel);
            return self.passed;
        }
        let starts = self.group_starts(min_span, permits.len() + 1);
        let mut groups: Vec<Pass> = starts
            .iter()
            .enumerate()
            .map(|(g, &start)| {
                let end = starts.get(g + 1).copied().unwrap_or(self.order.len());
                let order = self.order[start..end].to_vec();
                Pass {
                    bound: self.bound.clone(),
                    ..Pass::new(self.searcher.clone(), self.text.clone(), true, order)
                }
            })
            .collect();
        groups[0].running = self.running.take();
        let bounds: Vec<Pos> = starts[1..].iter().map(|&i| self.order[i].1).collect();
        let Some(mut last) = groups.pop() else {
            return self.passed;
        };
        let mut done: Vec<(Pass, bool)> = std::thread::scope(|scope| {
            let threads: Vec<_> = groups
                .into_iter()
                .zip(bounds)
                .zip(permits)
                .map(|((mut group, bound), permit)| {
                    scope.spawn(move || {
                        let reached = group.until(bound, cancel);
                        drop(permit);
                        (group, reached)
                    })
                })
                .collect();
            last.alone(budget, cancel);
            let mut done: Vec<(Pass, bool)> = threads
                .into_iter()
                .map(|thread| {
                    thread
                        .join()
                        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
                })
                .collect();
            // The last group has no bound: it searched to the end, or was cancelled.
            done.push((last, false));
            done
        });
        self.join(&mut done);
        self.passed
    }

    fn group_starts(&self, min_span: usize, groups: usize) -> Vec<usize> {
        let mut starts = vec![self.next];
        let Some(&(_, first)) = self.order.get(self.next) else {
            return starts;
        };
        let span = (self.text.len().saturating_sub(first) / groups.max(1)).max(min_span.max(1));
        let mut from = first;
        for (i, &(_, origin)) in self.order.iter().enumerate().skip(self.next + 1) {
            if starts.len() >= groups {
                break;
            }
            if origin.saturating_sub(from) >= span {
                starts.push(i);
                from = origin;
            }
        }
        starts
    }

    /// True if the group reached `bound` without a match and can reuse the next group's result.
    fn until(&mut self, bound: Pos, cancel: &CancelToken) -> bool {
        loop {
            if self.shares() {
                continue;
            }
            let Some(&(_, origin)) = self.order.get(self.next) else {
                return false;
            };
            let Some(mut search) = self.search() else {
                return false;
            };
            let mut left = bound.saturating_sub(origin);
            let found = loop {
                if cancel.is_cancelled() {
                    return false;
                }
                let chunk = left.min(GROUP_CHUNK);
                let limit = StepLimit {
                    bytes: chunk,
                    time: Duration::MAX,
                };
                match search.step(limit) {
                    Ok(Progress::Found(hit)) => break Ok(Some(hit.range)),
                    Ok(Progress::NotFound) => break Ok(None),
                    Ok(Progress::Pending) if left <= chunk => return true,
                    Ok(Progress::Pending) => left -= chunk,
                    Err(e) => break Err(e),
                }
            };
            self.decide(found);
        }
    }

    fn alone(&mut self, budget: &CpuBudget, cancel: &CancelToken) {
        let first = self.next;
        loop {
            if self.next != first && cancel.is_cancelled() {
                return;
            }
            if self.shares() {
                continue;
            }
            let Some(mut search) = self.search() else {
                return;
            };
            match search.step(NEAR) {
                Ok(Progress::Found(hit)) => {
                    self.decide(Ok(Some(hit.range)));
                    continue;
                }
                Ok(Progress::NotFound) => {
                    self.decide(Ok(None));
                    continue;
                }
                Ok(Progress::Pending) => {}
                Err(e) => {
                    self.decide(Err(e));
                    continue;
                }
            }
            match search.run_in(budget, cancel) {
                Err(SearchError::Cancelled) => return,
                found => self.decide(found.map(|hit| hit.map(|hit| hit.range))),
            }
        }
    }

    /// Work backwards so each group that reached its bound can use the next group's first result.
    fn join(&mut self, done: &mut [(Pass, bool)]) {
        let first = self.next == 0;
        let mut after: Option<(Option<Range<Pos>>, bool)> = None;
        for (group, at_bound) in done.iter_mut().rev() {
            if let (Some((found, _)), true) = (&after, *at_bound) {
                for &(i, _) in &group.order[group.next..] {
                    group.passed.found.push((i, found.clone()));
                }
            }
            let reached = *at_bound && group.next == 0;
            after = match group.passed.found.first() {
                Some((_, found)) => {
                    let failed = group.passed.failed_from.is_some()
                        || (reached && after.as_ref().is_some_and(|&(_, failed)| failed));
                    Some((found.clone(), failed))
                }
                None => None,
            };
        }
        if first && after.as_ref().is_some_and(|&(_, failed)| failed) {
            self.passed.failed_from = self.order.first().map(|&(_, origin)| origin);
        }
        for (group, _) in done.iter_mut() {
            self.passed.found.append(&mut group.passed.found);
        }
    }

    pub(super) fn undecided(&self, retyped: bool) -> Option<Undecided> {
        let order = self.order.get(self.next..).filter(|rest| !rest.is_empty())?;
        Some(Undecided {
            order: order.to_vec(),
            forward: self.forward,
            retyped,
        })
    }
}

/// Runs a multi-cursor search without a session for benchmarks.
pub struct CursorsPass(Pass);

impl CursorsPass {
    pub fn new(searcher: Searcher, text: Text, forward: bool, origins: &[Pos]) -> CursorsPass {
        let order = in_search_order(origins.iter().copied().enumerate().collect(), forward);
        CursorsPass(Pass::new(searcher, text, forward, order))
    }

    /// Returns true when every cursor is decided.
    pub fn on_core(&mut self, deadline: Instant) -> bool {
        self.0.on_core(deadline)
    }

    /// Counts matches from both the core and the pool.
    pub fn on_pool(self, budget: &CpuBudget, cancel: &CancelToken) -> usize {
        let passed = self.0.on_pool(budget, cancel);
        passed.found.iter().filter(|(_, m)| m.is_some()).count()
    }
}

pub(super) fn move_others(cx: &mut Cx<'_>) {
    let Some(text) = search_text(cx.editor()) else {
        return;
    };
    let Some(s) = session(cx.editor()) else {
        return;
    };
    let key = s.key.take().unwrap_or_else(Instant::now);
    let top = s.top();
    if top.others.cursors.is_empty() {
        return;
    }
    let retyped = top.others.query.as_ref() != Some(&top.query);
    let step = top.others.step.filter(|_| !retyped);
    let new_pass = retyped || step.is_some();
    let (order, forward, retyped) = if new_pass {
        let forward = step.unwrap_or(top.forward);
        let origins = top
            .others
            .cursors
            .iter()
            .enumerate()
            .map(|(i, c)| (i, other_origin(c, step, top.forward, &text)))
            .collect();
        (in_search_order(origins, forward), forward, retyped)
    } else {
        // Returning to a frame restarts unfinished searches unless they are still running.
        match &top.others.undecided {
            Some(u) if s.others_pending.is_none() => (u.order.clone(), u.forward, u.retyped),
            _ => return,
        }
    };
    let query = top.query.clone();
    let empty = query.text.is_empty();
    let top = s.top_mut();
    if new_pass {
        top.others.hits = 0;
    }
    top.others.query = Some(query);
    top.others.step = None;
    top.others.undecided = None;
    if let Some(running) = s.others_pending.take() {
        running.cancel.cancel();
    }
    s.others_epoch = next_generation();
    let searcher = if empty { None } else { s.searcher().ok() };
    let Some(searcher) = searcher else {
        let top = s.top_mut();
        for cursor in &mut top.others.cursors {
            cursor.retry_match(top.forward);
        }
        return;
    };
    let mut pass = Pass::new(searcher, text, forward, order);
    if let Some(bound) = &s.bound {
        pass.bound = Some(bound.clone());
        for (_, p) in &mut pass.order {
            *p = (*p).clamp(bound.start, bound.end);
        }
    }
    let first = pass.order.first().map(|&(_, origin)| origin);
    if first.is_some_and(|from| {
        s.others_memo.fails(
            &pass.text,
            pass.searcher.pattern(),
            from,
            direction(forward),
            false,
        )
    }) {
        pass.last = Some(None);
    }
    let done = pass.on_core(key + StepLimit::KEYSTROKE.time);
    s.show_moved = step.is_some();
    apply_others(s, std::mem::take(&mut pass.passed.found), retyped);
    if let Some(from) = pass.passed.failed_from.take() {
        s.others_memo.record(
            &pass.text,
            pass.searcher.pattern(),
            from,
            direction(forward),
            false,
        );
    }
    if !done {
        s.top_mut().others.undecided = pass.undecided(retyped);
        others_on_pool(cx, pass, retyped);
    }
}

pub(super) fn apply_others(s: &mut Session, found: OthersFound, retyped: bool) {
    let forward = s.top().forward;
    let mut moved = 0;
    for (i, m) in found {
        let m = m.filter(|m| s.admits(m));
        let Some(cursor) = s.top_mut().others.cursors.get_mut(i) else {
            continue;
        };
        match m {
            // A forward repeat at the end of the search range can only
            // rediscover the same empty match. It did not advance.
            Some(m) if !retyped && cursor.matched.as_ref() == Some(&m) => {}
            Some(m) => {
                if forward {
                    // Turning around can revisit this match.
                    cursor.backward_limit = m.end;
                } else if !retyped {
                    // Only a successful repeat advances the limit. A missed
                    // repeat keeps the old hit available for further typing.
                    cursor.backward_limit = cursor.matched.as_ref().map_or(cursor.point, |old| old.start);
                }
                cursor.point = if forward { m.end } else { m.start };
                cursor.matched = Some(m);
                cursor.retry_origin = None;
                moved += 1;
            }
            None if retyped => cursor.retry_match(forward),
            None => {}
        }
    }
    s.top_mut().others.hits += moved;
}

pub(super) fn others_on_pool(cx: &mut Cx<'_>, pass: Pass, retyped: bool) {
    let cancel = CancelToken::quit_scoped(&cx.services().interrupt.quit);
    let pool = &cx.services().cpu;
    let budget = pool.budget();
    let job = pool.run(Prio::Interactive, cancel.clone(), move |tok| {
        pass.on_pool(&budget, tok)
    });
    let result = async move { job.await.unwrap_or_default() }.boxed().shared();
    let Some(s) = session(cx.editor()) else {
        return;
    };
    let (epoch, version) = (s.others_epoch, s.version);
    s.others_pending = Some(OthersPending {
        epoch,
        version,
        retyped,
        cancel,
        result: result.clone(),
    });
    cx.spawn(TaskScope::Detached, "isearch.others", move |core| {
        Box::pin(async move {
            let passed = result.await;
            // The editor is never borrowed here: the task runs between the loop's turns.
            let _ = core.update(|cx| others_settled(cx, epoch, passed));
        })
    });
}

/// If the text changed, the cursors search again on the next key.
pub(super) fn others_settled(cx: &mut Cx<'_>, epoch: u64, passed: Passed) {
    follow_edits(cx);
    let text = search_text(cx.editor());
    let Some(s) = session(cx.editor()) else {
        return;
    };
    let Some(pending) = s.others_pending.take_if(|p| p.epoch == epoch) else {
        return;
    };
    if pending.version == s.version {
        apply_others(s, passed.found, pending.retyped);
        s.top_mut().others.undecided = None;
        let forward = s.top().forward;
        if let (Some(from), Some(text), Ok(searcher)) = (passed.failed_from, text, s.searcher()) {
            s.others_memo
                .record(&text, searcher.pattern(), from, direction(forward), false);
        }
    } else {
        s.top_mut().others.query = None;
        s.top_mut().others.hits = 0;
        s.top_mut().others.undecided = None;
    }
    update_pending_map(cx);
    show_others(cx.editor());
    echo_prompt(cx);
}

pub(super) fn show_others(ed: &mut Editor) {
    let Some(s) = session(ed) else {
        return;
    };
    let top = s.top();
    if top.others.cursors.is_empty() {
        return;
    }
    let (view, buffer, version) = (s.view, s.buffer, s.version);
    let matches = top.others.matches();
    let others: Vec<Selection> = top
        .others
        .cursors
        .iter()
        .map(|c| Selection {
            head: c.point,
            mark: c.mark,
            goal: None,
        })
        .collect();
    ed.flush(buffer);
    if let Some(v) = ed.views.get_mut(view).filter(|v| v.buffer == buffer) {
        let mut snapshot = v.sels.snapshot();
        let primary = *v.sels.primary();
        snapshot.sels = std::iter::once(primary).chain(others).collect();
        snapshot.primary = 0;
        v.sels.restore(&snapshot);
    }
    let epoch = highlight_epoch(ed);
    if let Some(b) = ed.buffers.get_mut(buffer) {
        b.ext.insert(OtherMatches {
            view,
            matches,
            version,
        });
        if let Some(hl) = b.ext.get_mut::<MatchHighlight>() {
            hl.epoch = epoch;
        }
    }
}
