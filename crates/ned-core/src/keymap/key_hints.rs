// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! A delayed card lists the pending prefix's continuations in the focused window. Paging
//! changes only the card. Continuing uses the original prefix and the current bindings.

use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use ned_base::{BufferId, FrameId, Kinded, TimerId, ViewId};
use ned_display::{Key, KeySeq};
use ned_text::Text;

use super::describe;
use super::resolve::{Lookup, Outcome, chord};
use crate::buffer::{BufferFlags, BufferKind, BufferSpec};
use crate::command::args::Args;
use crate::command::def::{CmdError, CmdResult, CommandDef, Handler};
use crate::command::dispatch::PendingKeysHook;
use crate::command::invocation::Invocation;
use crate::cx::Cx;
use crate::editor::Editor;
use crate::option::OptType;
use crate::option::provenance::Source;
use crate::option::scope::OptScope;
use crate::option::store::{SetRequest, set_now};
use crate::redisplay::{cells, cut};
use crate::registry::{RegisterError, Registrar};
use crate::runtime::task::TaskScope;
use crate::value::{Callback, Value};
use crate::view::float::{self, FloatAnchor, Z_TOASTS};

crate::declare_options! {
    /// Whether a prefix key that waits lists the keys that may follow it in the echo area (key hints).
    pub KEY_HINTS: bool = "keys.key_hints", default false, scopes GLOBAL, flags PERSIST;
    /// How long a prefix key waits before the key hints list its continuations, in milliseconds.
    pub KEY_HINTS_DELAY_MS: u32 = "keys.key_hints_delay_ms", default 1000, scopes GLOBAL,
        flags PERSIST, type OptType::Int { min: 0, max: 60_000 };
    /// The key that, after a prefix whose key hints fill more than a page, shows the paging keys; a prefix
    /// that binds the key itself keeps it. The key hints do not page while one of the three paging keys
    /// is in `keys.interrupt_keys`.
    pub KEY_HINTS_PAGE_KEY: Arc<str> = "keys.key_hints_page_key", default Arc::from("C-h"), scopes GLOBAL,
        flags PERSIST, type OptType::Key, apply check_one_key;
    /// The paging key that shows the key hints' next page.
    pub KEY_HINTS_NEXT_KEY: Arc<str> = "keys.key_hints_next_key", default Arc::from("n"), scopes GLOBAL,
        flags PERSIST, type OptType::Key, apply check_one_key;
    /// The paging key that shows the key hints' previous page.
    pub KEY_HINTS_PREVIOUS_KEY: Arc<str> = "keys.key_hints_previous_key", default Arc::from("p"),
        scopes GLOBAL, flags PERSIST, type OptType::Key, apply check_one_key;
}

fn check_one_key(_cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let desc = args.first().and_then(Value::as_str).unwrap_or_default();
    match chord(desc) {
        Some(_) => Ok(Value::Nil),
        None => Err(CmdError::user(format!("{desc:?} is not one key"))),
    }
}

pub const TOGGLE: &str = "keys.key_hints_toggle";

const CARD_BUFFER: &str = "key-hints";
const GAP: usize = 3;

#[derive(Default)]
struct KeyHints {
    /// The last lookup after the delay, even when no continuations remained.
    context: Option<(describe::BindingContext, FrameId, (usize, usize))>,
    timer: Option<TimerId>,
    pending: Option<KeySeq>,
    shown: Option<Shown>,
    card: Option<(ViewId, BufferId)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Paging {
    help: Key,
    next: Key,
    previous: Key,
}

struct Shown {
    prefix: KeySeq,
    context: describe::BindingContext,
    pages: Vec<Arc<str>>,
    page: usize,
    paging: Option<Paging>,
    choosing: bool,
}

fn enabled(ed: &Editor) -> bool {
    crate::option::opt(ed, KEY_HINTS, BufferId::default(), ViewId::default())
}

fn paging(cx: &mut Cx<'_>) -> Option<Paging> {
    let mut key = |decl| {
        let desc: Arc<str> = crate::option::opt(cx.editor(), decl, BufferId::default(), ViewId::default());
        chord(&desc).filter(|&key| !cx.gate().interrupts(&ned_display::KeyOrText::Chord(key)))
    };
    Some(Paging {
        help: key(KEY_HINTS_PAGE_KEY)?,
        next: key(KEY_HINTS_NEXT_KEY)?,
        previous: key(KEY_HINTS_PREVIOUS_KEY)?,
    })
}

struct Hook;

impl PendingKeysHook for Hook {
    fn consume(&self, cx: &mut Cx<'_>, key: Key) -> bool {
        page_key(cx, key)
    }

