// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

use super::*;
use crate::insert::literal_char;
use ned_core::command::StaticPlace;
use ned_core::keymap::resolve::undefined_text;
use ned_core::kill::import_clipboard;
use ned_core::prompt::buffer::in_secret;

pub(super) fn push(cx: &mut Cx<'_>, mut frame: Frame) {
    frame.then_wrap = false;
    frame.clear_toggle_origins();
    if let Some(s) = session(cx.editor()) {
        s.note = None;
        s.show_moved = false;
        s.yanked = false;
        s.push(frame);
    }
}

/// Follows edits and cancels any pending search before returning the frame.
pub(super) fn current(cx: &mut Cx<'_>) -> Result<Frame, CmdError> {
    follow_edits(cx);
    cancel_pending(cx);
    session(cx.editor())
        .map(|s| s.top().clone())
        .ok_or_else(not_searching)
}

/// Search from the match's start so it can grow. Backward matches may grow
/// past the starting point and barrier only for yanked text.
pub(super) fn extend(cx: &mut Cx<'_>, more: &str, key: Instant, yank: bool) -> CmdResult {
    let wrap = session(cx.editor()).is_some_and(|s| s.select_match);
    add(cx, more, key, yank, wrap)?;
    show(cx);
    Ok(())
}

/// A longer literal still fails in the same range. Extending a regexp can change its meaning.
pub(super) fn add(cx: &mut Cx<'_>, more: &str, key: Instant, yank: bool, then_wrap: bool) -> CmdResult {
    let prev = current(cx)?;
    let mut frame = prev.clone();
    frame.query.text.push_str(more);
    push(cx, frame);
    if let Some(s) = session(cx.editor()) {
        s.top_mut().then_wrap = then_wrap;
    }
    if !prev.success() && !prev.query.regexp {
        if let Some(s) = session(cx.editor()) {
            s.top_mut().found = Found::No;
        }
        wrap_failing(cx, key);
    } else if prev.forward {
        search(cx, prev.other_end.unwrap_or(prev.point), key);
    } else if let Some(end) = looking_at(cx, prev.point, yank) {
        grow_backward(cx, end);
    } else {
        let origin = backward_origin(cx, &prev);
        search(cx, origin, key);
    }
    Ok(())
}

fn backward_origin(cx: &mut Cx<'_>, prev: &Frame) -> Pos {
    let ed = cx.editor();
    let Some(other) = prev.other_end else {
        return prev.point;
    };
    let opoint = session(ed).map_or(other, |s| s.opoint);
    let after = search_text(ed).map_or(other, |text| next_char(&text, other));
    after.min(opoint).min(prev.barrier).max(prev.point)
}

fn looking_at(cx: &mut Cx<'_>, at: Pos, yank: bool) -> Option<Pos> {
    let text = search_text(cx.editor())?;
    let s = session(cx.editor())?;
    let searcher = s.searcher().ok()?;
    let limit = s.opoint.min(s.top().barrier);
    let m = if let Some(bound) = &s.bound {
        if at < bound.start || at > bound.end {
            return None;
        }
        match bounded_step(&searcher, &s.memo, &text, (at, true), bound, Instant::now()).ok()? {
            Outcome::Found(hit) if hit.range.start == at => hit.range,
            _ => return None,
        }
    } else {
        match_at(&searcher, &text, at).ok()??
    };
    (yank || m.end <= limit).then_some(m.end)
}

/// One forward search window suffices. A match at `at` must be the first hit.
pub fn match_at(searcher: &Searcher, text: &Text, at: Pos) -> Result<Option<Range<Pos>>, SearchError> {
    let mut search = searcher.search(text, at, Direction::Forward, false);
    let one_window = StepLimit {
        bytes: 1,
        time: Duration::ZERO,
    };
    Ok(match search.step(one_window)? {
        Progress::Found(hit) if hit.range.start == at => Some(hit.range),
        _ => None,
    })
}

fn grow_backward(cx: &mut Cx<'_>, end: Pos) {
    if let Some(s) = session(cx.editor()) {
        let top = s.top_mut();
        top.found = Found::Yes;
        top.error = None;
        top.other_end = Some(end);
    }
}

fn printing_char(cx: &mut Cx<'_>, inv: &Invocation, args: &Args) -> CmdResult {
    let key = Instant::now();
    let typed = typed_text(inv, args)
        .ok_or_else(|| CmdError::user("isearch.printing_char runs from a printable key"))?;
    extend(cx, &typed, key, false)
}

fn typed_text(inv: &Invocation, args: &Args) -> Option<String> {
    match args.get(0) {
        Some(ArgValue::Text(text) | ArgValue::Value(Value::Str(text))) => Some(text.to_string()),
        _ => inv
            .keys
            .keys()
            .last()
            .copied()
            .filter(Key::is_printable)
            .and_then(char_of)
            .map(String::from),
    }
}

pub(super) fn repeat(cx: &mut Cx<'_>, forward: bool) -> CmdResult {
    let key = Instant::now();
    let prev = current(cx)?;
    let mut frame = prev.clone();
    frame.barrier = prev.point;
    let select = session(cx.editor()).is_some_and(|s| s.select_match);
    // With `search.select_match`, a repeat starts beyond the current hit even on a turn.
    if select || frame.forward == forward {
        frame.others.step = Some(forward);
    } else {
        frame.others.query = None;
    }
    if frame.forward != forward {
        if select
            && frame.found == Found::Yes
            && let Some(other) = &mut frame.other_end
        {
            std::mem::swap(&mut frame.point, other);
        }
        frame.forward = forward;
        frame.found = Found::Yes;
    } else if frame.query.text.is_empty() {
        let ring = rings(cx);
        match ring.of(frame.query.regexp).front() {
            Some(newest) => frame.query.text = newest.to_string(),
            None => frame.error = Some(Arc::from("No previous search string")),
        }
    } else if frame.found == Found::No {
        frame.wrapped = true;
        frame.point = buffer_end(cx, !forward);
    }
    let from = advance_empty(cx, &frame).filter(|_| !frame.query.text.is_empty());
    let empty = frame.query.text.is_empty();
    push(cx, frame);
    if select && let Some(s) = session(cx.editor()) {
        s.top_mut().then_wrap = true;
    }
    match from {
        Some(from) => search(cx, from, key),
        None if empty => {}
        None => {
            if let Some(s) = session(cx.editor()) {
                s.top_mut().found = Found::No;
            }
            wrap_failing(cx, key);
        }
    }
    show(cx);
    Ok(())
}

