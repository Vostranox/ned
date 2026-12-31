// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Clipboard scenarios use an in-memory clipboard until `slow(ms)` installs delayed reads.
//! Keys that read the slow clipboard need `wait()` to let the command release the input gate.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use futures_util::FutureExt;
use ned_core::command::{Args, CmdError, CmdFlags, CmdResult, CommandDef, DelSel, Handler, Invocation};
use ned_core::cx::{AsyncCx, Cx};
use ned_core::keymap::Binding;
use ned_core::registry::{OwnerClass, Registrar};
use ned_core::select::{SelCx, goal, ops};
use ned_core::value::Value;
use ned_core::{kill, select};
use ned_display::{
    ClipError, ClipRequest, ClipRequests, ClipSelection, ClipboardClient, InputEvent, UiMsg, WriteOpts,
    clipboard_channel,
};
use ned_text::Selection;
use parking_lot::Mutex;

use crate::assemble::ServiceOverrides;
use crate::headless::harness::Harness;

const WAIT: Duration = Duration::from_secs(5);

pub fn services() -> ServiceOverrides {
    ServiceOverrides::default()
}

/// Types `keys` with a clipboard that leaves the next read for the test to answer.
pub fn pending_read(h: &mut Harness, keys: &str) -> Option<ned_display::ClipReply> {
    let (client, requests) = clipboard_channel();
    h.send(UiMsg::Clipboard(client)).settle();
    // Discard any read made on focus before the paste.
    while requests.try_recv().is_some() {}
    h.keys(keys);
    std::iter::from_fn(|| requests.try_recv()).find_map(|request| match request {
        ClipRequest::Read { reply, .. } => Some(reply),
        ClipRequest::Write { .. } | ClipRequest::ReadImage { .. } => None,
    })
}

pub fn call(h: &mut Harness, call: &str, args: Vec<Value>) -> Result<Value, String> {
    match call {
        "install" => {
            h.update(install_commands)?;
            Ok(Value::Nil)
        }
        "copy_elsewhere" => {
            let text = args
                .first()
                .and_then(Value::as_str)
                .ok_or("copy_elsewhere takes a text")?;
            copy_elsewhere(h, text)?;
            Ok(Value::Nil)
        }
        "clipboard" => Ok(clipboard(h).map_or(Value::Nil, |t| Value::Str(Arc::from(t)))),
        "wait_for" => {
            let text = args
                .first()
                .and_then(Value::as_str)
                .ok_or("wait_for takes a text")?;
            h.wait_for(|h| clipboard(h).as_deref() == Some(text), WAIT)
                .map_err(|_| format!("expected clipboard {text:?}, got {:?}", clipboard(h)))?;
            Ok(Value::Nil)
        }
        "without_primary" => {
            fake(h)?.lock().without_primary = true;
            Ok(Value::Nil)
        }
        "slow" => {
            let ms = args
                .first()
                .and_then(Value::as_int)
                .and_then(|ms| u64::try_from(ms).ok())
                .ok_or("slow takes milliseconds")?;
            fake(h)?.lock().delay = Duration::from_millis(ms);
            Ok(Value::Nil)
        }
        "wait" => {
            h.wait_for(|h| h.core().activity().gate_open, WAIT)
                .map_err(|_| "the command still holds the gate".to_owned())?;
            h.settle();
            Ok(Value::Nil)
        }
        "state" => Ok(h.update(state)),
        _ => Err(super::unknown("clip", call)),
    }
}

#[derive(Debug, Default)]
struct FakeState {
    clipboard: Option<String>,
    primary: Option<String>,
    without_primary: bool,
    delay: Duration,
    generation: u64,
    delivered: u64,
}

impl FakeState {
    fn selection(&mut self, selection: ClipSelection) -> Result<&mut Option<String>, ClipError> {
        match selection {
            ClipSelection::Clipboard => Ok(&mut self.clipboard),
            ClipSelection::Primary if self.without_primary => Err(ClipError::Unavailable),
            ClipSelection::Primary => Ok(&mut self.primary),
        }
    }
}

#[derive(Clone, Debug)]
struct FakeClip(Arc<Mutex<FakeState>>);

fn installed(h: &Harness) -> Option<Arc<Mutex<FakeState>>> {
    h.core()
        .read(|r| r.editor().ext.get::<FakeClip>().cloned())
        .ok()
        .flatten()
        .map(|FakeClip(state)| state)
}