    fn changed(&self, cx: &mut Cx<'_>, pending: Option<&KeySeq>) {
        let ed = cx.editor();
        ed.ext.get_or_default::<KeyHints>().pending = pending.cloned();
        let Some(keys) = pending.filter(|_| enabled(ed)) else {
            clear(cx);
            return;
        };
        let ed = cx.editor();
        if ed.ext.get::<KeyHints>().is_some_and(|s| s.shown.is_some()) {
            list(cx, keys.clone());
        } else {
            wait(cx, keys.clone());
        }
    }
}

fn wait(cx: &mut Cx<'_>, keys: KeySeq) {
    let ms = crate::option::opt(
        cx.editor(),
        KEY_HINTS_DELAY_MS,
        BufferId::default(),
        ViewId::default(),
    );
    let delay = Duration::from_millis(u64::from(ms));
    let due = cx.services().clock.now() + delay;
    let ed = cx.editor();
    if let Some(timer) = ed.ext.get_or_default::<KeyHints>().timer.take() {
        ed.timers.cancel(timer);
    }
    let callback = Callback::Rust(Rc::new(move |cx: &mut Cx<'_>, _: &[Value]| {
        let state = cx.editor().ext.get_or_default::<KeyHints>();
        state.timer = None;
        if state.pending.as_ref() == Some(&keys) {
            list(cx, keys.clone());
        }
        Ok(Value::Nil)
    }));
    let timer = ed.timers.add(due, None, callback);
    ed.ext.get_or_default::<KeyHints>().timer = Some(timer);
}

/// Run the lookup under `AsyncCx::read` so all key predicates can run.
fn list(cx: &mut Cx<'_>, keys: KeySeq) {
    let ed = cx.editor();
    let Some(frame) = ed.focused_frame() else {
        return;
    };
    let Some(view) = ed.focused_view(frame) else {
        return;
    };
    let Some(context) = describe::BindingContext::capture(ed, view) else {
        return;
    };
    let room = card_room(cx, frame);
    cx.editor().ext.get_or_default::<KeyHints>().context = Some((context.clone(), frame, room));
    cx.spawn(TaskScope::QuitScoped, "key-hints", move |core| {
        Box::pin(async move {
            if let Ok(found) = core.read(|r| describe::continuations(r, &core, view, keys.keys())) {
                let _ = core.update(|cx| show(cx, frame, &keys, context, &found));
            }
        })
    });
}

fn show(cx: &mut Cx<'_>, frame: FrameId, keys: &KeySeq, context: describe::BindingContext, found: &[Lookup]) {
    let ed = cx.editor();
    let current = ed.ext.get::<KeyHints>().and_then(|s| s.pending.as_ref());
    if current != Some(keys) || !enabled(ed) {
        return;
    }
    let entries = entries(ed, found);
    if entries.is_empty() {
        ed.ext.get_or_default::<KeyHints>().shown = None;
        close_card(ed);
        return;
    }
    let paging = paging(cx).filter(|p| !found.iter().any(|l| l.keys.keys().last() == Some(&p.help)));
    let (cols, rows) = card_room(cx, frame);
    let pages = pages(&keys.to_string(), &entries, cols, rows, paging.map(|p| p.help));
    let ed = cx.editor();
    let old = ed
        .ext
        .get_or_default::<KeyHints>()
        .shown
        .take()
        .filter(|s| s.prefix == *keys);
    let page = old.as_ref().map_or(0, |s| s.page.min(pages.len() - 1));
    let paging = paging.filter(|_| pages.len() > 1);
    let choosing = paging.is_some() && old.is_some_and(|s| s.choosing);
    let shown = Shown {
        prefix: keys.clone(),
        context,
        pages,
        page,
        paging,
        choosing,
    };
    paint(cx, frame, &shown);
    cx.editor().ext.get_or_default::<KeyHints>().shown = Some(shown);
}

fn refresh(cx: &mut Cx<'_>) {
    let ed = cx.editor();
    let Some(state) = ed.ext.get::<KeyHints>() else {
        return;
    };
    let repaint = state.shown.is_some() && state.card.is_none();
    let Some((keys, old)) = state.pending.clone().zip(state.context.clone()) else {
        return;
    };
    if !enabled(ed) {
        clear(cx);
        return;
    }
    let frame = ed.focused_frame();
    let context = frame
        .and_then(|f| ed.focused_view(f))
        .and_then(|v| describe::BindingContext::capture(ed, v));
    if context.is_none() {
        close_card(ed);
    } else if repaint
        || context.as_ref() != Some(&old.0)
        || frame != Some(old.1)
        || card_room(cx, old.1) != old.2
    {
        list(cx, keys);
    }
}

