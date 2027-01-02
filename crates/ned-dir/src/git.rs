// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Listings request git states from ned-git-ui so all views share its repository snapshot.

use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, FaceId, Pos, ViewId};
use ned_core::command::{Args, StaticPlace};
use ned_core::edit::commit::BufferChange;
use ned_core::event::bus::{Scope, Subscription};
use ned_core::event::kinds::EventKind;
use ned_core::face::palette_face;
use ned_core::option::opt;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::{Callback, Handle, Value};
use ned_core::{AsyncCx, CmdError, CmdResult, Cx, Editor, Invocation};
use ned_text::{
    Assoc, ChangeSet, DecorKind, DecorScope, Decoration, FringeBitmap, FringeItem, FringeSide, Gravity,
    VcsKind,
};
use rustc_hash::FxHashMap;

use crate::buffer::{self, DIR_MODE, here};

ned_core::declare_options! {
    /// Whether a listing in a git work tree shows each entry's git state as a bar in the left fringe:
    /// edited, added, removed, conflicting or untracked, a directory the state of what changed below it.
    /// Off by default.
    pub VC_STATE: bool = "dir.git_state", default false, scopes GLOBAL, example true, apply changed;
}

/// Buffer, root and expanded directories. A nil root cancels updates.
/// Nil directories mean a file list, which can show any path below the root.
pub const WANTED: &str = "dir.git_wanted";

/// Buffer, root and a map from absolute listing paths to states. Missing paths are unchanged.
/// A nil map asks the listing to request states again after repository creation.
pub const STATES: &str = "dir.git_states";

/// Buffer, root, action (`next` or `create`) and absolute paths.
/// Use `PathBuf` payloads because distinct names can display identically.
pub const ACTION: &str = "dir.git_action";

const NAMESPACE: &str = "dired-vc";

/// The markers' priority among the fringe's items: under a mark's bar.
const PRIORITY: i16 = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// Changed in the work tree or the index.
    Edited,
    Added,
    /// Deleted, or missing from the work tree.
    Removed,
    Conflict,
    /// Untracked.
    Unregistered,
}

impl State {
    fn named(name: &str) -> Option<State> {
        Some(match name {
            "edited" => State::Edited,
            "added" => State::Added,
            "removed" => State::Removed,
            "conflict" => State::Conflict,
            "unregistered" => State::Unregistered,
            _ => return None,
        })
    }

    fn bitmap(self) -> VcsKind {
        match self {
            State::Added | State::Unregistered => VcsKind::Added,
            State::Edited | State::Conflict => VcsKind::Changed,
            State::Removed => VcsKind::Deleted,
        }
    }
}

#[derive(Clone, Copy)]
struct Faces {
    edited: FaceId,
    added: FaceId,
    removed: FaceId,
    conflict: FaceId,
    unregistered: FaceId,
}