/// Move one character past an empty match so a repeat can't find it again.
fn advance_empty(cx: &mut Cx<'_>, frame: &Frame) -> Option<Pos> {
    if frame.found != Found::Yes || frame.other_end != Some(frame.point) {
        return Some(frame.point);
    }
    let text = search_text(cx.editor())?;
    past_empty(&text, frame.point, frame.forward)
}

pub(super) fn past_empty(text: &Text, point: Pos, forward: bool) -> Option<Pos> {
    match (forward, point) {
        (true, p) if p >= text.len() => None,
        (false, 0) => None,
        (true, p) => Some(next_char(text, p)),
        (false, p) => Some(text.floor_char_boundary(p - 1)),
    }
}

pub(crate) fn next_char(text: &Text, p: Pos) -> Pos {
    char_at(text, p).map_or(text.len(), |c| p + c.len_utf8())
}

pub(crate) fn char_at(text: &Text, p: Pos) -> Option<char> {
    let end = text.floor_char_boundary((p + 4).min(text.len()));
    text.get_slice(p..end.max(p))?.to_cow().chars().next()
}

pub(super) fn buffer_end(cx: &mut Cx<'_>, at_end: bool) -> Pos {
    if let Some(bound) = session(cx.editor()).and_then(|s| s.bound.clone()) {
        return if at_end { bound.end } else { bound.start };
    }
    match search_text(cx.editor()) {
        Some(text) if at_end => text.len(),
        _ => 0,
    }
}

/// Wait for the pending match so the command acts at its position.
fn after_settling(core: AsyncCx, f: fn(&mut Cx<'_>) -> CmdResult) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        settled(&core).await?;
        core.update(f)?
    })
}

fn repeat_forward(core: AsyncCx, _inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    after_settling(core, |cx| repeat(cx, true))
}

fn repeat_backward(core: AsyncCx, _inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    after_settling(core, |cx| repeat(cx, false))
}

fn next_match(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    repeat_match(core, inv, false)
}

fn previous_match(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    repeat_match(core, inv, true)
}

fn repeat_match(core: AsyncCx, inv: Invocation, reverse: bool) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        core.update(|cx| {
            let last = searches(cx.editor())
                .accepted
                .clone()
                .ok_or_else(|| CmdError::user("No previous search string"))?;
            start_in(
                cx,
                &inv,
                last.forward != reverse,
                last.query.regexp,
                SearchStart::Repeat(&last),
            )
        })??;
        let result = match future::select(
            std::pin::pin!(inv.cancel.cancelled()),
            std::pin::pin!(accept_search(&core)),
        )
        .await
        {
            Either::Left(_) => Err(CmdError::Cancelled),
            Either::Right((result, _)) => result,
        };
        core.update(|cx| end(cx, if result.is_ok() { End::Repeat } else { End::Cancel }))?;
        result
    })
}

/// A later key may have cancelled the search for the frame we're returning to.
fn delete_char(cx: &mut Cx<'_>, _inv: &Invocation, _args: &Args) -> CmdResult {
    follow_edits(cx);
    cancel_pending(cx);
    let s = session(cx.editor()).ok_or_else(not_searching)?;
    s.pop();
    s.note = None;
    let top = s.top().clone();
    if top.found == Found::Unknown {
        search(cx, top.origin, Instant::now());
    }
    show(cx);
    Ok(())
}

pub(super) fn abort(cx: &mut Cx<'_>, _inv: &Invocation, _args: &Args) -> CmdResult {
    // Aborting the expanded list goes back where the search started, failing or not.
    if session(cx.editor()).is_some_and(|s| s.expanded.is_some()) {
        end(cx, End::Cancel);
        return Err(CmdError::Quit);
    }
    abort_search(cx)?;
    show(cx);
    Ok(())
}

/// Aborting a failed or pending search restores the last successful frame if possible.
fn abort_search(cx: &mut Cx<'_>) -> CmdResult {
    follow_edits(cx);
    let cancelled = cancel_pending(cx);
    let s = session(cx.editor()).ok_or_else(not_searching)?;
    if cancelled || s.top().found == Found::Unknown {
        s.top_mut().found = Found::No;
    }
    let top = s.top();
    if (top.success() && top.error.is_none())
        || !s
            .history
            .iter()
            .any(|f| f.found == Found::Yes && f.error.is_none())
    {
        end(cx, End::Cancel);
        return Err(CmdError::Quit);
    }
    drop_failing(cx);
    Ok(())
}

fn yank_word_or_char(core: AsyncCx, _inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    after_settling(core, |cx| {
        let key = Instant::now();
        let frame = current(cx)?;
        let text = search_text(cx.editor()).ok_or_else(not_searching)?;
        let from = if frame.forward {
            frame.point
        } else {
            frame.other_end.unwrap_or(frame.point)
        };
        let to = word_or_char_end(&text, from);
        let yanked = text
            .get_slice(from..to)
            .map(|s| s.to_cow().into_owned())
            .unwrap_or_default();
        if yanked.is_empty() {
            return Ok(());
        }
        extend(cx, &quoted(&yanked, &frame.query), key, true)
    })
}

pub(super) fn word_or_char_end(text: &Text, from: Pos) -> Pos {
    let first = char_at(text, from);
    let second = first.and_then(|_| char_at(text, next_char(text, from)));
    if !first.is_some_and(is_word) && !second.is_some_and(is_word) {
        return next_char(text, from);
    }
    let mut at = from;
    while char_at(text, at).is_some_and(|c| !is_word(c)) {
        at = next_char(text, at);
    }
    while char_at(text, at).is_some_and(is_word) {
        at = next_char(text, at);
    }
    at
}

/// Yanks must match their own text even in a regexp search.
pub(super) fn quoted(text: &str, query: &Query) -> String {
    if !query.regexp {
        return text.to_owned();
    }
    match query.syntax {
        Syntax::Emacs => emacs_quote(text),
        _ => regex::escape(text),
    }
}

fn emacs_quote(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(c, '[' | '*' | '.' | '\\' | '?' | '+' | '^' | '$') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

pub(super) fn yank(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        settled(&core).await?;
        import_clipboard(&core, &inv).await?;
        core.update(|cx| {
            let key = Instant::now();
            current(cx)?;
            let kill = cx
                .editor()
                .kill
                .current()
                .map(|k| k.joined())
                .ok_or_else(empty_ring)?;
            yank_kill(cx, &kill, key)
        })?
    })
}

