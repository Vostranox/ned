// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The locus service provides `locus.next` and `locus.previous` over every list for which
//! `ItemIndex::is_locus` is true.

use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, ItemKey, Pos, TimerId, ViewId};
use ned_text::{DecorKind, DecorScope, Decoration, FringeBitmap, FringeItem, FringeSide, Gravity};

use super::grammar::{goto_item, navigable};
use super::index::{Item, ItemFlags, ItemIndex, ListBehavior, LocusWords, Target, Visit};
use super::target::{self, shown};
use super::{ARROW_FACE, behavior_of};
use crate::buffer::Buffer;
use crate::command::args::Args;
use crate::command::def::{CmdError, CmdResult, CommandDef, Handler};
use crate::command::invocation::{Invocation, Prefix};
use crate::cx::{AsyncCx, Cx};
use crate::decor;
use crate::editor::Editor;
use crate::option::opt;
use crate::registry::{RegisterError, Registrar};
use crate::value::{Callback, Value};
use crate::view::{DisplayAction, DisplayParams, display_buffer, ops};

pub const ARROW_NAMESPACE: &str = "locus";

crate::declare_options! {
    /// Messages below this level are skipped by the locus walk: 0 skips nothing, 1 infos, 2 warnings too.
    pub SKIP_THRESHOLD: u32 = "locus.skip_threshold", default 1, scopes GLOBAL | MODE | BUFFER,
        type crate::option::OptType::Int { min: 0, max: 2 };
    /// The locus walk skips items it visited before.
    pub SKIP_VISITED: bool = "locus.skip_visited", default false, scopes GLOBAL | MODE | BUFFER;
    /// The locus walk skips consecutive items that point at the location it left.
    pub SKIP_SAME_LOCATION: bool = "locus.skip_same_location", default true, scopes GLOBAL | MODE | BUFFER;
    /// How a result list draws the line of its current locus in `list-locus-line`: `flash`, after a walk or a
    /// visit reaches it, until `locus.flash_ms` passed or the next command starts; `keep`, until another item
    /// is the current one; `none`, never. The fringe's arrow marks it either way.
    pub MESSAGE_HIGHLIGHT: MessageHighlight = "locus.message_highlight", default MessageHighlight::Flash,
        scopes GLOBAL | MODE | BUFFER, example MessageHighlight::Keep;
    /// How long a flash lasts, in milliseconds: the location a walk or a visit reaches, and its list's line
    /// under `locus.message_highlight = "flash"`. 0 flashes nothing.
    pub FLASH_MS: u32 = "locus.flash_ms", default 500, scopes GLOBAL, example 1000;
}

crate::option_enum! {
    /// How a list draws the line of its current locus (`locus.message_highlight`).
    #[derive(Hash)]
    pub enum MessageHighlight {
        /// For `locus.flash_ms` after a walk or a visit reaches it.
        Flash = "flash",
        /// Until another item is the current one.
        Keep = "keep",
        /// Never: the fringe's arrow alone marks it.
        None = "none",
    }
}

pub(crate) fn flash_length(ed: &Editor) -> Option<Duration> {
    let ms = opt(ed, FLASH_MS, BufferId::default(), ViewId::default());
    (ms > 0).then(|| Duration::from_millis(u64::from(ms)))
}

#[derive(Default)]
struct Walks {
    last: Option<BufferId>,
    flashing: Option<BufferId>,
}

/// A walk landed here. The marker lives as long as the destination buffer.
struct Reached;

#[derive(Default)]
pub(crate) struct Cursor {
    pub(crate) key: Option<ItemKey>,
    pub(crate) flash: Option<(Instant, TimerId)>,
}

struct Skips {
    threshold: u8,
    visited: bool,
    same_location: bool,
}

pub fn is_source(ed: &Editor, buf: BufferId) -> bool {
    ed.buffers
        .get(buf)
        .is_some_and(|b| b.items.is_locus() && !b.items.is_empty())
}

fn is_list(ed: &Editor, buf: BufferId) -> bool {
    ed.buffers.get(buf).is_some_and(|b| b.items.is_locus())
}

/// If a walk lands in another list, keep stepping through the list it came from.
/// Only the fallback scan skips empty lists. A compilation qualifies before its first message.
pub fn find_buffer(ed: &Editor, current: Option<BufferId>) -> Option<BufferId> {
    let walks = ed.ext.get::<Walks>();
    let reached = |b: BufferId| {
        ed.buffers
            .get(b)
            .is_some_and(|b| b.ext.get::<Reached>().is_some())
    };
    if let Some(cur) = current.filter(|&b| is_list(ed, b) && !reached(b)) {
        return Some(cur);
    }
    if let Some(last) = walks.and_then(|w| w.last).filter(|&b| is_list(ed, b)) {
        return Some(last);
    }
    if let Some(cur) = current.filter(|&b| is_list(ed, b)) {
        return Some(cur);
    }
    ed.buffers.iter().map(|(id, _)| id).find(|&b| is_source(ed, b))
}