impl Faces {
    fn of(self, state: State) -> FaceId {
        match state {
            State::Edited => self.edited,
            State::Added => self.added,
            State::Removed => self.removed,
            State::Conflict => self.conflict,
            State::Unregistered => self.unregistered,
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
struct Asked {
    root: Arc<str>,
    dirs: Option<Vec<Arc<str>>>,
}

struct Known {
    asked: Asked,
    states: FxHashMap<Arc<str>, State>,
}

fn shown(ed: &Editor) -> bool {
    opt(ed, VC_STATE, BufferId::default(), ViewId::default())
}

/// State keys use `/` even on Windows, whatever separators the joined path used.
fn event_path(path: &std::path::Path) -> Arc<str> {
    Arc::from(ned_platform::path::shown(path).as_ref())
}

fn native(path: PathBuf) -> Value {
    Value::Handle(Handle::Payload(Arc::new(path)))
}

fn asked(ed: &Editor, b: BufferId) -> Option<Asked> {
    let d = buffer::state(ed, b)?;
    let dirs = d
        .is_dir_listing()
        .then(|| d.subtrees.iter().map(|(_, dir)| event_path(dir)).collect());
    Some(Asked {
        root: event_path(&d.root),
        dirs,
    })
}

fn draw(ed: &mut Editor, b: BufferId, within: Option<Range<Pos>>) {
    let ns = ned_core::decor::namespace(ed, NAMESPACE);
    ed.flush(b);
    let Some(text) = ed.buffers.get(b).map(|buffer| buffer.text().clone()) else {
        return;
    };
    let lines = within.as_ref().map(|r| {
        let (first, last) = (
            text.line_of(r.start.min(text.len())),
            text.line_of(r.end.min(text.len())),
        );
        (
            first,
            last,
            text.line_range(first).start..text.line_range(last).end,
        )
    });
    let faces = ed.ext.get::<Faces>().copied();
    let mut marks = Vec::new();
    if let (true, Some(faces)) = (shown(ed), faces)
        && let Some(known) = ed.buffers.get(b).and_then(|buffer| buffer.ext.get::<Known>())
    {
        let entries: Vec<(Pos, Arc<buffer::Tag>)> = match &lines {
            Some((first, last, _)) => buffer::entries_on(ed, b, first + 1, last + 1)
                .into_iter()
                .map(|line| (line.start, line.tag))
                .collect(),
            None => buffer::entries(ed, b)
                .into_iter()
                .map(|(_, range, tag)| (range.start, tag))
                .collect(),
        };
        for (at, tag) in entries {
            if let Some(&state) = known.states.get(&event_path(&tag.entry.path)) {
                marks.push(marker(at, state, faces.of(state)));
            }
        }
    }
    if let Some(buffer) = ed.buffers.get_mut(b) {
        buffer
            .derived()
            .decor
            .replace(ns, lines.map(|(_, _, range)| range), marks);
    }
}

/// Map each changed range through later changes to get its position in the current text.
fn touched(args: &[Value]) -> Option<Range<Pos>> {
    let changes: Vec<&ChangeSet> = args
        .iter()
        .filter_map(|arg| match arg {
            Value::Handle(Handle::Payload(p)) => p.downcast_ref::<BufferChange>().map(|c| &*c.changes),
            _ => None,
        })
        .collect();
    let mut union: Option<Range<Pos>> = None;
    for (i, set) in changes.iter().enumerate() {
        for edit in 0..set.edits().len() {
            let mut range = set.post_range(edit);
            for later in &changes[i + 1..] {
                range = later.map(range.start, Assoc::Before)..later.map(range.end, Assoc::After);
            }
            union = Some(match union {
                Some(u) => u.start.min(range.start)..u.end.max(range.end),
                None => range,
            });
        }
    }
    union
}

fn marker(at: usize, state: State, face: FaceId) -> Decoration {
    Decoration {
        range: at..at,
        kind: DecorKind::Fringe {
            side: FringeSide::Left,
            item: FringeItem {
                bitmap: FringeBitmap::Vcs(state.bitmap()),
                face,
                priority: PRIORITY,
            },
        },
        priority: i32::from(PRIORITY),
        scope: DecorScope::Buffer,
        gravity: (Gravity::Left, Gravity::Left),
        evaporate: false,
        data: None,
    }
}

fn ask(cx: &mut Cx<'_>, b: BufferId) {
    let ed = cx.editor();
    let Some(asked) = asked(ed, b) else {
        return;
    };
    let known = ed
        .buffers
        .get(b)
        .and_then(|buffer| buffer.ext.get::<Known>())
        .is_some_and(|k| k.asked == asked);
    if !known {
        let dirs = asked.dirs.map_or(Value::Nil, |dirs| {
            Value::List(dirs.into_iter().map(Value::Str).collect::<Vec<_>>().into())
        });
        cx.emit(
            EventKind::Feature(Arc::from(WANTED)),
            Some(b),
            vec![Value::Str(asked.root), dirs],
        );
    }
}

fn rendered(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let Some(Value::Handle(Handle::Buffer(b))) = args.first() else {
        return Ok(Value::Nil);
    };
    if !shown(cx.editor()) {
        return Ok(Value::Nil);
    }
    if let Some(within) = touched(&args[1..]) {
        draw(cx.editor(), *b, Some(within));
    }
    ask(cx, *b);
    Ok(Value::Nil)
}

fn answered(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let (Some(Value::Handle(Handle::Buffer(b))), Some(Value::Str(root))) = (args.first(), args.get(1)) else {
        return Ok(Value::Nil);
    };
    let ed = cx.editor();
    let Some(asked) = asked(ed, *b).filter(|a| a.root == *root) else {
        return Ok(Value::Nil);
    };
    let Some(Value::Map(states)) = args.get(2) else {
        if let Some(buffer) = ed.buffers.get_mut(*b) {
            buffer.ext.remove::<Known>();
        }
        if shown(cx.editor()) {
            ask(cx, *b);
        }
        return Ok(Value::Nil);
    };
    let states = states
        .iter()
        .filter_map(|(path, state)| Some((Arc::clone(path), State::named(state.as_str()?)?)))
        .collect();
    if let Some(buffer) = ed.buffers.get_mut(*b) {
        buffer.ext.insert(Known { asked, states });
    }
    draw(ed, *b, None);
    Ok(Value::Nil)
}

fn changed(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    let listings: Vec<BufferId> = buffer::all(cx.editor()).map(|(b, _)| b).collect();
    let on = shown(cx.editor());
    for b in listings {
        if on {
            draw(cx.editor(), b, None);
            ask(cx, b);
            continue;
        }
        if let Some(buffer) = cx.editor().buffers.get_mut(b) {
            buffer.ext.remove::<Known>();
        }
        draw(cx.editor(), b, None);
        cx.emit(EventKind::Feature(Arc::from(WANTED)), Some(b), vec![Value::Nil]);
    }
    Ok(Value::Nil)
}

fn act(core: AsyncCx, inv: Invocation, action: &'static str) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        core.update(|cx| {
            let (b, at) = here(cx, &inv)?;
            let ed = cx.editor();
            let root = buffer::state(ed, b)
                .map(|d| native(d.root.to_path_buf()))
                .ok_or_else(buffer::not_listing)?;
            let mut files: Vec<Value> = buffer::marked(ed, b).into_iter().map(native).collect();
            if files.is_empty()
                && action == "next"
                && let Some((_, tag)) = buffer::entry_at(ed, b, at)
            {
                files.push(native(tag.entry.path.to_path_buf()));
            }
            let args = vec![root, Value::Str(Arc::from(action)), Value::List(Rc::from(files))];
            cx.emit(EventKind::Feature(Arc::from(ACTION)), Some(b), args);
            Ok(())
        })?
    })
}