const KILL_YANKS: [&str; 2] = ["isearch.yank", "isearch.yank_pop"];

/// Must match `ned_complete::pickers::kill_ring::NAME`.
const KILL_RING_PICKER: &str = "kill-ring";

fn empty_ring() -> CmdError {
    CmdError::user("Kill ring is empty")
}

/// Keep the whole yank in one frame so `yank_pop` can replace it with a single pop.
fn yank_kill(cx: &mut Cx<'_>, kill: &str, key: Instant) -> CmdResult {
    let query = current(cx)?.query;
    extend(cx, &quoted(kill, &query), key, true)?;
    if let Some(s) = session(cx.editor()) {
        s.yanked = true;
    }
    Ok(())
}

fn yank_pop(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        settled(&core).await?;
        if core.update(|cx| replace_yanked(cx, &inv))?? {
            return Ok(());
        }
        import_clipboard(&core, &inv).await?;
        if core.read(|r| r.editor().kill.is_empty())? {
            return Err(empty_ring());
        }
        let spec = ArgSpec::Choose {
            prompt: Arc::from("Yank from kill-ring: "),
            source: SourceSpec::Named(Arc::from(KILL_RING_PICKER)),
        };
        core.update(|cx| set_picking_kill(cx.editor(), true))?;
        let answer = ask_suspended(&core, &inv, &spec, None).await;
        core.update(|cx| {
            set_picking_kill(cx.editor(), false);
            match answer {
                Ok(ArgValue::Text(kill)) => {
                    point_at(cx.editor(), &kill);
                    yank_kill(cx, &kill, Instant::now())
                }
                Ok(_) | Err(CmdError::Quit) => {
                    show(cx);
                    Ok(())
                }
                Err(err) => Err(err),
            }
        })?
    })
}

fn replace_yanked(cx: &mut Cx<'_>, inv: &Invocation) -> Result<bool, CmdError> {
    current(cx)?;
    let ed = cx.editor();
    let after_yank = inv.last.is_some_and(|last| {
        KILL_YANKS
            .iter()
            .any(|&name| ed.reg.commands.id(name) == Some(last))
    });
    let empty = ed.kill.is_empty();
    let s = session(ed).ok_or_else(not_searching)?;
    if !(after_yank && s.yanked) {
        s.yanked = false;
        return Ok(false);
    }
    if empty {
        return Err(empty_ring());
    }
    s.pop();
    let kill = cx
        .editor()
        .kill
        .rotate(1)
        .map(|k| k.joined())
        .ok_or_else(empty_ring)?;
    yank_kill(cx, &kill, Instant::now())?;
    Ok(true)
}

/// Suppress the kill-ring picker's insertion preview when yanking into the search string.
pub(crate) const PICKING_KILL: &str = "isearch.picking_kill";

pub(super) fn picking_kill(r: &ned_core::keymap::KeyCtx<'_>) -> bool {
    r.editor()
        .ext
        .get::<Searches>()
        .and_then(|s| s.session.as_ref())
        .is_some_and(|s| s.picking_kill)
}

fn set_picking_kill(ed: &mut Editor, picking: bool) {
    if let Some(s) = session(ed) {
        s.picking_kill = picking;
    }
}

fn point_at(ed: &mut Editor, text: &str) {
    let found = (0..ed.kill.len()).find(|&n| ed.kill.get(n).is_some_and(|k| *k.joined() == *text));
    if let Some(n) = found.and_then(|n| i64::try_from(n).ok()) {
        ed.kill.rotate(n);
    }
}

fn quote_char(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let label = core.update(|cx| {
            let s = session(cx.editor())?;
            let top = s.top();
            Some(format!(
                "{}: {}",
                search_words(top, s.opoint),
                char_descriptions(&top.query.text)
            ))
        })?;
        let label = label.ok_or_else(not_searching)?;
        let secret = core.read(|r| in_secret(r.editor(), &inv))?;
        let key = prompt::read_key(&core, Asker::of(&inv), &label).await?;
        let c = literal_char(key, secret)?;
        core.update(|cx| {
            let query = current(cx)?.query;
            extend(cx, &quoted(&c.to_string(), &query), Instant::now(), false)
        })?
    })
}

/// Try the current match again before moving on in the search direction.
pub(super) fn toggle(cx: &mut Cx<'_>, change: impl FnOnce(&mut Query) -> Option<&'static str>) -> CmdResult {
    let was = current(cx)?;
    let s = session(cx.editor()).ok_or_else(not_searching)?;
    let wrap = s.select_match;
    let top = s.top_mut();
    let note = change(&mut top.query);
    top.error = None;
    if !top.query.text.is_empty() {
        let origin = match was.found {
            Found::Yes => was.other_end.unwrap_or(was.point),
            Found::No | Found::Unknown => was.toggle_origin.unwrap_or(was.origin),
        };
        top.toggle_origin = Some(origin);
        for cursor in &mut top.others.cursors {
            cursor.retry_match(top.forward);
        }
        // A compilation error must not leave the previous range selectable.
        top.found = Found::No;
        top.then_wrap = wrap;
        search(cx, origin, Instant::now());
    }
    match note {
        Some(note) => note_for_a_moment(cx, note),
        None => {
            if let Some(s) = session(cx.editor()) {
                s.note = None;
            }
            show(cx);
        }
    }
    Ok(())
}

fn toggle_case(cx: &mut Cx<'_>, _inv: &Invocation, _args: &Args) -> CmdResult {
    toggle(cx, |query| {
        Some(if query.case_sensitive() {
            query.case = Case::Fold;
            "case insensitive"
        } else {
            query.case = Case::Exact;
            "case sensitive"
        })
    })
}

fn toggle_regexp(cx: &mut Cx<'_>, _inv: &Invocation, _args: &Args) -> CmdResult {
    toggle(cx, |query| {
        query.regexp = !query.regexp;
        None
    })
}

fn toggle_lax(cx: &mut Cx<'_>, _inv: &Invocation, _args: &Args) -> CmdResult {
    toggle(cx, |query| {
        query.lax = !query.lax;
        Some(if query.lax {
            "match spaces loosely"
        } else {
            "match spaces literally"
        })
    })
}

