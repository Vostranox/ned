// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Terminal scenarios use real PTYs and wall-clock waits. Stale input reuses a UI snapshot
//! but still checks each key against the live route epoch.

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use ned_base::{FaceId, InputSeq, ViewId};
use ned_core::term::TermWaker;
use ned_core::value::Value;
use ned_display::route::HeldKeys;
use ned_display::{
    CellRange, InputEvent, InputOrigin, KeyInput, KeyboardOpts, Snapshot, TermRows, UiMsg, ViewContent,
    chord_of,
};
use ned_term::manager::{self, TermListener};
use ned_term::record::{TermEvent, TerminalShared};
use ned_vt::{TermSize, TerminalBackend};

use super::{duration_from_ms, map, process_services};
use crate::assemble::ServiceOverrides;
use crate::headless::harness::{Harness, call_limit};

/// Stay above the harness UI's input numbers so `routed_seq` tracks these keys.
const FIRST_SEQ: u64 = 1 << 40;

#[derive(Default)]
pub(in crate::headless) struct Typing {
    next: u64,
    last_routed: InputSeq,
    keys: HeldKeys,
    held: Option<Arc<Snapshot>>,
    wakes: Arc<AtomicU64>,
    heard: HashMap<String, Heard>,
}

/// Last output sequence and grid size when the core received it.
type Heard = Rc<Cell<Option<(u64, TermSize)>>>;

pub fn services() -> ServiceOverrides {
    process_services(|err| {
        tracing::warn!(target: "ned_app", %err, "the term scenarios run without processes");
    })
}

pub fn call(h: &mut Harness, call: &str, args: Vec<Value>) -> Result<Value, String> {
    match call {
        "engine" => Ok(Value::from(engine())),
        "screen" => screen(h, buffer_arg(&args)?).map(|s| Value::from(s.as_str())),
        "wait_screen" => {
            let (name, needle, limit) = match &args[..] {
                [name, needle, ms] => (name.as_str(), needle.as_str(), duration_from_ms(ms)),
                _ => (None, None, None),
            };
            let (Some(name), Some(needle), Some(limit)) = (name, needle, limit) else {
                return Err("wait_screen takes a buffer, text and milliseconds".into());
            };
            Ok(Value::Bool(h.wait_settled(
                |h| screen(h, name).is_ok_and(|s| s.contains(needle)),
                limit,
            )))
        }
        "marks" => marks(h, buffer_arg(&args)?),
        "wait_exit" => {
            let name = buffer_arg(&args)?;
            let limit = args
                .get(1)
                .and_then(duration_from_ms)
                .ok_or("wait_exit takes a buffer and milliseconds")?;
            Ok(Value::Bool(h.wait_settled(
                |h| terminal_state(h, name) == Some(ned_display::TermState::Exited),
                limit,
            )))
        }
        "type" => type_keys(h, &args),
        "hold_route" => {
            h.typing.held = Some(Arc::clone(h.snapshot()));
            Ok(Value::Nil)
        }
        "release" => release(h, &args),
        "watch_wakes" => {
            let wakes = Arc::clone(&h.typing.wakes);
            wakes.store(0, Ordering::SeqCst);
            h.update(|cx| {
                cx.editor().ext.insert(TermWaker(Arc::new(move |_| {
                    wakes.fetch_add(1, Ordering::SeqCst);
                })));
            });
            Ok(Value::Nil)
        }
        "wakes" => Ok(Value::Int(
            i64::try_from(h.typing.wakes.load(Ordering::SeqCst)).unwrap_or(i64::MAX),
        )),
        "watch_output" => watch_output(h, buffer_arg(&args)?),
        "wait_fitted" => {
            let name = buffer_arg(&args)?;
            let limit = args
                .get(1)
                .and_then(duration_from_ms)
                .ok_or("wait_fitted takes a buffer and milliseconds")?;
            let heard = h
                .typing
                .heard
                .get(name)
                .cloned()
                .ok_or_else(|| format!("wait_fitted needs watch_output({name}) first"))?;
            let shared = terminal(h, name)?;
            Ok(Value::Bool(
                h.wait_settled(|h| fitted(h, name, &shared, &heard), limit),
            ))
        }
        "pid" => pid(h, buffer_arg(&args)?),
        "group_alive" => Ok(Value::Bool(group_alive(pid_arg(&args)?))),
        "wait_gone" => {
            let pid = pid_arg(&args)?;
            let limit = args
                .get(1)
                .and_then(duration_from_ms)
                .ok_or("wait_gone takes a process id and milliseconds")?;
            Ok(Value::Bool(h.wait_settled(|_| !group_alive(pid), limit)))
        }
        "bytes" => {
            let path = args.first().and_then(Value::as_str).ok_or("bytes takes a path")?;
            read_text(path).map(|s| Value::from(s.as_str()))
        }
        "wait_bytes" => {
            let (path, expected, limit) = match &args[..] {
                [path, expected, ms] => (path.as_str(), expected.as_str(), duration_from_ms(ms)),
                _ => (None, None, None),
            };
            let (Some(path), Some(expected), Some(limit)) = (path, expected, limit) else {
                return Err("wait_bytes takes a path, the bytes and milliseconds".into());
            };
            let mut last = Err(format!("cannot read {path}"));
            let reached = h.wait_settled(
                |_| {
                    last = read_text(path);
                    last.as_deref() == Ok(expected)
                },
                limit,
            );
            if !reached && last.as_deref() == Ok(expected) {
                return Err(format!("reading {path} exceeded {limit:?}"));
            }
            last.map(|s| Value::from(s.as_str()))
        }
        _ => Err(super::unknown("term", call)),
    }
}