fn page_key(cx: &mut Cx<'_>, key: Key) -> bool {
    let ed = cx.editor();
    let Some(frame) = ed.focused_frame() else {
        return false;
    };
    let Some(state) = ed.ext.get::<KeyHints>().filter(|s| s.shown.is_some()) else {
        return false;
    };
    let pending = state.pending.clone();
    let Some(mut shown) = ed.ext.get_mut::<KeyHints>().and_then(|s| s.shown.take()) else {
        return false;
    };
    // A stale card must let the prefix handle keys whose meaning may have changed.
    let current = pending.as_ref() == Some(&shown.prefix)
        && ed
            .focused_view(frame)
            .and_then(|view| describe::BindingContext::capture(ed, view))
            .is_some_and(|context| context == shown.context);
    if !current {
        cx.editor().ext.get_or_default::<KeyHints>().shown = Some(shown);
        return false;
    }
    if shown.paging.is_some() && shown.paging != paging(cx) {
        shown.paging = None;
        shown.choosing = false;
    }
    let handled = shown.paging.is_some_and(|p| {
        if shown.choosing {
            if key == p.next {
                shown.page = (shown.page + 1) % shown.pages.len();
            } else if key == p.previous {
                shown.page = (shown.page + shown.pages.len() - 1) % shown.pages.len();
            } else {
                shown.choosing = false;
                return false;
            }
            shown.choosing = false;
            true
        } else {
            shown.choosing = key == p.help;
            shown.choosing
        }
    });
    if handled {
        paint(cx, frame, &shown);
    }
    cx.editor().ext.get_or_default::<KeyHints>().shown = Some(shown);
    handled
}

fn paint(cx: &mut Cx<'_>, frame: FrameId, shown: &Shown) {
    if let Some(p) = shown.paging.filter(|_| shown.choosing) {
        let quit = cx.gate().interrupt_key();
        let text = format!(
            "{}- [{} of {}] {}: next page, {}: previous page, {quit}: quit",
            shown.prefix,
            shown.page + 1,
            shown.pages.len(),
            p.next,
            p.previous
        );
        put_text(cx.editor(), frame, &text);
    } else {
        put_text(cx.editor(), frame, &shown.pages[shown.page]);
    }
}

fn clear(cx: &mut Cx<'_>) {
    let ed = cx.editor();
    let Some(state) = ed.ext.get_mut::<KeyHints>() else {
        return;
    };
    state.shown = None;
    state.context = None;
    if let Some(timer) = state.timer.take() {
        ed.timers.cancel(timer);
    }
    close_card(ed);
}

/// Keep temporary hints out of `Messages`.
fn put_text(ed: &mut Editor, frame: FrameId, text: &str) {
    close_card(ed);
    let text = Text::from(text);
    let size = float::fit(&text, u16::MAX);
    let spec = BufferSpec::new(CARD_BUFFER, BufferKind::Special)
        .internal("key-hints")
        .with_text(text)
        .with_flags(BufferFlags::READ_ONLY | BufferFlags::NO_LINE_NUMBERS);
    let buffer = ed.create_buffer(spec);
    let anchor = FloatAnchor::Bottom;
    let Some(view) = float::open_sized(ed, frame, buffer, anchor, Z_TOASTS - 1, size) else {
        ed.kill_buffer(buffer);
        return;
    };
    let look = float::card_look(ed);
    float::set_card(ed, view, look);
    float::fill_lines(ed, buffer);
    ed.ext.get_or_default::<KeyHints>().card = Some((view, buffer));
}

fn close_card(ed: &mut Editor) {
    if let Some((view, buffer)) = ed.ext.get_mut::<KeyHints>().and_then(|s| s.card.take()) {
        float::close(ed, view);
        ed.kill_buffer(buffer);
    }
}

fn card_room(cx: &mut Cx<'_>, frame: FrameId) -> (usize, usize) {
    let (cols, rows) = echo_area_size(cx, frame);
    let card = float::card_cols(u32::try_from(cols).unwrap_or(u32::MAX));
    (usize::try_from(card).unwrap_or(usize::MAX), rows)
}