fn note_for_a_moment(cx: &mut Cx<'_>, note: &'static str) {
    let Some(s) = session(cx.editor()) else {
        return;
    };
    s.note = Some(note);
    show(cx);
    let Some(generation) = session(cx.editor()).map(|s| s.generation) else {
        return;
    };
    let due = cx.services().clock.now() + NOTE_TIME;
    let unnote = Callback::Rust(Rc::new(move |cx: &mut Cx<'_>, _: &[Value]| {
        if let Some(s) = session(cx.editor()).filter(|s| s.generation == generation) {
            s.note = None;
            echo_prompt(cx);
        }
        Ok(Value::Nil)
    }));
    cx.editor().timers.add(due, None, unnote);
}

fn ring_step(cx: &mut Cx<'_>, newer: bool) -> CmdResult {
    let key = Instant::now();
    let frame = current(cx)?;
    let len = rings(cx).of(frame.query.regexp).len();
    let searches = searches(cx.editor());
    if len == 0 {
        return Err(CmdError::user("No previous search string"));
    }
    let s = searches.session.as_mut().ok_or_else(not_searching)?;
    let at = match (s.ring_at, newer) {
        (None, true) => len - 1,
        (None, false) => 0,
        (Some(at), true) => (at + len - 1) % len,
        (Some(at), false) => (at + 1) % len,
    };
    s.ring_at = Some(at);
    let string = searches.rings.of(frame.query.regexp)[at].to_string();
    let mut next = frame.clone();
    next.query.text = string;
    next.found = Found::Yes;
    next.error = None;
    push(cx, next);
    search(cx, frame.point, key);
    show(cx);
    Ok(())
}

fn history_next(core: AsyncCx, _inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    after_settling(core, |cx| ring_step(cx, true))
}

fn history_previous(core: AsyncCx, _inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    after_settling(core, |cx| ring_step(cx, false))
}

/// The original direction determines where point lands in the match.
fn from_edge(cx: &mut Cx<'_>, forward: bool) -> CmdResult {
    let key = Instant::now();
    let prev = current(cx)?;
    let mut frame = prev.clone();
    frame.forward = forward;
    frame.turn_to = (prev.forward != forward).then_some(prev.forward);
    frame.wrapped = !prev.success();
    frame.point = buffer_end(cx, !forward);
    frame.barrier = frame.point;
    let from = frame.point;
    push(cx, frame);
    if !prev.query.text.is_empty() {
        search(cx, from, key);
    }
    show(cx);
    Ok(())
}

pub(super) fn first(cx: &mut Cx<'_>, _inv: &Invocation, _args: &Args) -> CmdResult {
    from_edge(cx, true)
}

pub(super) fn last(cx: &mut Cx<'_>, _inv: &Invocation, _args: &Args) -> CmdResult {
    from_edge(cx, false)
}

pub(super) fn exit(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        accept_search(&core).await?;
        let finish = core.update(|cx| {
            if ned_core::menu::engine::top(cx.editor()).is_some()
                && session(cx.editor())
                    .is_some_and(|s| s.top().matched().is_none() || s.top().error.is_some())
            {
                show(cx);
                return None;
            }
            session(cx.editor()).map(|s| s.finish)
        })?;
        if finish.is_none() {
            return Ok(());
        }
        if finish == Some(Finish::Cursors) {
            return mark_matches(&core, &inv).await;
        }
        core.update(|cx| end(cx, End::Done).map(drop).ok_or_else(not_searching))?
    })
}

/// Finish without creating cursors even for `cursors.regexp_mark`.
pub(super) fn done(core: AsyncCx, _inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        accept_search(&core).await?;
        core.update(|cx| end(cx, End::Done).map(drop).ok_or_else(not_searching))?
    })
}

/// The pending map's catch-all also receives unbound printable keys, which extend the query.
/// Replay other keys only after the search settles so they act at the match.
fn settle_other(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        if let Some(typed) = typed_text(&inv, &args) {
            return core.update(|cx| extend(cx, &typed, Instant::now(), false))?;
        }
        accept_search(&core).await?;
        core.update(|cx| end(cx, End::Done))?;
        replay(&core, &inv, inv.keys.keys().to_vec()).await
    })
}

/// A transient's returned key must run before any keys typed after it.
pub(crate) async fn replay(core: &AsyncCx, inv: &Invocation, mut keys: Vec<Key>) -> CmdResult {
    let secret = core.read(|r| in_secret(r.editor(), inv))?;
    loop {
        let looked = core.read(|r| lookup(r, core, inv.view, &keys, LookupOpts::default()))?;
        match looked.outcome {
            Looked::Command(command) => {
                // Until its package is loaded, a lazy key does not say what it runs.
                if load_lazy(core, inv, command).await? {
                    continue;
                }
                let args = core.read(|r| binding_args(r.editor(), &looked, command, &keys))?;
                return run_nested(core, inv, command, InvokeOrigin::Key, args).await;
            }
            Looked::Prefix => {
                let label = format!("{}-", KeySeq::Keys(keys.iter().copied().collect()));
                keys.push(prompt::read_key(core, Asker::of(inv), &label).await?);
            }
            Looked::Undefined | Looked::Unknown(_) => {
                let typed = KeySeq::Keys(keys.iter().copied().collect());
                return Err(CmdError::user(undefined_text(&typed, secret)));
            }
            Looked::Aborted => return Err(CmdError::Quit),
        }
    }
}

/// Replay must supply the same arguments as the dispatcher, including printable key text.
fn binding_args(ed: &Editor, looked: &Lookup, command: ned_base::CommandId, keys: &[Key]) -> Option<Args> {
    let source = looked.source.as_ref()?;
    if source.found.via == Via::Printable {
        let typed = keys.last().copied().and_then(char_of)?;
        return Some(Args(
            std::iter::once(ArgValue::Text(Arc::from(typed.to_string()))).collect(),
        ));
    }
    let ran = source
        .remap
        .as_ref()
        .map_or(&source.found.binding, |r| &r.found.binding);
    let Binding::Command(call) = ran else {
        return None;
    };
    let values = call.args.as_ref()?;
    let commands = &ed.reg.commands;
    let specs = commands.get(command).map_or(&[][..], |def| &def.args[..]);
    Some(Args(
        values
            .iter()
            .enumerate()
            .map(|(i, value)| ArgValue::of_value(specs.get(i), value, commands))
            .collect(),
    ))
}