fn read_text(path: &str) -> Result<String, String> {
    let bytes = std::fs::read(path).map_err(|err| format!("cannot read {path}: {err}"))?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn engine() -> &'static str {
    match <ned_vt::Backend as TerminalBackend>::NAME {
        "null" => "null",
        _ => "ghostty",
    }
}

fn group_alive(leader: u32) -> bool {
    ned_platform::proc::Group::led_by(leader).is_ok_and(|group| group.exists())
}

fn pid_arg(args: &[Value]) -> Result<u32, String> {
    let pid = args
        .first()
        .and_then(Value::as_int)
        .ok_or("the call takes a process id")?;
    u32::try_from(pid).map_err(|_| "a process id is positive".to_owned())
}

fn buffer_arg(args: &[Value]) -> Result<&str, String> {
    args.first()
        .and_then(Value::as_str)
        .ok_or_else(|| "the call takes a terminal buffer's name".to_owned())
}

fn terminal_state(h: &Harness, name: &str) -> Option<ned_display::TermState> {
    h.core()
        .read(|r| {
            let ed = r.editor();
            let b = ed.buffers.by_name(name)?;
            manager::state(ed, b)
        })
        .ok()
        .flatten()
}

fn terminal(h: &Harness, name: &str) -> Result<Arc<TerminalShared>, String> {
    h.core()
        .read(|r| {
            let ed = r.editor();
            ed.buffers.by_name(name).and_then(|b| manager::terminal(ed, b))
        })
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("no terminal buffer {name}"))
}

fn screen(h: &Harness, name: &str) -> Result<String, String> {
    let shared = terminal(h, name)?;
    let mut rows = TermRows::default();
    let size = shared.size();
    rows.resize(size.cols, size.rows);
    // A probe must leave pending changes for the next presentation.
    ned_display::TermSource::copy(&*shared, &mut rows);
    Ok((0..rows.rows).fold(String::new(), |mut out, y| {
        out.push_str(&rows.row_text(y));
        out.push('\n');
        out
    }))
}

/// Subscribe before resizing to catch the reflow.
fn watch_output(h: &mut Harness, name: &str) -> Result<Value, String> {
    let shared = terminal(h, name)?;
    let heard = Heard::default();
    let seen = Rc::clone(&heard);
    let listener: TermListener = Rc::new(move |_, _, event| {
        if let TermEvent::Output { content_seq } = event {
            seen.set(Some((*content_seq, shared.size())));
        }
    });
    h.update(|cx| {
        let b = cx
            .editor()
            .buffers
            .by_name(name)
            .ok_or_else(|| format!("no terminal buffer {name}"))?;
        manager::subscribe(cx, b, listener).map_err(|err| err.to_string())
    })?;
    h.typing.heard.insert(name.to_owned(), heard);
    Ok(Value::Nil)
}

/// A matching grid alone doesn't mean the core has seen the reflow.
fn fitted(h: &Harness, name: &str, shared: &TerminalShared, heard: &Cell<Option<(u64, TermSize)>>) -> bool {
    let Some(view) = h
        .core()
        .read(|r| {
            let ed = r.editor();
            let view = ed.focused_view(ed.focused_frame()?)?;
            (ed.views.get(view)?.buffer == ed.buffers.by_name(name)?).then_some(view)
        })
        .ok()
        .flatten()
    else {
        return false;
    };
    let shown = h
        .snapshot()
        .frames
        .iter()
        .flat_map(|frame| frame.views.iter())
        .find(|v| v.id == view)
        .and_then(|v| match &v.content {
            ViewContent::Terminal(term) => Some((term.cols, term.rows)),
            ViewContent::Text(_) => None,
        });
    let size = shared.size();
    shown == Some((size.cols, size.rows)) && heard.get() == Some((shared.content_seq(), size))
}