fn next_action(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    act(core, inv, "next")
}

fn create_repo(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    act(core, inv, "create")
}

fn register_faces(reg: &mut Registrar<'_>) -> Faces {
    let fg = |fg: &str| palette_face(Some(fg), None);
    Faces {
        edited: reg.face("dir-git-edited", fg("yellow")),
        added: reg.face("dir-git-added", fg("green")),
        removed: reg.face("dir-git-removed", fg("red")),
        conflict: reg.face("dir-git-conflict", fg("red")),
        unregistered: reg.face("dir-git-unregistered", fg("fg-dim")),
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    let faces = register_faces(reg);
    reg.editor().ext.insert(faces);
    type Hook = fn(&mut Cx<'_>, &[Value]) -> Result<Value, CmdError>;
    let hooks: [(EventKind, Scope, Hook); 2] = [
        (
            EventKind::BufferChanged,
            Scope::ModeNamed(Arc::from(DIR_MODE)),
            rendered,
        ),
        (EventKind::Feature(Arc::from(STATES)), Scope::Global, answered),
    ];
    for (kind, scope, run) in hooks {
        reg.on(Subscription {
            id: Default::default(),
            kind,
            priority: 0,
            scope,
            once: false,
            is_async: false,
            callback: Callback::Rust(Rc::new(run)),
            owner: reg.unit(),
        });
    }
    buffer::define(
        reg,
        StaticPlace::States(&["menu:dir.git"]),
        &[
            (
                "dir.git_next_action",
                "In a directory listing's git menu (`dir.git_menu`): stage the marked files (else the file \
                 at point), adding the untracked ones to git.",
                next_action,
            ),
            (
                "dir.git_create_repo",
                "In a directory listing's git menu (`dir.git_menu`): make the listing's directory a git \
                 repository (`git init`).",
                create_repo,
            ),
        ],
    )
}