pub(super) fn edit(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        settled(&core).await?;
        let (frame, label, history) = core.update(|cx| {
            let frame = current(cx)?;
            let s = session(cx.editor()).ok_or_else(not_searching)?;
            let label = prompt_label(&frame, s.opoint, None);
            let source = s.buffer;
            let history = if cx.editor().buffers.get(source).is_some_and(|b| !b.is_decrypted()) {
                LITERAL_HISTORY
            } else {
                prompt::history::NONE
            };
            Ok::<_, CmdError>((frame, label, history))
        })??;
        let spec = ArgSpec::Text {
            prompt: Arc::from(label),
            history: Some(Arc::from(history)),
            initial: Initial::Text(Arc::from(frame.query.text.as_str())),
        };
        core.update(|cx| set_editing(cx.editor(), Some(None)))?;
        let edited = suspended_ask(&core, &inv, &spec, None).await;
        let turn = core.update(|cx| set_editing(cx.editor(), None))?;
        let edited = edited?;
        core.update(|cx| {
            if let Some(string) = edited {
                // Edits during the prompt may have moved the match.
                let mut frame = current(cx)?;
                if let Some(forward) = turn {
                    frame.forward = forward;
                }
                restart(cx, &frame, string.to_string(), Instant::now(), false);
            }
            show(cx);
            Ok::<_, CmdError>(())
        })?
    })
}

/// `None` closes the prompt. `Some(None)` opens it with no direction requested.
fn set_editing(ed: &mut Editor, editing: Option<Option<bool>>) -> Option<bool> {
    session(ed).and_then(|s| std::mem::replace(&mut s.editing, editing).flatten())
}

pub(crate) const EDITING_STRING: &str = "isearch.editing_string";

pub(super) fn editing_string(r: &ned_core::keymap::KeyCtx<'_>) -> bool {
    r.editor()
        .ext
        .get::<Searches>()
        .and_then(|s| s.session.as_ref())
        .is_some_and(|s| s.editing.is_some())
}

fn edit_and_search(cx: &mut Cx<'_>, inv: &Invocation, forward: bool) -> CmdResult {
    let ed = cx.editor();
    let prompt = prompt::buffer::innermost(ed, inv.frame).ok_or_else(|| CmdError::user("Not in a prompt"))?;
    let input = prompt::buffer::input(ed, prompt).ok_or_else(|| CmdError::user("Not in a prompt"))?;
    let s = session(ed).ok_or_else(not_searching)?;
    if s.editing.is_none() {
        return Err(CmdError::user("Not editing a search string"));
    }
    s.editing = Some(Some(forward));
    prompt::buffer::accept(cx, prompt, ArgValue::Text(Arc::from(input)));
    Ok(())
}

fn edit_forward(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    edit_and_search(cx, inv, true)
}

fn edit_backward(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    edit_and_search(cx, inv, false)
}

/// Quitting the prompt calls [`abort_search`]. `None` lets the search continue if it recovered.
async fn suspended_ask(
    core: &AsyncCx,
    inv: &Invocation,
    spec: &ArgSpec,
    input: Option<&str>,
) -> Result<Option<Arc<str>>, CmdError> {
    match ask_suspended(core, inv, spec, input).await {
        Ok(ArgValue::Text(text)) => Ok(Some(text)),
        Ok(_) => Ok(None),
        Err(CmdError::Quit) => core.update(abort_search)?.map(|()| None),
        Err(err) => Err(err),
    }
}

/// Suspend the search map so the prompt receives keys that would extend the search.
async fn ask_suspended(
    core: &AsyncCx,
    inv: &Invocation,
    spec: &ArgSpec,
    input: Option<&str>,
) -> Result<ArgValue, CmdError> {
    if core.update(|cx| session(cx.editor()).is_some_and(|s| s.expanded.is_some()))? {
        return Err(CmdError::user("The list's prompt holds the search string"));
    }
    core.update(suspend)?.ok_or_else(not_searching)?;
    let answer = ask_from(core, inv, spec, input).await;
    core.update(resume)??;
    answer
}

async fn ask_from(
    core: &AsyncCx,
    inv: &Invocation,
    spec: &ArgSpec,
    input: Option<&str>,
) -> Result<ArgValue, CmdError> {
    let frame = inv.frame;
    let seed = |cx: &mut Cx<'_>| {
        let input = input.filter(|i| !i.is_empty())?;
        let prompt = prompt::buffer::innermost(cx.editor(), frame)?;
        prompt::buffer::set_input(cx, prompt, input).ok()
    };
    ask_then(core, inv, spec, None, seed).await
}

pub(super) async fn ask_then<R>(
    core: &AsyncCx,
    inv: &Invocation,
    spec: &ArgSpec,
    keymap: Option<&str>,
    opened: impl FnOnce(&mut Cx<'_>) -> R,
) -> Result<ArgValue, CmdError> {
    let asker = Asker::of(inv);
    let asking = std::pin::pin!(async move {
        match keymap {
            Some(map) => prompt::ask_with_map(core, asker, spec, None, map).await,
            None if matches!(spec, ArgSpec::Text { .. }) => prompt::ask_in_echo_area(core, asker, spec).await,
            None => prompt::ask(core, asker, spec, None).await,
        }
    });
    // `select` polls the prompt first: its first poll opens it, so `opened` finds it.
    let opening = std::pin::pin!(async move {
        let _ = core.update(opened);
        future::pending::<std::convert::Infallible>().await
    });
    match future::select(asking, opening).await {
        Either::Left((answer, _)) => answer,
        Either::Right((never, _)) => match never {},
    }
}

pub(super) fn suspend(cx: &mut Cx<'_>) -> Option<()> {
    let transient = session(cx.editor())?.transient;
    // Popping runs the transient's exit hook, which must not end the search.
    let mut s = searches(cx.editor()).session.take();
    pop_transient(cx, transient);
    if let Some(s) = &mut s {
        s.suspended = true;
    }
    searches(cx.editor()).session = s;
    update_pending_map(cx);
    Some(())
}

pub(super) fn resume(cx: &mut Cx<'_>) -> CmdResult {
    let (view, buffer) = session(cx.editor())
        .map(|s| (s.view, s.buffer))
        .ok_or_else(not_searching)?;
    let transient = push_isearch_map(cx, view, buffer)?;
    if let Some(s) = session(cx.editor()) {
        s.transient = transient;
        s.suspended = false;
    }
    Ok(())
}

/// Restart at the match's other end so the edited query can find it again.
pub(super) fn restart(cx: &mut Cx<'_>, frame: &Frame, string: String, key: Instant, then_wrap: bool) {
    let Some(s) = session(cx.editor()) else {
        return;
    };
    let origin = frame.other_end.unwrap_or(frame.point);
    let mut fresh = frame.clone();
    fresh.clear_toggle_origins();
    fresh.query.text = string;
    fresh.found = Found::Yes;
    fresh.error = None;
    fresh.point = origin;
    fresh.then_wrap = then_wrap;
    s.history.clear();
    s.current = fresh;
    s.note = None;
    search(cx, origin, key);
}

/// Switch search modes only when the chosen string belongs to exactly one ring.
fn history_pick(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        settled(&core).await?;
        let (frame, candidates) = core.update(|cx| {
            let frame = current(cx)?;
            let rings = rings(cx);
            let mut all: Vec<Arc<str>> = rings.literal.iter().cloned().collect();
            all.extend(
                rings
                    .regexp
                    .iter()
                    .filter(|s| !rings.literal.contains(s))
                    .cloned(),
            );
            Ok::<_, CmdError>((frame, all))
        })??;
        if candidates.is_empty() {
            return Err(CmdError::user("No previous search string"));
        }
        let spec = ArgSpec::Choose {
            prompt: Arc::from("Search: "),
            source: SourceSpec::Static(Arc::from(candidates)),
        };
        let picked = suspended_ask(&core, &inv, &spec, Some(&frame.query.text)).await?;
        core.update(|cx| {
            if let Some(string) = picked {
                // Edits during the prompt may have moved the match.
                let mut frame = current(cx).unwrap_or(frame);
                let rings = rings(cx);
                let regexp = rings.regexp.contains(&string);
                if regexp != rings.literal.contains(&string) {
                    frame.query.regexp = regexp;
                }
                restart(cx, &frame, string.to_string(), Instant::now(), false);
            }
            show(cx);
        })
        .map_err(CmdError::from)
    })
}