pub fn set_last(ed: &mut Editor, list: BufferId) {
    ed.ext.get_or_default::<Walks>().last = Some(list);
}

pub fn current(ed: &Editor, buf: BufferId) -> Option<ItemKey> {
    current_of(ed.buffers.get(buf)?)
}

pub(crate) fn current_of(buffer: &Buffer) -> Option<ItemKey> {
    buffer
        .ext
        .get::<Cursor>()?
        .key
        .filter(|&k| buffer.items.get(k).is_some())
}

pub(crate) fn lit_of(buffer: &Buffer, how: MessageHighlight) -> Option<ItemKey> {
    let lit = match how {
        MessageHighlight::Flash => buffer.ext.get::<Cursor>().is_some_and(|c| c.flash.is_some()),
        MessageHighlight::Keep => true,
        MessageHighlight::None => false,
    };
    current_of(buffer).filter(|_| lit)
}

fn same_location(a: &Item, b: &Item) -> bool {
    match (&a.target, &b.target) {
        (Some(Target::Location { file: f, at: x, .. }), Some(Target::Location { file: g, at: y, .. })) => {
            f == g && x == y
        }
        _ => false,
    }
}

fn walkable<'a>(
    behavior: Option<&'a dyn ListBehavior>,
    skips: &'a Skips,
) -> impl Fn(ItemKey, &Item) -> bool + 'a {
    move |_, item| {
        navigable(behavior, item)
            && matches!(item.target, Some(Target::Location { .. } | Target::Help(_)))
            && item.level() >= skips.threshold
            && !(skips.visited && item.flags.contains(ItemFlags::VISITED))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Miss {
    PastEnd,
    BeforeStart,
    NotHere,
}

impl Miss {
    fn off(forward: bool) -> Miss {
        if forward { Miss::PastEnd } else { Miss::BeforeStart }
    }
}

pub(crate) fn missed(ed: &Editor, buf: BufferId, miss: Miss) -> CmdError {
    let words = behavior_of(ed, buf).and_then(|b| b.locus_words(ed, buf));
    CmdError::user(miss_message(words, miss))
}

fn miss_message(words: Option<LocusWords>, miss: Miss) -> String {
    let Some(LocusWords {
        noun,
        growing,
        boundary_note,
    }) = words
    else {
        return match miss {
            Miss::PastEnd => "Moved past last item",
            Miss::BeforeStart => "Moved back before first item",
            Miss::NotHere => "No item here",
        }
        .to_owned();
    };
    let message = match miss {
        Miss::PastEnd if growing => format!("No more {noun}s yet"),
        Miss::PastEnd => format!("Past last {noun}"),
        Miss::BeforeStart => format!("Moved back before first {noun}"),
        Miss::NotHere => return format!("No {noun} here"),
    };
    match boundary_note {
        Some(note) => format!("{message}. {note}"),
        None => message,
    }
}

pub(crate) fn echo_current(ed: &mut Editor, buf: BufferId) {
    if behavior_of(ed, buf)
        .and_then(|b| b.locus_words(ed, buf))
        .is_none()
    {
        return;
    }
    if let Some(name) = ed.buffers.get(buf).map(|b| Arc::clone(b.name())) {
        ed.message_literal(format!("Current locus from {name}"));
    }
}

fn advance(
    items: &ItemIndex,
    behavior: Option<&dyn ListBehavior>,
    skips: &Skips,
    from: Option<ItemKey>,
    n: i64,
) -> Result<ItemKey, Miss> {
    let keep = walkable(behavior, skips);
    if n == 0 {
        return from.or_else(|| items.first(&keep)).ok_or(Miss::NotHere);
    }
    let forward = n > 0;
    let mut at = from;
    for _ in 0..n.unsigned_abs() {
        let left = at.and_then(|k| items.get(k));
        let mut next = match (at, forward) {
            (Some(k), true) => items.following(k, &keep),
            (None, true) => items.first(&keep),
            (Some(k), false) => items.preceding(k, &keep),
            (None, false) => None,
        };
        while skips.same_location
            && let (Some(left), Some(k)) = (left, next)
            && items.get(k).is_some_and(|item| same_location(left, item))
        {
            next = if forward {
                items.following(k, &keep)
            } else {
                items.preceding(k, &keep)
            };
        }
        at = Some(next.ok_or(Miss::off(forward))?);
    }
    at.ok_or(Miss::NotHere)
}

/// Between items, the nearest eligible item in the step's direction counts as step one.
/// Zero steps require an item at point.
fn step_at(
    items: &ItemIndex,
    behavior: Option<&dyn ListBehavior>,
    skips: &Skips,
    p: Pos,
    n: i64,
) -> Result<ItemKey, Miss> {
    if let Some(here) = items.at(p) {
        return advance(items, behavior, skips, Some(here), n);
    }
    if n == 0 {
        return Err(Miss::NotHere);
    }
    let keep = walkable(behavior, skips);
    let first = if n > 0 {
        items.next_after(p, &keep)
    } else {
        items.prev_before(p, &keep)
    };
    let first = first.ok_or(Miss::off(n > 0))?;
    advance(items, behavior, skips, Some(first), n - n.signum())
}

pub fn step_from_point(
    ed: &Editor,
    buf: BufferId,
    view: ViewId,
    p: Pos,
    n: i64,
) -> Result<ItemKey, CmdError> {
    let buffer = ed
        .buffers
        .get(buf)
        .ok_or_else(|| missed(ed, buf, Miss::NotHere))?;
    let behavior = behavior_of(ed, buf);
    step_at(&buffer.items, behavior.as_deref(), &skips(ed, buf, view), p, n)
        .map_err(|miss| missed(ed, buf, miss))
}

pub fn select(cx: &mut Cx<'_>, view: ViewId, buf: BufferId, key: ItemKey) {
    let now = cx.services().clock.now();
    let ed = cx.editor();
    let ns = decor::namespace(ed, ARROW_NAMESPACE);
    let face = ed.reg.faces.id(ARROW_FACE);
    let flash_until = match opt(ed, MESSAGE_HIGHLIGHT, buf, view) {
        MessageHighlight::Flash => flash_length(ed).map(|length| now + length),
        MessageHighlight::Keep | MessageHighlight::None => None,
    };
    let showing = ed
        .views
        .get(view)
        .filter(|v| v.buffer == buf)
        .map(|_| view)
        .or_else(|| shown(ed, buf));
    let Some(buffer) = ed.buffers.get_mut(buf) else {
        return;
    };
    buffer.ext.get_or_default::<Cursor>().key = Some(key);
    let start = buffer.items.range(key).map_or(0, |r| r.start);
    if let Some(item) = buffer.items.get_mut(key) {
        item.flags |= ItemFlags::VISITED;
    }
    let arrow = face.map(|face| Decoration {
        range: start..start,
        kind: DecorKind::Fringe {
            side: FringeSide::Left,
            item: FringeItem {
                bitmap: FringeBitmap::RightTriangle,
                face,
                priority: 10,
            },
        },
        priority: 10,
        scope: DecorScope::Buffer,
        gravity: (Gravity::Left, Gravity::Left),
        evaporate: false,
        data: None,
    });
    buffer
        .derived()
        .decor
        .replace(ns, None, arrow.into_iter().collect());
    flash_line(ed, buf, flash_until);
    if let Some(showing) = showing {
        goto_item(cx, showing, buf, key);
    }
}

fn flash_line(ed: &mut Editor, buf: BufferId, until: Option<Instant>) {
    end_flash(ed);
    let Some(until) = until else {
        return;
    };
    // Due timers are taken as a batch before they run, so a cancelled one may still fire. It ends
    // only a flash that is due, leaving a newer one in place until its deadline.
    let fade = Callback::Rust(Rc::new(move |cx: &mut Cx<'_>, _: &[Value]| {
        let now = cx.services().clock.now();
        let cursor = cx
            .editor()
            .buffers
            .get_mut(buf)
            .and_then(|b| b.ext.get_mut::<Cursor>());
        if let Some(cursor) = cursor
            && cursor.flash.is_some_and(|(end, _)| end <= now)
        {
            cursor.flash = None;
        }
        Ok(Value::Nil)
    }));
    let Some(cursor) = ed.buffers.get_mut(buf).map(|b| b.ext.get_or_default::<Cursor>()) else {
        return;
    };
    cursor.flash = Some((until, ed.timers.add(until, None, fade)));
    ed.ext.get_or_default::<Walks>().flashing = Some(buf);
    target::watch_commands(ed);
}

