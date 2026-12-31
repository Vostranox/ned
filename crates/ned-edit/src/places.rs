// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Save file cursors on buffer kill and exit. Startup visits can precede the store read.

use std::path::PathBuf;
use std::time::SystemTime;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, Pos, ViewId};
use ned_core::event::EventKind;
use ned_core::files::visit::VISITED;
use ned_core::option::opt;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::task::TaskScope;
use ned_core::value::Value;
use ned_core::view::ViewRole;
use ned_core::{CmdError, Cx, Editor};
use ned_display::CorePhase;
use ned_text::{Selection, Text};

ned_core::declare_options! {
    /// Whether a file opens where its cursor was when its buffer was last killed or ned exited.
    /// Off by default. Positions are kept in the state directory's `places.json`.
    pub RESTORE_CURSOR: bool = "files.restore_cursor", default false, scopes GLOBAL, flags PERSIST,
        example true;
}

#[derive(Default)]
struct Waiting(Vec<BufferId>);

fn on(ed: &Editor) -> bool {
    opt(ed, RESTORE_CURSOR, BufferId::default(), ViewId::default())
}

/// The windows showing `buffer`, the frame's selected one first.
fn windows_of(ed: &Editor, buffer: BufferId) -> Vec<ViewId> {
    let selected = ed.focused_frame().and_then(|f| ed.focused_view(f));
    let mut views: Vec<ViewId> = ed
        .views
        .iter()
        .filter(|(_, v)| v.buffer == buffer && matches!(v.role, ViewRole::Window | ViewRole::Popup { .. }))
        .map(|(id, _)| id)
        .collect();
    views.sort_by_key(|id| Some(*id) != selected);
    views
}

fn place_of(ed: &mut Editor, buffer: BufferId) -> Option<(PathBuf, (u32, u32))> {
    ed.flush(buffer);
    let b = ed.buffers.get(buffer)?;
    let path = b.file.as_ref()?.path.clone();
    // The PDF viewer saves pages independently of `files.restore_cursor`.
    if crate::pdf::page(ed, buffer).is_some() {
        return None;
    }
    let shown = windows_of(ed, buffer)
        .first()
        .and_then(|view| ed.views.get(*view))
        .map(|v| v.sels.primary().head);
    let head = shown.or_else(|| b.last_sels.as_ref().map(|s| s.primary().head))?;
    Some((path, line_col(b.text(), head)))
}

/// Line and byte column.
fn line_col(text: &Text, at: Pos) -> (u32, u32) {
    let line = text.line_of(at);
    let col = at.saturating_sub(text.line_range(line).start);
    (line, u32::try_from(col).unwrap_or(u32::MAX))
}

fn leave(cx: &mut Cx<'_>, buffers: impl IntoIterator<Item = BufferId>) {
    let places: Vec<(PathBuf, (u32, u32))> = buffers
        .into_iter()
        .filter_map(|b| place_of(cx.editor(), b))
        .collect();
    cx.services().store.keep_places(&places, SystemTime::now());
}

fn buffer_of(args: &[Value]) -> Option<BufferId> {
    match args.first()? {
        Value::Map(map) => map.get("buffer")?.as_buffer(),
        value => value.as_buffer(),
    }
}

fn on_start(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    if on(cx.editor()) {
        cx.services().store.load_places();
    }
    Ok(Value::Nil)
}

/// Returning `nil` from a kill query would veto the kill.
fn on_kill(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if on(cx.editor())
        && let Some(buffer) = buffer_of(args)
    {
        leave(cx, [buffer]);
    }
    Ok(Value::Bool(true))
}

fn on_exit(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    let ed = cx.editor();
    if on(ed) {
        let files: Vec<BufferId> = ed
            .buffers
            .iter()
            .filter(|(_, b)| b.file.is_some())
            .map(|(id, _)| id)
            .collect();
        leave(cx, files);
    }
    Ok(Value::Nil)
}

fn on_visited(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let Some(buffer) = buffer_of(args).filter(|_| on(cx.editor())) else {
        return Ok(Value::Nil);
    };
    let Some(path) = cx
        .editor()
        .buffers
        .get(buffer)
        .and_then(|b| Some(b.file.as_ref()?.path.clone()))
    else {
        return Ok(Value::Nil);
    };
    let starting = cx.editor().phase() == CorePhase::Starting;
    let store = &cx.services().store;
    let (place, read) = (store.place(&path), store.places_read());
    if let Some(place) = place {
        restore(cx.editor(), buffer, place);
    } else if starting && !read {
        wait_for_places(cx, buffer);
    }
    Ok(Value::Nil)
}

pub(crate) fn place_document(
    store: &ned_store::service::StoreService,
) -> ned_store::service::DocHandle<ned_store::schema::places::Places> {
    store.document(ned_store::schema::places::DOCUMENT)
}

/// Only the first queued visit needs to start a task. One store read covers them all.
fn wait_for_places(cx: &mut Cx<'_>, buffer: BufferId) {
    let waiting = &mut cx.editor().ext.get_or_default::<Waiting>().0;
    waiting.push(buffer);
    if waiting.len() > 1 {
        return;
    }
    cx.spawn(
        TaskScope::Detached,
        "places",
        move |core| -> LocalBoxFuture<'static, ()> {
            Box::pin(async move {
                let _ = place_document(&core.services().store).read().await;
                let _ = core.update(restore_waiting);
            })
        },
    );
}

fn restore_waiting(cx: &mut Cx<'_>) {
    let waiting = std::mem::take(&mut cx.editor().ext.get_or_default::<Waiting>().0);
    for buffer in waiting {
        let Some(path) = cx
            .editor()
            .buffers
            .get(buffer)
            .and_then(|b| Some(b.file.as_ref()?.path.clone()))
        else {
            continue;
        };
        if let Some(place) = cx.services().store.place(&path) {
            restore(cx.editor(), buffer, place);
        }
    }
}

fn restore(ed: &mut Editor, buffer: BufferId, (line, col): (u32, u32)) {
    if !on(ed) || crate::pdf::page(ed, buffer).is_some() {
        return;
    }
    ed.flush(buffer);
    let Some(text) = ed.buffers.get(buffer).map(|b| b.text().clone()) else {
        return;
    };
    let lines = text.line_range(line.min(text.line_of(text.len())));
    let col = usize::try_from(col).unwrap_or(usize::MAX);
    let at = text.floor_char_boundary(lines.start.saturating_add(col).min(lines.end));
    for view in windows_of(ed, buffer) {
        let Some(v) = ed.views.get_mut(view) else {
            continue;
        };
        // An explicit jump to the start also counts as a write, even if the places arrive later.
        if v.sels.writes() != 0 || v.sels.len() != 1 || v.sels.primary().head != 0 {
            continue;
        }
        v.sels.set(
            0,
            Selection {
                head: at,
                mark: None,
                goal: None,
            },
        );
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    let changed = reg
        .editor()
        .reg
        .options
        .id(RESTORE_CURSOR.name)
        .map(EventKind::OptionChanged);
    let hooks: [(Option<EventKind>, crate::EventHandler); 5] = [
        (Some(EventKind::StartupDone), on_start),
        (changed, on_start),
        (Some(EventKind::Feature(VISITED.into())), on_visited),
        (Some(EventKind::BufferKillQuery), on_kill),
        (Some(EventKind::Exit), on_exit),
    ];
    let hooks = hooks.into_iter().filter_map(|(kind, hook)| Some((kind?, hook)));
    for (kind, hook) in hooks {
        reg.on(crate::global_subscription(reg.unit(), kind, false, hook));
    }
    Ok(())
}