async fn hand_over(core: &AsyncCx, how: End) -> Result<Ended, CmdError> {
    accept_search(core).await?;
    core.update(|cx| end(cx, how))?.ok_or_else(not_searching)
}

/// The expanded prompt has closed. Further prompts belong to the search window.
fn in_window(inv: &Invocation, ended: &Ended) -> Invocation {
    Invocation {
        view: ended.view,
        buffer: ended.buffer,
        ..inv.clone()
    }
}

pub(crate) fn handed_pattern(ended: &Ended) -> Result<Pattern, CmdError> {
    if ended.query.text.is_empty() {
        return Err(CmdError::user("Empty search string"));
    }
    ended.query.pattern().map_err(|e| CmdError::user(e.to_string()))
}

fn to_export(core: AsyncCx, _inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let ended = hand_over(&core, End::Handover).await?;
        let pattern = handed_pattern(&ended)?;
        let name = format!("lines: {}", char_descriptions(&ended.query.text));
        let lines = crate::results::LINES_SOURCE;
        crate::results::run(
            &core,
            (ended.view, ended.buffer),
            &pattern,
            lines,
            &name,
            ended.bound.clone(),
        )
        .await
    })
}

fn to_query_replace(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let mut ended = hand_over(&core, End::Edit).await?;
        ended.query.regexp |= regexp_arg(&args);
        let pattern = handed_pattern(&ended)?;
        crate::replace::from_isearch(&core, &in_window(&inv, &ended), &ended, pattern).await
    })
}

/// Ask before collecting all matches when the count exceeds `MANY_SELECTIONS`.
fn cursors_all(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move { mark_matches(&core, &inv).await })
}

async fn mark_matches(core: &AsyncCx, inv: &Invocation) -> CmdResult {
    let ended = hand_over(core, End::Cursors).await?;
    let inv = &in_window(inv, &ended);
    let pattern = handed_pattern(&ended)?;
    let searcher = Searcher::new(&pattern).map_err(|e| CmdError::user(e.to_string()))?;
    let snapshot = core.read(|r| {
        let b = r.editor().buffers.get(ended.buffer)?;
        Some((b.text().clone(), b.version()))
    })?;
    let (text, version) = snapshot.ok_or_else(|| CmdError::user("The buffer was killed"))?;
    let scope = ended.bound.clone().unwrap_or(0..text.len());
    let (mut matches, total) = matches_in(core, inv, &searcher, &text, &scope, MANY_SELECTIONS).await?;
    if total == 0 {
        return Err(CmdError::user(format!(
            "No visible match for {:?}",
            ended.query.text
        )));
    }
    if !confirm_many(core, inv, total).await? {
        return Err(CmdError::Quit);
    }
    if matches.len() < total {
        matches = matches_in(core, inv, &searcher, &text, &scope, usize::MAX)
            .await?
            .0;
    }
    core.update(|cx| select_all(cx.editor(), &ended, matches, version))?
}

async fn matches_in(
    core: &AsyncCx,
    inv: &Invocation,
    searcher: &Searcher,
    text: &Text,
    scope: &Range<Pos>,
    keep: usize,
) -> Result<(Vec<Range<Pos>>, usize), CmdError> {
    let (searcher, text, scope) = (searcher.clone(), text.clone(), scope.clone());
    core.services()
        .cpu
        .run(Prio::Interactive, inv.cancel.clone(), move |tok| {
            let (mut kept, mut total) = (Vec::new(), 0);
            searcher
                .for_each_bounded(&text, scope, tok, |m| {
                    if !m.is_empty() {
                        total += 1;
                        if kept.len() < keep {
                            kept.push(m);
                        }
                    }
                })
                .map(|()| (kept, total))
        })
        .await
        .map_err(|_| CmdError::Cancelled)?
        .map_err(|e| CmdError::user(e.to_string()))
}

/// Track the current match by its start, since point can be at either end.
fn select_all(ed: &mut Editor, ended: &Ended, mut matches: Vec<Range<Pos>>, version: Version) -> CmdResult {
    let b = ed
        .buffers
        .get(ended.buffer)
        .ok_or_else(|| CmdError::user("The buffer was killed"))?;
    let (mut point, mut start) = (
        ended.point,
        ended.matched.as_ref().map_or(ended.point, |m| m.start),
    );
    if b.version() != version {
        let changes = b
            .changes()
            .since(version)
            .ok_or_else(|| CmdError::user("The buffer changed too much meanwhile; no cursors were made"))?;
        for m in &mut matches {
            let s = changes.map(m.start, Assoc::After);
            *m = s..changes.map(m.end, Assoc::Before).max(s);
        }
        matches.retain(|m| !m.is_empty());
        point = changes.map(point, Assoc::Before);
        start = changes.map(start, Assoc::After);
    }
    if matches.is_empty() {
        return Err(CmdError::user("The matches were edited away"));
    }
    let primary = matches
        .iter()
        .position(|m| m.start == start)
        .or_else(|| matches.iter().position(|m| m.end > start))
        .unwrap_or(matches.len() - 1);
    let sels: Vec<Selection> = matches
        .iter()
        .map(|m| crate::cursors::region_selection(m, ended.forward))
        .collect();
    if ned_core::view::flushed_buffer_of(ed, ended.view)? != ended.buffer {
        return Err(ned_core::edit::prepared::changed());
    }
    let old_mark = ed.views.get(ended.view).and_then(|v| v.sels.primary().mark);
    ops::push_mark(ed, ended.buffer, old_mark, point);
    if let Some(v) = ed.views.get_mut(ended.view) {
        v.sels.restore(&SelSnapshot {
            sels: Arc::from(sels),
            primary,
            region: RegionState::Active,
            rect: false,
        });
    }
    Ok(())
}