fn fake(h: &mut Harness) -> Result<Arc<Mutex<FakeState>>, String> {
    if let Some(state) = installed(h) {
        return Ok(state);
    }
    let (client, requests) = clipboard_channel();
    let state = Arc::new(Mutex::new(FakeState {
        clipboard: clipboard(h),
        ..FakeState::default()
    }));
    let served = Arc::clone(&state);
    ned_base::thread::builder()
        .name("ned-clip-fake".into())
        .spawn(move || serve(&requests, &served))
        .map_err(|err| format!("cannot start the fake clip thread: {err}"))?;
    h.send(UiMsg::Clipboard(client));
    let fake = FakeClip(Arc::clone(&state));
    h.update(|cx| cx.editor().ext.insert(fake));
    Ok(state)
}

fn answer(
    state: &Mutex<FakeState>,
    selection: ClipSelection,
    generation: u64,
    reply: ned_display::ClipReply,
    text: Result<String, ClipError>,
) {
    // A reader can time out during the delay. Only a successful reply counts as delivered.
    if reply.send(text).is_ok() && selection == ClipSelection::Clipboard {
        state.lock().delivered = generation;
    }
}

fn serve(requests: &ClipRequests, state: &Mutex<FakeState>) {
    while let Some(request) = requests.recv_blocking() {
        if request.is_abandoned() {
            continue;
        }
        match request {
            ClipRequest::Read { selection, reply, .. } => {
                let (delay, text, generation) = {
                    let mut st = state.lock();
                    let text = st
                        .selection(selection)
                        .and_then(|slot| slot.clone().ok_or(ClipError::Empty));
                    (st.delay, text, st.generation)
                };
                if !delay.is_zero() {
                    thread::sleep(delay);
                }
                answer(state, selection, generation, reply, text);
            }
            ClipRequest::ReadImage { reply, .. } => {
                let _ = reply.send(Err(ClipError::Empty));
            }
            ClipRequest::Write {
                selection,
                text,
                reply,
                ..
            } => {
                let result = state
                    .lock()
                    .selection(selection)
                    .map(|slot| *slot = Some(text.to_string()));
                reply.send(result);
            }
        }
    }
}

fn memory(h: &Harness) -> &ClipboardClient {
    &h.core().services().clipboard
}

fn clipboard(h: &Harness) -> Option<String> {
    match installed(h) {
        Some(fake) => fake.lock().clipboard.clone(),
        // The in-memory clipboard answers at once.
        None => memory(h)
            .read(ClipSelection::Clipboard)
            .now_or_never()
            .and_then(Result::ok),
    }
}

/// Cycle focus to refresh the clipboard cache after an external copy.
fn copy_elsewhere(h: &mut Harness, text: &str) -> Result<(), String> {
    let fake = installed(h);
    let generation = match &fake {
        Some(fake) => {
            let mut st = fake.lock();
            st.clipboard = Some(text.to_owned());
            st.generation += 1;
            st.generation
        }
        None => {
            memory(h).write(ClipSelection::Clipboard, Arc::from(text), WriteOpts::default());
            0
        }
    };
    let Some(frame) = h.update(|cx| cx.editor().focused_frame()) else {
        return Ok(());
    };
    for focused in [false, true] {
        h.send(UiMsg::Input(InputEvent::Focus { frame, focused }));
    }
    if let Some(fake) = fake {
        h.wait_for(move |_| fake.lock().delivered == generation, WAIT)
            .map_err(|_| "the focus-in read never reached the fake clipboard".to_owned())?;
        h.settle();
    }
    Ok(())
}

/// Positions are zero-based byte offsets. The newest kill comes first.
fn state(cx: &mut Cx<'_>) -> Value {
    let ed = cx.editor();
    let Some(view) = ed.focused_frame().and_then(|f| ed.focused_view(f)) else {
        return Value::Nil;
    };
    let b = ed.views[view].buffer;
    ed.flush(b);
    let text = buffer_text(ed, b);
    let sels = &ed.views[view].sels;
    let primary = *sels.primary();
    let pos = |p: usize| Value::Int(i64::try_from(p).unwrap_or(i64::MAX));
    let ring: Vec<Value> = ed.kill.iter().map(|e| Value::Str(e.joined())).collect();
    let fields = [
        ("text", Value::Str(Arc::from(text))),
        ("head", pos(primary.head)),
        ("mark", primary.mark.map_or(Value::Nil, pos)),
        ("active", Value::Bool(sels.region.is_active())),
        ("rect", Value::Bool(sels.rect)),
        ("count", pos(sels.len())),
        ("ring", Value::List(ring.into())),
    ];
    super::map(fields)
}

type ModelCommand = (
    &'static str,
    &'static str,
    &'static str,
    Handler,
    CmdFlags,
    Option<DelSel>,
);