pub(super) fn end_flash(ed: &mut Editor) {
    let Some(list) = ed.ext.get_mut::<Walks>().and_then(|w| w.flashing.take()) else {
        return;
    };
    let flash = ed
        .buffers
        .get_mut(list)
        .and_then(|b| b.ext.get_mut::<Cursor>())
        .and_then(|c| c.flash.take());
    if let Some((_, timer)) = flash {
        ed.timers.cancel(timer);
    }
}

pub async fn show_item(core: &AsyncCx, view: ViewId, buf: BufferId, key: ItemKey, how: Visit) -> CmdResult {
    core.update(|cx| select(cx, view, buf, key))?;
    target::visit_item(core, buf, key, how).await?;
    core.update(|cx| {
        let ed = cx.editor();
        let landed = if how == Visit::Preview {
            view
        } else {
            target::selected_window(ed).unwrap_or(view)
        };
        remember(ed, buf, landed);
    })?;
    Ok(())
}

fn remember(ed: &mut Editor, buf: BufferId, view: ViewId) {
    let landed = ed.views.get(view).map(|v| v.buffer).filter(|&b| b != buf);
    let walks = ed.ext.get_or_default::<Walks>();
    walks.last = Some(buf);
    if let Some(buffer) = landed.and_then(|id| ed.buffers.get_mut(id)) {
        buffer.ext.insert(Reached);
    }
}