fn jump_label(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let ended = hand_over(&core, End::Handover).await?;
        let pattern = handed_pattern(&ended)?;
        let searcher = Searcher::new(&pattern).map_err(|e| CmdError::user(e.to_string()))?;
        let inv = in_window(&inv, &ended);
        crate::labels::jump_to_matches(&core, &inv, &searcher, ended.bound.clone()).await
    })
}

fn search_forward(cx: &mut Cx<'_>, inv: &Invocation, args: &Args) -> CmdResult {
    start(cx, inv, true, regexp_arg(args) || inv.prefix.is_given())
}

fn search_backward(cx: &mut Cx<'_>, inv: &Invocation, args: &Args) -> CmdResult {
    start(cx, inv, false, regexp_arg(args) || inv.prefix.is_given())
}

fn search_in_region(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        if !core.update(|cx| searching_from(cx.editor(), inv.view))? {
            return core.update(|cx| start_in(cx, &inv, true, false, SearchStart::Region))?;
        }
        after_settling(core, keep_to_region).await
    })
}

fn searching_from(ed: &mut Editor, view: ViewId) -> bool {
    let buffer = ed.views.get(view).map(|v| v.buffer);
    session(ed)
        .is_some_and(|s| s.view == view || s.expanded.as_ref().is_some_and(|e| Some(e.input) == buffer))
}

fn keep_to_region(cx: &mut Cx<'_>) -> CmdResult {
    let top = current(cx)?;
    let s = session(cx.editor()).ok_or_else(not_searching)?;
    let Some((region, seed)) = s.seeded.take() else {
        // A whole-buffer search can start without a seed from a disjoint block.
        // Refusing the switch must also prevent a subsequent unbounded replacement.
        if s.bound.is_none() && s.restore.as_ref().is_some_and(|saved| saved.rect) {
            end(cx, End::Cancel);
            return Err(CmdError::user(DISJOINT_REGION));
        }
        return repeat(cx, true);
    };
    let (empty, typed) = kept_to(&s.history, &top, &region, &seed);
    s.history.clear();
    s.current = empty;
    s.note = None;
    s.bound = Some(region.clone());
    s.memo = FailMemo::default();
    s.others_memo = FailMemo::default();
    s.count = None;
    // Discard the whole-buffer count.
    s.counted = None;
    if let Some(counting) = s.counting.take() {
        counting.cancel.cancel();
    }
    let (view, buffer) = (s.view, s.buffer);
    show_scope(cx.editor(), view, buffer, Some(region));
    // `isearch.delete_char` restarts any search cancelled by the next frame.
    let key = Instant::now();
    for frame in typed {
        cancel_pending(cx);
        let origin = frame.origin;
        push(cx, frame);
        search(cx, origin, key);
    }
    show(cx);
    Ok(())
}

/// Rebuild query history inside the region so deletion still steps back one query at a time.
/// Skip the seed because searching the region for its own text would find itself.
pub(super) fn kept_to(
    history: &[Frame],
    top: &Frame,
    region: &Range<Pos>,
    seed: &str,
) -> (Frame, Vec<Frame>) {
    let edge = if top.forward { region.start } else { region.end };
    let empty = Frame {
        query: Query {
            text: String::new(),
            ..top.query.clone()
        },
        forward: top.forward,
        point: edge,
        other_end: None,
        found: Found::Yes,
        wrapped: false,
        error: None,
        origin: edge,
        toggle_origin: None,
        barrier: edge,
        turn_to: None,
        then_wrap: false,
        others: history.first().unwrap_or(top).others.clone(),
    };
    let mut typed: Vec<Frame> = Vec::new();
    if top.query.text.is_empty() || top.query.text == seed {
        return (empty, typed);
    }
    for query in history.iter().chain([top]).map(|f| &f.query) {
        if query.text.is_empty() || query.text == seed || typed.last().is_some_and(|f| f.query == *query) {
            continue;
        }
        typed.push(Frame {
            query: query.clone(),
            found: Found::Unknown,
            ..empty.clone()
        });
    }
    (empty, typed)
}

pub(super) fn regexp_mark(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    start_in(cx, inv, true, true, SearchStart::Cursors)
}

fn regexp_arg(args: &Args) -> bool {
    matches!(args.get(0), Some(ArgValue::Value(Value::Bool(true))))
}

type PlacedSyncCommand = (&'static str, StaticPlace, &'static str, crate::SyncHandler);
type PlacedAsyncCommand = (&'static str, StaticPlace, &'static str, crate::AsyncHandler);