fn install_commands(cx: &mut Cx<'_>) -> Result<(), String> {
    let ed = cx.editor();
    if ed.reg.commands.id("clip.set_mark").is_some() {
        return Ok(());
    }
    let writes = CmdFlags::REQUIRES_WRITABLE;
    let commands: [ModelCommand; 17] = [
        (
            "clip.set_mark",
            "C-SPC",
            "Set the mark; a repeat toggles the region.",
            Handler::Sync(set_mark),
            CmdFlags::empty(),
            None,
        ),
        (
            "clip.exchange",
            "C-x C-x",
            "Exchange point and mark.",
            Handler::Sync(exchange),
            CmdFlags::empty(),
            None,
        ),
        (
            "clip.kill_region",
            "C-w",
            "Kill the region.",
            Handler::Async(kill_region),
            CmdFlags::KILL | writes,
            None,
        ),
        (
            "clip.copy",
            "M-w",
            "Copy the region.",
            Handler::Async(copy),
            CmdFlags::empty(),
            None,
        ),
        (
            "clip.kill_line",
            "C-k",
            "Kill the rest of the line.",
            Handler::Sync(kill_line),
            CmdFlags::KILL | writes,
            None,
        ),
        (
            "clip.kill_word",
            "M-d",
            "Kill a word forward.",
            Handler::Sync(kill_word),
            CmdFlags::KILL | writes,
            None,
        ),
        (
            "clip.backward_kill_word",
            "M-DEL",
            "Kill a word backward.",
            Handler::Sync(backward_kill_word),
            CmdFlags::KILL | writes,
            None,
        ),
        (
            "clip.yank",
            "C-y",
            "Yank the newest kill.",
            Handler::Async(yank),
            CmdFlags::YANK | writes,
            Some(DelSel::Yank),
        ),
        (
            "clip.yank_pop",
            "M-y",
            "Replace the yank with an older kill.",
            Handler::Sync(yank_pop),
            CmdFlags::YANK | writes,
            None,
        ),
        (
            "clip.backspace",
            "<backspace>",
            "Delete backward.",
            Handler::Each(backspace),
            writes,
            Some(DelSel::Supersede),
        ),
        (
            "clip.delete",
            "<delete>",
            "Delete forward.",
            Handler::Each(delete),
            writes,
            None,
        ),
        (
            "clip.newline",
            "<f5>",
            "Insert a newline.",
            Handler::Each(newline),
            writes,
            Some(DelSel::Replace),
        ),
        (
            "clip.insert_keep",
            "<f6>",
            "Insert k, keeping the region.",
            Handler::Each(insert_keep),
            CmdFlags::KEEP_SELECTION | writes,
            None,
        ),
        (
            "clip.forward",
            "<right>",
            "Move forward, shift-selecting.",
            Handler::Each(forward),
            CmdFlags::SHIFT_SELECT | CmdFlags::KEEP_GOAL,
            None,
        ),
        (
            "clip.cursor_below",
            "<f8>",
            "Add a cursor on the next line, same column.",
            Handler::Sync(cursor_below),
            CmdFlags::KEEP_GOAL,
            None,
        ),
        (
            "clip.cursors_down",
            "<f9>",
            "Add a cursor at the start of every line below the last one.",
            Handler::Async(cursors_down),
            CmdFlags::empty(),
            None,
        ),
        (
            "clip.push_jump",
            "<f7>",
            "Record a jump.",
            Handler::Sync(push_jump),
            CmdFlags::empty(),
            None,
        ),
    ];
    let unit = ed.units.open("clip");
    let mut reg = Registrar::new(ed, unit, OwnerClass::User);
    for (name, keys, doc, handler, flags, delsel) in commands {
        reg.command(CommandDef {
            delsel,
            ..CommandDef::anywhere(name, doc, handler).with_flags(flags)
        })
        .map_err(|err| err.to_string())?;
        reg.bind("global", keys, Binding::command(name))
            .map_err(|err| err.to_string())?;
    }
    Ok(())
}

fn set_mark(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    ops::set_mark(cx, inv)
}

fn exchange(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    ops::exchange(cx, inv)
}

fn kill_region(core: AsyncCx, inv: Invocation, _args: Args) -> Pin<Box<dyn Future<Output = CmdResult>>> {
    Box::pin(async move { kill::kill(&core, &inv).await })
}

fn copy(core: AsyncCx, inv: Invocation, _args: Args) -> Pin<Box<dyn Future<Output = CmdResult>>> {
    Box::pin(async move { kill::copy(&core, &inv).await })
}

/// Kills the rest of the line, or through the newline when only blanks are left.
fn kill_line(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    kill::kill_each(cx, inv, false, |s| {
        let head = s.selection().head;
        let text = text_of(s);
        let eol = text[head..].find('\n').map_or(text.len(), |i| head + i);
        if head == text.len() {
            return Err(CmdError::user("End of buffer"));
        }
        let blank = text[head..eol].trim().is_empty();
        Ok(Some(if blank && eol < text.len() {
            head..eol + 1
        } else {
            head..eol
        }))
    })
}