fn skips(ed: &Editor, buf: BufferId, view: ViewId) -> Skips {
    Skips {
        threshold: u8::try_from(opt(ed, SKIP_THRESHOLD, buf, view)).unwrap_or(u8::MAX),
        visited: opt(ed, SKIP_VISITED, buf, view),
        same_location: opt(ed, SKIP_SAME_LOCATION, buf, view),
    }
}

/// A display rule may select the popup even when a preview should keep focus.
fn show_list(cx: &mut Cx<'_>, view: ViewId, list: BufferId, select_target: bool) {
    let params = DisplayParams {
        select: false,
        ..DisplayParams::POPUP
    };
    display_buffer(cx, list, DisplayAction::BottomPopup, params);
    let ed = cx.editor();
    if !select_target && target::selected_window(ed) != Some(view) {
        let _ = ops::select(ed, view);
    }
}

/// Check focus after showing the list so the target doesn't replace it in a selected popup.
fn visit_of(ed: &Editor, list: BufferId, select_target: bool) -> Visit {
    let in_list = target::selected_window(ed)
        .and_then(|v| ed.views.get(v))
        .is_some_and(|v| v.buffer == list);
    match (select_target, in_list) {
        (false, _) => Visit::Preview,
        (true, true) => Visit::Other,
        (true, false) => Visit::Here,
    }
}

pub async fn walk(core: &AsyncCx, view: ViewId, n: i64, reset: bool, select_target: bool) -> CmdResult {
    let (list, key, how) = core.update(|cx| -> Result<_, CmdError> {
        let ed = cx.editor();
        let here = ed.views.get(view).map(|v| v.buffer);
        let list = find_buffer(ed, here).ok_or_else(|| CmdError::user("No buffers contain locations"))?;
        ed.flush(list);
        let from_list = here == Some(list);
        let behavior = behavior_of(ed, list);
        let skips = skips(ed, list, view);
        let buffer = ed
            .buffers
            .get(list)
            .ok_or_else(|| CmdError::user("No buffers contain locations"))?;
        // Ignore where output left point until the first walk. Zero revisits the current locus.
        let walked = current(ed, list).is_some();
        let point = from_list.then(|| ed.views.get(view).map(|v| v.sels.primary().head));
        let key = match point.flatten().filter(|_| walked && !reset && n != 0) {
            Some(p) => step_at(&buffer.items, behavior.as_deref(), &skips, p, n),
            None => {
                let from = if reset { None } else { current(ed, list) };
                let n = if reset { n.max(1) } else { n };
                advance(&buffer.items, behavior.as_deref(), &skips, from, n)
            }
        }
        .map_err(|miss| missed(ed, list, miss))?;
        let in_quick = crate::server::quick_frame(ed)
            .and_then(|id| ed.frames.get(id)?.tab())
            .is_some_and(|tab| {
                tab.windows()
                    .iter()
                    .any(|v| ed.views.get(*v).is_some_and(|v| v.buffer == list))
            });
        if !from_list && !in_quick && shown(ed, list).is_none() {
            show_list(cx, view, list, select_target);
        }
        select(cx, view, list, key);
        Ok((list, key, visit_of(cx.editor(), list, select_target)))
    })??;
    target::visit_item(core, list, key, how).await?;
    core.update(|cx| {
        let ed = cx.editor();
        let landed = target::selected_window(ed).unwrap_or(view);
        remember(ed, list, landed);
        let name = ed
            .buffers
            .get(list)
            .map(|b| Arc::clone(b.name()))
            .unwrap_or_default();
        let what = match (reset, n) {
            (true, _) => "First",
            (false, 0) => "Current",
            (false, n) if n < 0 => "Previous",
            _ => "Next",
        };
        ed.message_literal(format!("{what} locus from {name}"));
    })?;
    Ok(())
}