pub(super) const SYNC_COMMANDS: &[PlacedSyncCommand] = &[
    (
        "isearch.edit_forward",
        StaticPlace::States(&["isearch.editing_string"]),
        "Finish editing the search text and search forward with it.\nOpen the edit prompt with `\\<search>\\[isearch.edit]` during a search.",
        edit_forward,
    ),
    (
        "isearch.edit_backward",
        StaticPlace::States(&["isearch.editing_string"]),
        "Finish editing the search text and search backward with it.\nOpen the edit prompt with `\\<search>\\[isearch.edit]` during a search.",
        edit_backward,
    ),
    (
        "isearch.printing_char",
        StaticPlace::Internal,
        "In a search (`\\[search.forward]`): add the typed character to the search string.",
        printing_char,
    ),
    (
        "isearch.delete_char",
        StaticPlace::States(&["search"]),
        "In a search (`\\[search.forward]`): undo the last isearch key: back to the search before it.",
        delete_char,
    ),
    (
        "isearch.abort",
        StaticPlace::States(&["search"]),
        "In a search (`\\[search.forward]`): quit the search and go back to its start, or drop the failing part of the \
         string.",
        abort,
    ),
    (
        "isearch.toggle_case",
        StaticPlace::States(&["search"]),
        "In a search (`\\[search.forward]`): toggle whether the search ignores case.",
        toggle_case,
    ),
    (
        "isearch.toggle_regexp",
        StaticPlace::States(&["search"]),
        "In a search (`\\[search.forward]`): toggle whether the search string is a regexp.",
        toggle_regexp,
    ),
    (
        "isearch.toggle_lax",
        StaticPlace::States(&["search"]),
        "In a search (`\\[search.forward]`): toggle whether the spaces of the search string match any run of text on their \
         line.",
        toggle_lax,
    ),
    (
        "isearch.first",
        StaticPlace::States(&["search"]),
        "In a search (`\\[search.forward]`): go to the first match in the buffer.",
        first,
    ),
    (
        "isearch.last",
        StaticPlace::States(&["search"]),
        "In a search (`\\[search.forward]`): go to the last match in the buffer.",
        last,
    ),
    (
        "search.forward",
        StaticPlace::Anywhere,
        "Search forward incrementally, starting from the region's text if one is active.",
        search_forward,
    ),
    (
        "search.backward",
        StaticPlace::Anywhere,
        "Search backward incrementally, starting from the region's text if one is active.",
        search_backward,
    ),
    (
        "cursors.regexp_mark",
        StaticPlace::Anywhere,
        "Search for a regexp in the active region (else the buffer); \\<prompt>\\[prompt.submit] puts a cursor on every match.",
        regexp_mark,
    ),
];

pub(super) const ASYNC_COMMANDS: &[PlacedAsyncCommand] = &[
    (
        "search.next_match",
        StaticPlace::Anywhere,
        "Repeat the last accepted search in its original direction, wrapping at the buffer edge.",
        next_match,
    ),
    (
        "search.previous_match",
        StaticPlace::Anywhere,
        "Repeat the last accepted search in the opposite direction, wrapping at the buffer edge.",
        previous_match,
    ),
    (
        "search.in_region",
        StaticPlace::Anywhere,
        "Search forward incrementally in the primary selection or, if it is empty, the first nonempty \
         selection in buffer order. With no selection, search as `\\[search.forward]` does. \
         During a search, limit it to the original selection.",
        search_in_region,
    ),
    (
        "isearch.repeat_forward",
        StaticPlace::States(&["search"]),
        "In a search (`\\[search.forward]`): search forward for the next match, or wrap after a failure.",
        repeat_forward,
    ),
    (
        "isearch.repeat_backward",
        StaticPlace::States(&["search"]),
        "In a search (`\\[search.forward]`): search backward for the previous match, or wrap after a failure.",
        repeat_backward,
    ),
    (
        "isearch.yank_word_or_char",
        StaticPlace::States(&["search"]),
        "In a search (`\\[search.forward]`): add the next word or character after the match to the search string.",
        yank_word_or_char,
    ),
    (
        "isearch.yank",
        StaticPlace::States(&["search"]),
        "In a search (`\\[search.forward]`): add the newest kill to the search string.",
        yank,
    ),
    (
        "isearch.yank_pop",
        StaticPlace::States(&["search"]),
        "In a search (`\\[search.forward]`): add a kill chosen in the kill-ring picker to the search string; right after a \
         yank into it, replace the yanked part with the next older kill.",
        yank_pop,
    ),
    (
        "isearch.quote_char",
        StaticPlace::States(&["search"]),
        "In a search (`\\[search.forward]`): add the next key's character to the search string as it is.",
        quote_char,
    ),
    (
        "isearch.history_next",
        StaticPlace::States(&["search"]),
        "In a search (`\\[search.forward]`): search for the next newer string of the search ring.",
        history_next,
    ),
    (
        "isearch.history_previous",
        StaticPlace::States(&["search"]),
        "In a search (`\\[search.forward]`): search for the next older string of the search ring.",
        history_previous,
    ),
    (
        "isearch.exit",
        StaticPlace::States(&["search"]),
        "In a search (`\\[search.forward]`): end the search at the current match.",
        exit,
    ),
    (
        "isearch.done",
        StaticPlace::States(&["search"]),
        "In a search (`\\[search.forward]`): end the search at the current match and do nothing else; in a menu's search, \
         the menu stays open with point on the item there.",
        done,
    ),
    (
        "isearch.settle_other",
        StaticPlace::Internal,
        "While a search runs (`\\[search.forward]`): wait for the running search, end it and run the key typed.",
        settle_other,
    ),
    (
        "isearch.edit",
        StaticPlace::States(&["search"]),
        "In a search (`\\[search.forward]`): edit the search string in a prompt.",
        edit,
    ),
    (
        "isearch.history_pick",
        StaticPlace::States(&["search"]),
        "In a search (`\\[search.forward]`): pick a past search string with completion.",
        history_pick,
    ),
    (
        "isearch.export",
        StaticPlace::States(&["search"]),
        "In a search (`\\[search.forward]`): show every line matching the search in a results list and end the search.",
        to_export,
    ),
    (
        "isearch.query_replace",
        StaticPlace::States(&["search"]),
        "During a search (`\\[search.forward]`), ask about replacing each match. Start at the current match, \
         or at the start of the buffer if `search.replace_whole_buffer` is on. A search in a region always \
         runs from the current match to the end of that region.",
        to_query_replace,
    ),
    (
        "isearch.cursors_all",
        StaticPlace::States(&["search"]),
        "In a search (`\\[search.forward]`): end the search with a cursor on every match, each match selected.",
        cursors_all,
    ),
    (
        "isearch.jump_label",
        StaticPlace::States(&["search"]),
        "In a search (`\\[search.forward]`): label the visible matches and end the search at the one chosen.",
        jump_label,
    ),
    (
        "isearch.expand",
        StaticPlace::States(&["search"]),
        "In a search (`\\[search.forward]`): expand the search into a list of the buffer's matching lines, in its prompt's \
         layout, or collapse it back.",
        expand,
    ),
    (
        "isearch.next_line",
        StaticPlace::States(&["prompt:search-matches"]),
        "In a search expanded into a list (`isearch.expand`): go to the first match of the next line that \
         holds one (the expanded list's next row).",
        next_line,
    ),
    (
        "isearch.previous_line",
        StaticPlace::States(&["prompt:search-matches"]),
        "In a search expanded into a list (`isearch.expand`): go to the first match of the previous line \
         that holds one (the expanded list's previous row).",
        previous_line,
    ),
];