fn marks(h: &mut Harness, name: &str) -> Result<Value, String> {
    h.settle();
    let view = h
        .update(|cx| {
            let ed = cx.editor();
            ed.buffers.by_name(name).and_then(|b| ed.view_showing(b))
        })
        .ok_or_else(|| format!("no window shows {name}"))?;
    let snapshot = Arc::clone(h.snapshot());
    let term = snapshot
        .frames
        .iter()
        .flat_map(|frame| frame.views.iter())
        .find(|v| v.id == view)
        .and_then(|v| match &v.content {
            ViewContent::Terminal(term) => Some(term),
            ViewContent::Text(_) => None,
        })
        .ok_or_else(|| format!("the shown frame has no terminal view of {name}"))?;
    let mut rows = TermRows::default();
    rows.resize(term.cols, term.rows);
    term.term.copy(&mut rows);
    let cells = |range: &CellRange| {
        let mut out = String::new();
        for y in range.start.0..=range.end.0.min(term.rows.saturating_sub(1)) {
            let from = if y == range.start.0 { range.start.1 } else { 0 };
            let to = if y == range.end.0 { range.end.1 } else { term.cols };
            if y > range.start.0 {
                out.push('\n');
            }
            out.push_str(&rows.row_cells(y, from, to));
        }
        out
    };
    let faces: Vec<Value> = h.update(|cx| {
        let faces = &cx.editor().reg.faces;
        term.overlay
            .marks
            .iter()
            .map(|(range, style)| {
                let face = faces
                    .name_of(FaceId(style.0))
                    .map_or_else(|| format!("style {}", style.0), ToString::to_string);
                map(vec![
                    ("text", Value::from(cells(range).as_str())),
                    ("face", Value::from(face.as_str())),
                ])
            })
            .collect()
    });
    Ok(Value::List(faces.into()))
}

/// Check the routed view in its own frame, including a held snapshot.
fn selected(h: &Harness, shown: &Snapshot) -> Option<ViewId> {
    let (frame, view) = h
        .core()
        .read(|r| {
            let ed = r.editor();
            let frame = ed.focused_frame()?;
            Some((frame, ed.focused_view(frame)?))
        })
        .ok()??;
    shown
        .frames
        .iter()
        .find(|f| f.id == frame)?
        .views
        .iter()
        .find(|v| v.id == view && v.selected)
        .map(|v| v.id)
}

fn type_keys(h: &mut Harness, args: &[Value]) -> Result<Value, String> {
    let spec = args.first().and_then(Value::as_str).ok_or("type takes keys")?;
    let option = |name: &str| match args.get(1) {
        Some(Value::Map(opts)) => opts.get(name).and_then(Value::as_bool).unwrap_or(false),
        _ => false,
    };
    let (stale, release) = (option("stale"), option("release"));
    let presses = KeyInput::try_spec(spec).map_err(|err| err.to_string())?;
    let epoch = h.core().services().route.clone();
    let held = if stale { h.typing.held.take() } else { None };
    let mut shown = held.unwrap_or_else(|| Arc::clone(h.snapshot()));
    let (mut bypassed, mut routed) = (0_i64, 0_i64);
    for mut key in presses {
        let Some(chord) = chord_of(&key, &KeyboardOpts::default()) else {
            continue;
        };
        if !stale {
            shown = Arc::clone(h.snapshot());
        }
        let route = shown.term_route.as_ref().filter(|route| {
            Some(route.view) == selected(h, &shown)
                && shown.routed_seq >= h.typing.last_routed
                && route.may_bypass(epoch.load(), chord.key().as_ref())
        });
        let seq = InputSeq(FIRST_SEQ + h.typing.next);
        h.typing.next += 1;
        if let Some(up) = h.typing.keys.key_up(&key.code) {
            h.queue(UiMsg::Input(up));
        }
        let went = h.typing.keys.dispatch(seq, &mut key, route.map(|r| &r.term));
        let up = if release {
            h.typing.keys.key_up(&key.code)
        } else {
            None
        };
        if went {
            bypassed += 1;
        } else {
            routed += 1;
            h.typing.last_routed = seq;
        }
        let event = InputEvent::Key {
            seq,
            key,
            chord,
            interrupt: None,
            bypassed: went,
            origin: InputOrigin::Interactive,
        };
        h.send(UiMsg::Input(event));
        if let Some(up) = up {
            h.send(UiMsg::Input(up));
        }
    }
    h.settle();
    Ok(map(vec![
        ("bypassed", Value::Int(bypassed)),
        ("routed", Value::Int(routed)),
    ]))
}

fn release(h: &mut Harness, args: &[Value]) -> Result<Value, String> {
    let name = buffer_arg(args)?;
    let spec = args
        .get(1)
        .and_then(Value::as_str)
        .ok_or("release takes a buffer and keys")?;
    let presses = KeyInput::try_spec(spec).map_err(|err| err.to_string())?;
    let shared = terminal(h, name)?;
    for key in presses {
        if h.typing
            .keys
            .press(&key.code)
            .is_some_and(|press| shared.holds_key(press))
        {
            if let Some(up) = h.typing.keys.key_up(&key.code) {
                h.send(UiMsg::Input(up));
            }
            return Ok(Value::Bool(true));
        }
    }
    Ok(Value::Bool(false))
}

fn pid(h: &mut Harness, name: &str) -> Result<Value, String> {
    let job = h
        .update(|cx| {
            let ed = cx.editor();
            let b = ed.buffers.by_name(name)?;
            manager::terminal(ed, b)?.job_handle().cloned()
        })
        .ok_or_else(|| format!("no terminal job in {name}"))?;
    let started = h
        .services_runtime()
        .block_on(async { tokio::time::timeout(call_limit(), job.started()).await });
    match started {
        Ok(Ok(pid)) => Ok(Value::Int(i64::from(pid))),
        _ => Err(format!("the program of {name} did not start")),
    }
}