fn count(prefix: Prefix) -> (i64, bool) {
    match prefix {
        Prefix::Universal(_) => (1, true),
        other => (other.numeric(), false),
    }
}

fn next(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    let (n, reset) = count(inv.prefix);
    Box::pin(async move { walk(&core, inv.view, n, reset, true).await })
}

fn previous(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    let (n, reset) = count(inv.prefix);
    Box::pin(async move { walk(&core, inv.view, n.saturating_neg(), reset, true).await })
}

fn first(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move { walk(&core, inv.view, 1, true, true).await })
}

fn next_no_select(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    let (n, reset) = count(inv.prefix);
    Box::pin(async move { walk(&core, inv.view, n, reset, false).await })
}

fn previous_no_select(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    let (n, reset) = count(inv.prefix);
    Box::pin(async move { walk(&core, inv.view, n.saturating_neg(), reset, false).await })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    let commands: [(&str, &str, super::grammar::AsyncHandler); 5] = [
        (
            "locus.next",
            "Visit the next location of the current locus list.",
            next,
        ),
        (
            "locus.previous",
            "Visit the previous location of the current locus list.",
            previous,
        ),
        (
            "locus.first",
            "Visit the first location of the current locus list.",
            first,
        ),
        (
            "locus.next_no_select",
            "Show the next location in another window, keeping the focus.",
            next_no_select,
        ),
        (
            "locus.previous_no_select",
            "Show the previous location in another window, keeping the focus.",
            previous_no_select,
        ),
    ];
    for (name, doc, run) in commands {
        reg.command(CommandDef::anywhere(name, doc, Handler::Async(run)))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use ned_base::ColumnUnit;

    use super::*;
    use crate::diagnostics::store::Severity;
    use crate::list::index::{FileRef, ItemKind, LocPos};

    fn message(severity: Severity, line: u32) -> Item {
        Item::new(ItemKind::Message { severity }).with_target(Target::Location {
            file: FileRef::Path(PathBuf::from("a.c")),
            at: LocPos::LineCol {
                line,
                col: 0,
                unit: ColumnUnit::Byte,
            },
            end: None,
        })
    }

    fn list(messages: &[(Severity, u32)]) -> (ItemIndex, Vec<ItemKey>) {
        let mut items = ItemIndex::default();
        let keys = messages
            .iter()
            .enumerate()
            .map(|(i, &(s, line))| items.insert(i * 10..i * 10 + 10, message(s, line)))
            .collect();
        (items, keys)
    }

    const SKIPS: Skips = Skips {
        threshold: 1,
        visited: false,
        same_location: true,
    };

    #[test]
    fn the_walk_skips_infos_and_repeated_locations() {
        let (items, keys) = list(&[
            (Severity::Error, 1),
            (Severity::Info, 2),
            (Severity::Warning, 3),
            (Severity::Error, 3),
            (Severity::Error, 9),
        ]);
        assert_eq!(advance(&items, None, &SKIPS, None, 1).ok(), Some(keys[0]));
        assert_eq!(
            advance(&items, None, &SKIPS, Some(keys[0]), 1).ok(),
            Some(keys[2]),
            "the info is skipped"
        );
        assert_eq!(
            advance(&items, None, &SKIPS, Some(keys[2]), 1).ok(),
            Some(keys[4]),
            "the error at the same line is skipped"
        );
        assert!(advance(&items, None, &SKIPS, Some(keys[4]), 1).is_err());
        assert_eq!(
            advance(&items, None, &SKIPS, Some(keys[4]), -2).ok(),
            Some(keys[0])
        );
        let none = Skips {
            threshold: 0,
            same_location: false,
            ..SKIPS
        };
        assert_eq!(advance(&items, None, &none, Some(keys[0]), 1).ok(), Some(keys[1]));
        let errors = Skips {
            threshold: 2,
            ..SKIPS
        };
        assert_eq!(
            advance(&items, None, &errors, Some(keys[0]), 1).ok(),
            Some(keys[3])
        );
    }
}