fn echo_area_size(cx: &mut Cx<'_>, frame: FrameId) -> (usize, usize) {
    let metrics = crate::view::frame::metrics_of(cx, frame);
    let cell_h = u32::from(metrics.cell_h.max(1));
    let Some(f) = cx.editor().frames.get(frame) else {
        return (80, 1);
    };
    let fringe = (crate::redisplay::frame_layout::FRINGE_PX * f.scale.max(0.25)).round() as u32;
    let cols = metrics.cols_in(f.size_px.0.saturating_sub(2 * fringe)).max(1);
    let frame_rows = (f.size_px.1 / cell_h).max(2);
    let windows_min = f.windows_min(f.tab(), &metrics);
    let rows = crate::view::frame::echo_rows(u16::MAX, frame_rows, windows_min, f.echo.max_percent());
    (
        usize::try_from(cols).unwrap_or(80),
        usize::try_from(rows).unwrap_or(1),
    )
}

fn entries(ed: &Editor, found: &[Lookup]) -> Vec<(String, String)> {
    let mut entries: Vec<(String, String)> = found
        .iter()
        .filter_map(|lookup| {
            let key = lookup.keys.keys().last()?.to_string();
            let what = match &lookup.outcome {
                Outcome::Command(id) => {
                    let def = ed.reg.commands.get(*id).filter(|d| d.unavailable.is_none())?;
                    match lookup.source.as_ref().map(|s| &s.effective().binding) {
                        Some(super::Binding::Command(call)) => describe::command_text(call),
                        _ => def.name.to_string(),
                    }
                }
                Outcome::Prefix => lookup
                    .prefix_map
                    .and_then(|map| ed.reg.keymaps.get(map))
                    .filter(|map| !map.implicit_prefix)
                    .map(describe::prefix_label)
                    .map_or_else(|| "+prefix".to_owned(), |label| format!("+{label}")),
                Outcome::Unknown(name) => name.to_string(),
                Outcome::Undefined | Outcome::Aborted => return None,
            };
            Some((key, what))
        })
        .collect();
    entries.sort_by(|(a, _), (b, _)| {
        let chord = |k: &str| k.len() > 1 && k.contains('-');
        (chord(a), a.to_lowercase(), a).cmp(&(chord(b), b.to_lowercase(), b))
    });
    entries
}

fn pages(
    prefix: &str,
    entries: &[(String, String)],
    cols: usize,
    rows: usize,
    paging: Option<Key>,
) -> Vec<Arc<str>> {
    let items: Vec<String> = entries
        .iter()
        .map(|(key, what)| format!("{key} → {}", cut(what, describe::MAX_DESCRIPTION)))
        .collect();
    let width = items.iter().map(|i| cells(i)).max().unwrap_or(1).min(cols);
    let columns = ((cols + GAP) / (width + GAP)).max(1);
    let body = rows.saturating_sub(1).max(1);
    let per_page = columns * body;
    let count = items.len().div_ceil(per_page).max(1);
    items
        .chunks(per_page)
        .enumerate()
        .map(|(n, chunk)| {
            let mut text = format!("{prefix}-");
            if count > 1 {
                text.push_str(&format!(" [{} of {count}]", n + 1));
                if let Some(key) = paging {
                    text.push_str(&format!(" {key}: pages"));
                }
            }
            let height = chunk.len().div_ceil(columns);
            for row in 0..height {
                text.push('\n');
                let mut line = String::new();
                for column in 0..columns {
                    let Some(item) = chunk.get(column * height + row) else {
                        break;
                    };
                    if column > 0 {
                        let pad = width + GAP - cells(&chunk[(column - 1) * height + row]).min(width);
                        line.push_str(&" ".repeat(pad));
                    }
                    line.push_str(&cut(item, width));
                }
                text.push_str(line.trim_end());
            }
            Arc::from(text)
        })
        .collect()
}

fn toggle(cx: &mut Cx<'_>, _inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    let option = ed
        .reg
        .options
        .id(KEY_HINTS.name)
        .ok_or_else(|| CmdError::user("The key hints' option is not defined"))?;
    let on = !enabled(ed);
    let request = SetRequest {
        option,
        scope: OptScope::Global,
        value: Some(Value::Bool(on)),
        source: Source::Session,
    };
    set_now(cx, request).map_err(|err| CmdError::failed(err.kind(), &err))?;
    cx.editor()
        .message(if on { "Key hints on" } else { "Key hints off" });
    Ok(())
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    reg.command(CommandDef::anywhere(
        TOGGLE,
        "Turn key hints on or off: a prefix key that waits lists the keys that may follow it.",
        Handler::Sync(toggle),
    ))?;
    reg.pending_keys(Rc::new(Hook));
    reg.background("keys.hints", refresh);
    Ok(())
}