fn kill_word(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    kill::kill_each(cx, inv, false, |s| {
        let head = s.selection().head;
        let text = text_of(s);
        let rest = &text[head..];
        let start = rest.find(char::is_alphanumeric).unwrap_or(rest.len());
        let end = rest[start..]
            .find(|c: char| !c.is_alphanumeric())
            .map_or(rest.len(), |i| start + i);
        Ok(Some(head..head + end))
    })
}

fn backward_kill_word(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    kill::kill_each(cx, inv, true, |s| {
        let head = s.selection().head;
        let text = text_of(s);
        let before = &text[..head];
        let mut chars = before.char_indices().rev();
        let _ = chars.find(|(_, ch)| ch.is_alphanumeric());
        let start = chars
            .find(|(_, ch)| !ch.is_alphanumeric())
            .map_or(0, |(i, ch)| i + ch.len_utf8());
        Ok(Some(start..head))
    })
}

fn yank(core: AsyncCx, inv: Invocation, _args: Args) -> Pin<Box<dyn Future<Output = CmdResult>>> {
    Box::pin(async move { kill::yank(&core, &inv).await })
}

fn yank_pop(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    kill::yank_pop(cx, inv, 1)
}

fn backspace(s: &mut SelCx<'_, '_>, _args: &Args) -> CmdResult {
    let head = s.selection().head;
    let text = text_of(s);
    let Some(prev) = text[..head].char_indices().next_back().map(|(i, _)| i) else {
        return Err(CmdError::user("Beginning of buffer"));
    };
    s.delete(prev..head)
        .map(drop)
        .map_err(|e| CmdError::user(e.to_string()))
}

fn delete(s: &mut SelCx<'_, '_>, _args: &Args) -> CmdResult {
    let head = s.selection().head;
    let text = text_of(s);
    let Some(c) = text[head..].chars().next() else {
        return Err(CmdError::user("End of buffer"));
    };
    s.delete(head..head + c.len_utf8())
        .map(drop)
        .map_err(|e| CmdError::user(e.to_string()))
}

fn newline(s: &mut SelCx<'_, '_>, _args: &Args) -> CmdResult {
    s.insert("\n").map_err(|e| CmdError::user(e.to_string()))
}

fn insert_keep(s: &mut SelCx<'_, '_>, _args: &Args) -> CmdResult {
    s.insert("k").map_err(|e| CmdError::user(e.to_string()))
}

fn forward(s: &mut SelCx<'_, '_>, _args: &Args) -> CmdResult {
    let head = s.selection().head;
    let text = text_of(s);
    let next = text[head..].chars().next().map_or(head, |c| head + c.len_utf8());
    s.set_head(next);
    Ok(())
}

fn cursor_below(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    ed.flush(inv.buffer);
    let text = ed
        .buffers
        .get(inv.buffer)
        .map(|b| b.text().clone())
        .unwrap_or_default();
    let tab = ned_core::option::opt(ed, ned_core::option::TAB_WIDTH, inv.buffer, inv.view);
    let sels = &mut ed.views[inv.view].sels;
    let last = *sels
        .as_slice()
        .last()
        .ok_or_else(|| CmdError::user("No cursor"))?;
    let (head, goal) =
        goal::move_logical(&text, &last, 1, tab).ok_or_else(|| CmdError::user("End of buffer"))?;
    sels.add(Selection {
        head,
        mark: None,
        goal: Some(goal),
    });
    Ok(())
}

fn cursors_down(core: AsyncCx, inv: Invocation, _args: Args) -> Pin<Box<dyn Future<Output = CmdResult>>> {
    Box::pin(async move {
        let new = core.update(|cx| {
            let ed = cx.editor();
            ed.flush(inv.buffer);
            let text = ed
                .buffers
                .get(inv.buffer)
                .map(|b| b.text().clone())
                .unwrap_or_default();
            let last = ed.views[inv.view].sels.as_slice().last().map_or(0, |s| s.head);
            (text.line_of(last) + 1..text.line_count())
                .map(|line| Selection::at(text.line_range(line).start))
                .collect::<Vec<_>>()
        })?;
        select::add_selections(&core, &inv, new).await
    })
}

fn push_jump(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    select::marks::push_jump(cx.editor(), inv.view)
}

/// Copying the whole buffer is cheap for these small scenarios.
fn text_of(s: &mut SelCx<'_, '_>) -> String {
    let b = s.buffer();
    buffer_text(s.cx().editor(), b)
}

fn buffer_text(ed: &ned_core::Editor, b: ned_base::BufferId) -> String {
    ed.buffers
        .get(b)
        .map(|buffer| buffer.text().slice(0..buffer.text().len()).to_string())
        .unwrap_or_default()
}
