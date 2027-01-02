// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Pins are named places or saved text with optional one-key slots.
//! Instances merge stored pins by slot when possible and other pins by name.

use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::SystemTime;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, ColumnUnit, DecorId, Pos, ViewId};
use ned_core::buffer::{BufferKind, kind as buffer_kind};
use ned_core::command::dispatch::run_nested;
use ned_core::command::{
    ArgSpec, ArgValue, Args, CmdResult, Initial, Invocation, InvokeOrigin, SourceSpec, StaticPlace,
};
use ned_core::decor::icon::kind_icon;
use ned_core::event::EventKind;
use ned_core::files::visit::{self as files, VISITED};
use ned_core::keymap::describe::KeyNames;
use ned_core::kill::{self, KillEntry};
use ned_core::list::index::{FileRef, LocPos, Target};
use ned_core::prompt::choice;
use ned_core::prompt::{self, Asker, KeyAnswer};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::select::{marks, ops, run_each};
use ned_core::value::Value;
use ned_core::{AsyncCx, CmdError, Cx, Editor};
use ned_display::Icon;
use ned_store::DocHandle;
use ned_store::schema::bookmarks::{Bookmark, BookmarkPos, Bookmarks, CONTEXT_CHARS};
use ned_store::unix_seconds;
use ned_text::{
    DecorKind, DecorScope, Decoration, FringeBitmap, FringeItem, FringeSide, Gravity, Selection, Text,
};

use super::{command, visit};
use crate::session::{self, Choice, PickerContext, PickerDef, SessionSpec, SortOrder, pick_named_with};
use crate::source::fixed::StaticSource;
use crate::source::{Candidate, Category};

pub const NAME: &str = "pins";

pub const MAP: &str = "picker:pins";

const DOCUMENT: &str = "bookmarks";

const NAMESPACE: &str = "pins";

const FACE: &str = "pin-mark";

const TEXT: &str = "text";
/// The selected columns, one row per line in the text pin.
const RECTANGLE: &str = "rectangle";
const FILE: &str = "file";
const DIR: &str = "dir";
const BUFFER: &str = "buffer";
const EXCERPT: usize = 40;

pub const SLOT_MAP: &str = "question:pin-key";

const SLOT_LIST: &str = "pin.slot_list";

const SLOT_NONE: &str = "pin.slot_none";

pub const ACT_MAP: &str = "question:pin-action";

const ACT_RENAME: &str = "pin.act_rename";
const ACT_DELETE: &str = "pin.act_delete";
const ACT_SLOT: &str = "pin.act_slot";

fn not_a_slot(core: &AsyncCx, answer: &str, what: &str) -> CmdError {
    let key = core
        .read(|r| KeyNames::focused(r, core).key_in(SLOT_MAP, answer))
        .unwrap_or_else(|_| answer.to_owned());
    CmdError::user(format!("{key} {what}"))
}

fn slot_of(pin: &Bookmark) -> Option<&str> {
    pin.slot.as_deref()
}

fn kind_of(pin: &Bookmark) -> &str {
    &pin.kind
}

fn holds_text(pin: &Bookmark) -> bool {
    matches!(kind_of(pin), TEXT | RECTANGLE)
}

/// `stored` marks a slot pin the user has yet to name.
fn named(pin: &Bookmark) -> bool {
    !pin.stored
}

fn label(pin: &Bookmark) -> String {
    match &pin.slot {
        Some(slot) => format!("{} [{slot}]", pin.name),
        None => pin.name.clone(),
    }
}

fn label_of(pins: &Bookmarks, name: &str) -> String {
    pins.get(name).map_or_else(|| name.to_owned(), label)
}

fn excerpt(text: &str) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or_default();
    match line.char_indices().nth(EXCERPT) {
        Some((cut, _)) => format!("{}…", &line[..cut]),
        None => line.to_owned(),
    }
}

fn default_base(pin: &Bookmark) -> String {
    let kind = kind_of(pin);
    if holds_text(pin) {
        return format!("“{}”", excerpt(&pin.front));
    }
    match pin.path.file_name() {
        Some(name) if kind != BUFFER => name.to_string_lossy().into_owned(),
        _ => ned_platform::path::shown(&pin.path).into_owned(),
    }
}

/// Break timestamp ties by name so all instances keep the same pin.
fn in_slot<'a>(pins: &'a Bookmarks, slot: &str) -> Option<&'a Bookmark> {
    pins.bookmarks
        .iter()
        .filter(|p| slot_of(p) == Some(slot))
        .max_by(|a, b| a.modified.cmp(&b.modified).then_with(|| a.name.cmp(&b.name)))
}

/// Slots can collide across instances or when a store precedes document loading.
fn crowded_slots(pins: &Bookmarks) -> Vec<String> {
    let mut slots: Vec<&str> = pins.bookmarks.iter().filter_map(slot_of).collect();
    slots.sort_unstable();
    let mut crowded: Vec<String> = slots
        .windows(2)
        .filter(|pair| pair[0] == pair[1])
        .map(|pair| pair[0].to_owned())
        .collect();
    crowded.dedup();
    crowded
}

fn settle_slots(pins: &mut Bookmarks, now: SystemTime) {
    for slot in crowded_slots(pins) {
        if let Some(keep) = in_slot(pins, &slot).map(|p| p.name.clone()) {
            free_slot(pins, &slot, Some(&keep), now);
        }
    }
}

fn rename_to(pins: &mut Bookmarks, pin: Bookmark, name: String, now: SystemTime) {
    pins.remove(&pin.name, now);
    pins.set(Bookmark {
        name,
        modified: unix_seconds(now),
        ..pin
    });
}

fn free_name(pins: &Bookmarks, base: &str, except: Option<&str>) -> String {
    std::iter::once(base.to_owned())
        .chain((2..).map(|n| format!("{base}<{n}>")))
        .find(|name| Some(name.as_str()) == except || pins.get(name).is_none())
        .unwrap_or_else(|| base.to_owned())
}

/// Only named pins survive losing their slot.
fn free_slot(pins: &mut Bookmarks, slot: &str, keep: Option<&str>, now: SystemTime) {
    let holders: Vec<Bookmark> = pins
        .bookmarks
        .iter()
        .filter(|p| slot_of(p) == Some(slot) && Some(p.name.as_str()) != keep)
        .cloned()
        .collect();
    for pin in holders {
        if named(&pin) {
            pins.set(Bookmark {
                slot: None,
                modified: unix_seconds(now),
                ..pin
            });
        } else {
            pins.remove(&pin.name, now);
        }
    }
}

fn store_in_slot(pins: &mut Bookmarks, mut pin: Bookmark, slot: &str) -> String {
    let now = SystemTime::now();
    // Advance even within the same second so the replacement wins a merge by slot.
    let after = in_slot(pins, slot).map_or(0, |held| held.modified + 1);
    free_slot(pins, slot, None, now);
    pin.name = free_name(pins, &default_base(&pin), None);
    pin.slot = Some(slot.to_owned());
    pin.stored = true;
    pin.modified = unix_seconds(now).max(after);
    let name = pin.name.clone();
    pins.set(pin);
    name
}

fn check_name(name: &str) -> Result<(), CmdError> {
    if name.trim().is_empty() {
        return Err(CmdError::user("A pin needs a name"));
    }
    Ok(())
}

/// Setting a name replaces even a text pin but preserves its slot.
fn set_named(pins: &mut Bookmarks, mut place: Bookmark, name: &str) -> String {
    place.name = name.to_owned();
    place.stored = false;
    if let Some(old) = pins.get(name) {
        place.created = old.created;
        place.slot.clone_from(&old.slot);
    }
    place.modified = unix_seconds(SystemTime::now());
    pins.set(place);
    name.to_owned()
}

fn rename(pins: &mut Bookmarks, old: &str, name: &str) -> Result<String, CmdError> {
    check_name(name)?;
    let pin = pins
        .get(old)
        .map(|pin| Bookmark {
            stored: false,
            ..pin.clone()
        })
        .ok_or_else(|| CmdError::user(format!("No pin named {old}")))?;
    let name = name.to_owned();
    let now = SystemTime::now();
    if name == pin.name {
        pins.set(Bookmark {
            modified: unix_seconds(now),
            ..pin
        });
        return Ok(name);
    }
    if pins.get(&name).is_some() {
        return Err(CmdError::user(format!("A pin named {name} exists")));
    }
    rename_to(pins, pin, name.clone(), now);
    Ok(name)
}

fn reslot(pins: &mut Bookmarks, name: &str, slot: Option<&str>) -> Result<(), CmdError> {
    let pin = pins
        .get(name)
        .cloned()
        .ok_or_else(|| CmdError::user(format!("No pin named {name}")))?;
    let now = SystemTime::now();
    if let Some(slot) = slot {
        free_slot(pins, slot, Some(&pin.name), now);
    }
    if pin.slot.as_deref() != slot {
        pins.set(Bookmark {
            slot: slot.map(str::to_owned),
            modified: unix_seconds(now),
            ..pin
        });
    }
    Ok(())
}

fn unreadable(why: String) -> CmdError {
    CmdError::user(format!(
        "Cannot read the pins file: {why}; run the command again to retry"
    ))
}

fn document(cx: &mut Cx<'_>) -> DocHandle<Bookmarks> {
    cx.services().store.document::<Bookmarks>(DOCUMENT)
}

/// Keep the read and write in one update so the store cannot merge between them.
/// Apply changes to a copy so a failed edit leaves the document untouched.
fn change_pins<T>(
    cx: &mut Cx<'_>,
    change: impl FnOnce(&mut Bookmarks) -> Result<T, CmdError>,
) -> Result<T, CmdError> {
    let mut result = None;
    document(cx).update(|stored| {
        let mut pins = stored.clone();
        let changed = change(&mut pins);
        if changed.is_ok() {
            *stored = pins;
        }
        result = Some(changed);
    });
    result.unwrap_or_else(|| Err(CmdError::user("The pins could not change")))
}

/// Returns the text after point (`front`) first, then the text before it (`rear`).
fn context(text: &Text, at: Pos) -> (String, String) {
    let window = CONTEXT_CHARS * 4;
    let after_end = text.floor_char_boundary((at + window).min(text.len()));
    let before_start = text.floor_char_boundary(at.saturating_sub(window));
    let after = text
        .slice(at..after_end)
        .to_cow()
        .chars()
        .take(CONTEXT_CHARS)
        .collect();
    let before = text.slice(before_start..at).to_cow();
    let skip = before.chars().count().saturating_sub(CONTEXT_CHARS);
    (after, before.chars().skip(skip).collect())
}

fn place_at(ed: &Editor, view: ViewId) -> Result<Bookmark, CmdError> {
    let v = ed
        .views
        .get(view)
        .ok_or_else(|| CmdError::user("No such window"))?;
    let b = ed
        .buffers
        .get(v.buffer)
        .ok_or_else(|| CmdError::user("No such buffer"))?;
    if b.is_decrypted() {
        return Err(CmdError::user(
            "A pin would save decrypted text in your bookmarks",
        ));
    }
    let in_dir_mode = ned_core::mode::named(ed, "dir").is_some_and(|mode| b.major == mode);
    let (kind, path) = match (&b.file, b.kind) {
        (Some(file), _) => (FILE, file.path.clone()),
        (None, BufferKind::Prompt(_)) => return Err(CmdError::user("A prompt holds no place to pin")),
        (None, _) if in_dir_mode => (DIR, b.dir.clone()),
        (None, _) => (BUFFER, PathBuf::from(b.name().as_ref())),
    };
    let text = b.text();
    let at = v.sels.primary().head.min(text.len());
    let (line, col) = text.to_line_col(at, ColumnUnit::Char);
    let (front, rear) = context(text, at);
    let now = unix_seconds(SystemTime::now());
    Ok(Bookmark {
        name: String::new(),
        kind: kind.to_owned(),
        path,
        pos: Some(BookmarkPos {
            line,
            col,
            byte: at as u64,
        }),
        front,
        rear,
        created: now,
        modified: now,
        slot: None,
        stored: false,
    })
}

/// For text and rectangle pins, `front` holds the entire payload.
fn text_pin(place: Bookmark, text: String) -> Bookmark {
    Bookmark {
        kind: TEXT.to_owned(),
        front: text,
        rear: String::new(),
        ..place
    }
}

/// Share one copy of the buffer text across all pins that need relocation.
fn relocate(text: &Text, pin: &Bookmark, whole: &mut Option<String>) -> Pos {
    if pin.front.is_empty()
        && pin.rear.is_empty()
        && let Some(pos) = pin.pos
        && pos.byte == 0
    {
        return text.from_line_col(pos.line, pos.col, ColumnUnit::Char);
    }
    let saved = pin
        .pos
        .map_or(0, |p| usize::try_from(p.byte).unwrap_or(usize::MAX));
    let at = text.floor_char_boundary(saved.min(text.len()));
    let (front, rear) = (pin.front.as_str(), pin.rear.as_str());
    let matches =
        |range: std::ops::Range<Pos>, want: &str| text.get_slice(range).is_some_and(|s| s.to_cow() == want);
    let in_place = matches(at..at + front.len(), front) && matches(at.saturating_sub(rear.len())..at, rear);
    if in_place {
        return at;
    }
    let all = whole.get_or_insert_with(|| text.slice(0..text.len()).to_cow().into_owned());
    relocate_in(all, at, front, rear)
}

/// As in Emacs's `bookmark-default-handler`, search forward for `front`, then back for `rear`.
fn relocate_in(all: &str, mut at: Pos, front: &str, rear: &str) -> Pos {
    if !front.is_empty()
        && let Some(found) = all.get(at..).and_then(|after| after.find(front))
    {
        at += found;
    }
    if !rear.is_empty()
        && let Some(found) = all.get(..at).and_then(|before| before.rfind(rear))
    {
        at = found + rear.len();
    }
    at
}

/// Compare the saved place with `pos` to distinguish a new pin location from local edits.
struct Mark {
    buffer: BufferId,
    id: DecorId,
    pos: Option<BookmarkPos>,
    /// When the pin was made, which a rename keeps.
    created: u64,
}

#[derive(Default)]
struct Marks(HashMap<String, Mark>);

fn holder(ed: &Editor, pin: &Bookmark) -> Option<BufferId> {
    match kind_of(pin) {
        FILE => ed
            .buffers
            .iter()
            .find(|(_, b)| b.file.as_ref().is_some_and(|f| f.path == pin.path))
            .map(|(id, _)| id),
        BUFFER => ed
            .buffers
            .iter()
            .find(|(_, b)| std::path::Path::new(b.name().as_ref()) == pin.path)
            .map(|(id, _)| id),
        _ => None,
    }
}

fn mark_position(ed: &mut Editor, buffer: BufferId, id: DecorId) -> Option<Pos> {
    let b = ed.buffers.get_mut(buffer)?;
    b.derived().decor.get(id).map(|(range, _, _)| range.start)
}

fn tracked(ed: &mut Editor, pin: &Bookmark) -> Option<(BufferId, Pos)> {
    let mark = ed.ext.get::<Marks>()?.0.get(&pin.name)?;
    if !follows(ed, pin, mark) {
        return None;
    }
    let (buffer, id) = (mark.buffer, mark.id);
    ed.flush(buffer);
    mark_position(ed, buffer, id).map(|at| (buffer, at))
}

fn fringe_mark(at: Pos, face: ned_base::FaceId) -> Decoration {
    Decoration {
        range: at..at,
        kind: DecorKind::Fringe {
            side: FringeSide::Left,
            item: FringeItem {
                bitmap: FringeBitmap::Bookmark,
                face,
                priority: 10,
            },
        },
        priority: 10,
        scope: DecorScope::Buffer,
        // An insertion at the place goes after the mark.
        gravity: (Gravity::Left, Gravity::Left),
        evaporate: false,
        data: None,
    }
}

fn follows(ed: &Editor, pin: &Bookmark, mark: &Mark) -> bool {
    !holds_text(pin) && pin.pos == mark.pos && holder(ed, pin) == Some(mark.buffer)
}

fn remove_mark(ed: &mut Editor, ns: ned_base::NamespaceId, mark: &Mark) {
    if let Some(b) = ed.buffers.get_mut(mark.buffer) {
        b.derived().decor.remove(ns, mark.id);
    }
}

/// Keep the mark across a rename so it retains movement since the last save.
fn refresh_marks(ed: &mut Editor, pins: &Bookmarks) {
    let ns = ned_core::decor::namespace(ed, NAMESPACE);
    let face = ned_core::face::ensure_face(ed, FACE);
    let old = std::mem::take(&mut ed.ext.get_or_default::<Marks>().0);
    let mut marks = HashMap::with_capacity(old.len());
    let mut orphans = Vec::new();
    for (name, mark) in old {
        match pins.get(&name) {
            Some(pin) if follows(ed, pin, &mark) => {
                marks.insert(name, mark);
            }
            Some(_) => remove_mark(ed, ns, &mark),
            None => orphans.push(mark),
        }
    }
    for mark in orphans {
        let renamed = pins
            .bookmarks
            .iter()
            .find(|p| p.created == mark.created && !marks.contains_key(&p.name) && follows(ed, p, &mark));
        match renamed {
            Some(pin) => {
                marks.insert(pin.name.clone(), mark);
            }
            None => remove_mark(ed, ns, &mark),
        }
    }
    let mut texts: HashMap<BufferId, Option<String>> = HashMap::new();
    for pin in &pins.bookmarks {
        if marks.contains_key(&pin.name) || holds_text(pin) {
            continue;
        }
        let Some(buffer) = holder(ed, pin) else {
            continue;
        };
        ed.flush(buffer);
        let Some(b) = ed.buffers.get_mut(buffer) else {
            continue;
        };
        let at = relocate(b.text(), pin, texts.entry(buffer).or_default());
        let id = b.derived().decor.add(ns, fringe_mark(at, face));
        let mark = Mark {
            buffer,
            id,
            pos: pin.pos,
            created: pin.created,
        };
        marks.insert(pin.name.clone(), mark);
    }
    ed.ext.get_or_default::<Marks>().0 = marks;
}

fn refresh(cx: &mut Cx<'_>) {
    let doc = document(cx);
    if !crowded_slots(&doc.get()).is_empty() {
        doc.update(|pins| settle_slots(pins, SystemTime::now()));
    }
    let pins = doc.get();
    refresh_marks(cx.editor(), &pins);
}

/// Save the mark's new context too so relocation works when the file reopens.
fn update_places(cx: &mut Cx<'_>, buffer: BufferId) {
    let doc = document(cx);
    let current = doc.get();
    let ed = cx.editor();
    let marked: Vec<(String, DecorId)> = ed
        .ext
        .get::<Marks>()
        .map(|m| {
            m.0.iter()
                .filter(|(_, mark)| mark.buffer == buffer)
                .filter(|(name, mark)| current.get(name).is_some_and(|pin| follows(ed, pin, mark)))
                .map(|(name, mark)| (name.clone(), mark.id))
                .collect()
        })
        .unwrap_or_default();
    if marked.is_empty() {
        return;
    }
    ed.flush(buffer);
    let mut moved = Vec::new();
    for (name, id) in marked {
        let Some(at) = mark_position(ed, buffer, id) else {
            continue;
        };
        let Some(b) = ed.buffers.get(buffer) else {
            return;
        };
        let text = b.text();
        let (line, col) = text.to_line_col(at, ColumnUnit::Char);
        let (front, rear) = context(text, at);
        moved.push((
            name,
            BookmarkPos {
                line,
                col,
                byte: at as u64,
            },
            front,
            rear,
        ));
    }
    let changed: Vec<_> = moved
        .into_iter()
        .filter(|(name, pos, front, rear)| {
            current
                .get(name)
                .is_some_and(|p| p.pos != Some(*pos) || p.front != *front || p.rear != *rear)
        })
        .collect();
    if changed.is_empty() {
        return;
    }
    let now = unix_seconds(SystemTime::now());
    let written: Vec<(String, BookmarkPos)> = changed
        .iter()
        .map(|(name, pos, ..)| (name.clone(), *pos))
        .collect();
    doc.update(|pins| {
        for (name, pos, front, rear) in changed {
            if let Some(pin) = pins.get(&name).cloned() {
                pins.set(Bookmark {
                    pos: Some(pos),
                    front,
                    rear,
                    modified: now,
                    ..pin
                });
            }
        }
    });
    // The marks stand for the places just written, so the next refresh keeps them.
    if let Some(marks) = cx.editor().ext.get_mut::<Marks>() {
        for (name, pos) in written {
            if let Some(mark) = marks.0.get_mut(&name) {
                mark.pos = Some(pos);
            }
        }
    }
}

fn on_visit(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    refresh(cx);
    Ok(Value::Nil)
}

fn on_save(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(buffer) = args.first().and_then(Value::as_buffer) {
        update_places(cx, buffer);
    }
    Ok(Value::Nil)
}

fn place(ed: &mut Editor, view: ViewId, buffer: BufferId, at: Pos, register: Option<&Invocation>) {
    let Some(v) = ed.views.get(view).filter(|v| v.buffer == buffer) else {
        return;
    };
    let primary = v.sels.primary_index();
    let previous = *v.sels.primary();
    // Mark the start of a run of jumps only once, when the first jump moves point.
    let mark = match register {
        Some(inv) if previous.head != at && inv.last != Some(inv.command) => {
            ops::push_mark(ed, buffer, previous.mark, previous.head);
            Some(previous.head)
        }
        Some(_) => previous.mark,
        None => None,
    };
    ed.views[view].sels.set(
        primary,
        Selection {
            mark,
            ..Selection::at(at)
        },
    );
    ned_core::view::view::recenter(ed, view);
}

async fn open(core: &AsyncCx, inv: &Invocation, view: ViewId, pin: &Bookmark) -> Result<BufferId, CmdError> {
    if kind_of(pin) == BUFFER {
        let name = ned_platform::path::shown(&pin.path).into_owned();
        return core.update(|cx| {
            let ed = cx.editor();
            let buffer = holder(ed, pin).ok_or_else(|| CmdError::user(format!("No buffer named {name}")))?;
            visit::show(ed, view, buffer)?;
            Ok(buffer)
        })?;
    }
    files::find(core, view, &pin.path, &inv.cancel).await
}

/// A prompt can outlive the file shown in its window. Never read a selection
/// from, or paste a saved pin into, the file that replaced it.
fn origin(ed: &mut Editor, view: ViewId, buffer: BufferId) -> CmdResult {
    if ned_core::view::buffer_of(ed, view)? != buffer {
        return Err(CmdError::user("The window changed buffers while choosing a pin"));
    }
    ed.flush(buffer);
    Ok(())
}

fn insert(cx: &mut Cx<'_>, inv: &Invocation, text: &str) -> CmdResult {
    run_each(cx, inv, |s| {
        s.insert(text).map_err(|err| CmdError::user(err.to_string()))
    })
}

pub(super) async fn goto_named(core: &AsyncCx, inv: &Invocation, name: &str) -> CmdResult {
    let pin = core
        .update(|cx| document(cx).get().get(name).cloned())?
        .ok_or_else(|| CmdError::user(format!("No pin named {name}")))?;
    goto(core, inv, &pin, false).await
}

/// A register jump leaves marking to [`place`] and skips the jump list.
async fn goto(core: &AsyncCx, inv: &Invocation, pin: &Bookmark, register: bool) -> CmdResult {
    if holds_text(pin) {
        core.update(|cx| origin(cx.editor(), inv.view, inv.buffer))??;
        let entry = match kind_of(pin) {
            RECTANGLE => KillEntry {
                parts: pin.front.split('\n').map(Arc::from).collect(),
                rect: true,
                spans: None,
            },
            _ if register => KillEntry::text(pin.front.as_str()),
            _ => return core.update(|cx| insert(cx, inv, &pin.front))?,
        };
        return kill::insert_entry(core, inv, entry, false).await;
    }
    // From a window that keeps its buffer (the dir side tree) the place opens in the main window.
    let view = core.update(|cx| visit::main_of(cx.editor(), inv.view))?;
    if !register {
        core.update(|cx| marks::push_jump(cx.editor(), view))??;
    }
    let found = core.update(|cx| tracked(cx.editor(), pin))?;
    let buffer = match found {
        Some((buffer, _)) => core.update(|cx| visit::show(cx.editor(), view, buffer).map(|_| buffer))??,
        None => open(core, inv, view, pin).await?,
    };
    core.update(|cx| {
        refresh(cx);
        let ed = cx.editor();
        ed.flush(buffer);
        let at = match tracked(ed, pin) {
            Some((marked, at)) if marked == buffer => at,
            _ => ed
                .buffers
                .get(buffer)
                .map_or(0, |b| relocate(b.text(), pin, &mut None)),
        };
        place(ed, view, buffer, at, register.then_some(inv));
    })?;
    Ok(())
}

fn line_of(pin: &Bookmark) -> String {
    if holds_text(pin) {
        return format!("“{}”", excerpt(&pin.front));
    }
    let before = pin.rear.rsplit('\n').next().unwrap_or_default();
    let after = pin.front.split('\n').next().unwrap_or_default();
    excerpt(&format!("{before}{after}"))
}

fn marked_line(ed: &Editor, buffer: BufferId, at: Pos) -> Option<String> {
    let text = ed.buffers.get(buffer)?.text();
    let line = text.line_range(text.line_of(at));
    Some(excerpt(&text.get_slice(line)?.to_cow()))
}

fn candidate(ed: &mut Editor, pin: &Bookmark) -> Candidate {
    let found = tracked(ed, pin);
    let line = found
        .and_then(|(buffer, at)| marked_line(ed, buffer, at))
        .unwrap_or_else(|| line_of(pin));
    let kind = kind_of(pin);
    let candidate = Candidate::new(pin.name.as_str()).with_annotation(line);
    let candidate = match pin.slot {
        Some(_) => candidate.with_title(label(pin)),
        None => candidate,
    };
    let candidate = candidate.with_icon(icon_of(kind));
    if holds_text(pin) {
        return candidate;
    }
    let candidate = match place_of(ed, pin, found) {
        Some(place) => candidate.with_place(place),
        None => candidate,
    };
    with_target(candidate, pin, found)
}

pub(super) fn switch_candidate(ed: &mut Editor, pin: &Bookmark) -> Candidate {
    with_target(Candidate::new(pin.name.as_str()), pin, tracked(ed, pin))
}

fn with_target(candidate: Candidate, pin: &Bookmark, found: Option<(BufferId, Pos)>) -> Candidate {
    let target = match found {
        Some((buffer, at)) => Target::Location {
            file: FileRef::Buffer(buffer),
            at: LocPos::Byte(at),
            end: None,
        },
        None if kind_of(pin) == BUFFER => return candidate,
        None => Target::Location {
            file: FileRef::Path(pin.path.clone()),
            // A pin counts lines from 0, a location from 1.
            at: pin.pos.map_or(LocPos::Byte(0), |p| LocPos::LineCol {
                line: p.line.saturating_add(1),
                col: p.col,
                unit: ColumnUnit::Char,
            }),
            end: None,
        },
    };
    candidate.with_target(target)
}

fn place_of(ed: &Editor, pin: &Bookmark, found: Option<(BufferId, Pos)>) -> Option<String> {
    if kind_of(pin) == BUFFER {
        return None;
    }
    let line = match found {
        Some((buffer, at)) => ed.buffers.get(buffer).map(|b| b.text().line_of(at)),
        None => pin.pos.map(|p| p.line),
    };
    let file = files::abbreviate(&pin.path);
    Some(match line {
        Some(line) => format!("{file}:{}", line.saturating_add(1)),
        None => file,
    })
}

fn icon_of(kind: &str) -> Icon {
    match kind {
        DIR => kind_icon(buffer_kind::DIR_LISTING),
        BUFFER => Icon::new("buffer", "\u{f15c}", ""),
        TEXT | RECTANGLE => Icon::new("text", "\u{f10d}", "\""),
        _ => kind_icon(buffer_kind::FILE),
    }
}

fn ordered(pins: &Bookmarks) -> Vec<&Bookmark> {
    let mut all: Vec<&Bookmark> = pins.bookmarks.iter().collect();
    all.sort_by(|a, b| match (slot_of(a), slot_of(b)) {
        (Some(x), Some(y)) => x.cmp(y),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => a.name.cmp(&b.name),
    });
    all
}

fn build(cx: &mut Cx<'_>, _ctx: &PickerContext) -> Result<SessionSpec, CmdError> {
    refresh(cx);
    let pins = document(cx).get();
    let ed = cx.editor();
    let candidates = ordered(&pins).into_iter().map(|pin| candidate(ed, pin)).collect();
    let source = StaticSource::new(NAME, Category::Bookmark, candidates);
    Ok(SessionSpec {
        sort: SortOrder::Store,
        require_match: true,
        keymap: Some(Arc::from(MAP)),
        ..SessionSpec::new("Pin: ", Rc::new(source))
    })
}

/// `pin.act` submits the picker and uses this name to request an action in place of a jump.
#[derive(Default)]
struct Acting(Option<String>);

/// Only `pin.list` accepts a new name. The slot prompt requires an existing pin.
async fn list(core: &AsyncCx, inv: &Invocation, sets: bool) -> CmdResult {
    let doc = core.update(|cx| {
        cx.editor().ext.get_or_default::<Acting>().0 = None;
        document(cx)
    })?;
    let none = doc.read().await.map_err(unreadable)?.bookmarks.is_empty();
    if none && !sets {
        return Err(CmdError::user("No pins"));
    }
    let choice = pick_named_with(core, Asker::of(inv), NAME, |spec| spec.require_match = !sets).await?;
    let chosen = match choice {
        Choice::Candidate(chosen) => chosen,
        Choice::Input(name) if sets => return core.update(|cx| set_here(cx, inv.view, inv.buffer, &name))?,
        Choice::Input(_) => return Ok(()),
    };
    let (pin, acting) = core.update(|cx| {
        let acting = cx.editor().ext.get_or_default::<Acting>().0.take();
        let acting = acting.is_some_and(|name| *name == *chosen.text);
        (document(cx).get().get(&chosen.text).cloned(), acting)
    })?;
    let pin = pin.ok_or_else(|| CmdError::user(format!("No pin named {}", chosen.text)))?;
    if acting {
        act(core, inv, &pin).await
    } else {
        goto(core, inv, &pin, false).await
    }
}

fn act_key(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let submit = core.update(|cx| {
            let ed = cx.editor();
            let current = session::prompt_of(ed, &inv)
                .and_then(|prompt| session::session(ed, prompt))
                .and_then(|info| info.current)
                .ok_or_else(|| CmdError::user("No pin to act on"))?;
            let submit = ed
                .reg
                .commands
                .id("prompt.submit_input")
                .ok_or_else(|| CmdError::user("No prompt.submit_input"))?;
            ed.ext.get_or_default::<Acting>().0 = Some(current.text.to_string());
            Ok::<_, CmdError>(submit)
        })??;
        let submitted = run_nested(&core, &inv, submit, InvokeOrigin::Key, None).await;
        if submitted.is_err() {
            core.update(|cx| cx.editor().ext.get_or_default::<Acting>().0 = None)?;
        }
        submitted
    })
}

async fn act(core: &AsyncCx, inv: &Invocation, pin: &Bookmark) -> CmdResult {
    let label = format!("Act on {}: ", label(pin));
    let keys = format!("\\[{ACT_RENAME}] rename   \\[{ACT_DELETE}] delete   \\[{ACT_SLOT}] slot ");
    match prompt::read_choice(core, Asker::of(inv), ACT_MAP, &label, &keys).await? {
        KeyAnswer::Answer(answer) if &*answer == ACT_RENAME => rename_pin(core, inv, &pin.name).await,
        KeyAnswer::Answer(answer) if &*answer == ACT_DELETE => core.update(|cx| delete(cx, &pin.name))?,
        KeyAnswer::Answer(answer) if &*answer == ACT_SLOT => slot_pin(core, inv, &pin.name).await,
        KeyAnswer::Answer(other) => Err(CmdError::user(format!("{other} is no action on a pin"))),
        KeyAnswer::Other(key) => Err(CmdError::user(format!("{key} is no action on a pin"))),
    }
}

fn slots_label(pins: &Bookmarks) -> String {
    let mut slots: Vec<&str> = pins.bookmarks.iter().filter_map(slot_of).collect();
    slots.sort_unstable();
    slots.dedup();
    if slots.is_empty() {
        String::new()
    } else {
        format!(" [{}]", slots.join(" "))
    }
}

fn jump(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let register = match args.get(0) {
            None => false,
            Some(ArgValue::Text(s) | ArgValue::Value(Value::Str(s))) if &**s == "register" => true,
            _ => return Err(CmdError::user("Expected register")),
        };
        let doc = core.update(document)?;
        let pins = doc.read().await.map_err(unreadable)?;
        let label = format!("Pin{}", slots_label(&pins));
        let keys = format!(" (\\[{SLOT_LIST}] lists): ");
        let key = match prompt::read_choice(&core, Asker::of(&inv), SLOT_MAP, &label, &keys).await? {
            KeyAnswer::Other(key) => key,
            KeyAnswer::Answer(answer) if &*answer == SLOT_LIST => return list(&core, &inv, false).await,
            KeyAnswer::Answer(_) => return Err(not_a_slot(&core, SLOT_NONE, "is no slot")),
        };
        let slot = key.to_string();
        let pin = in_slot(&doc.get(), &slot).cloned();
        let pin = pin.ok_or_else(|| CmdError::user(format!("No pin in slot {slot}")))?;
        goto(&core, &inv, &pin, register).await
    })
}

enum Store {
    Point,
    Rectangle(String),
    Text,
    PointOrRegion,
}

fn after_store(cx: &mut Cx<'_>, doc: &DocHandle<Bookmarks>, name: &str) {
    // The old mark can have moved even when the new pin has the same saved coordinates.
    let ed = cx.editor();
    if let Some(mark) = ed.ext.get_or_default::<Marks>().0.remove(name) {
        let ns = ned_core::decor::namespace(ed, NAMESPACE);
        remove_mark(ed, ns, &mark);
    }
    refresh(cx);
    let shown = label_of(&doc.get(), name);
    cx.editor().message(format!("Pinned {shown}"));
}

fn store_slot(cx: &mut Cx<'_>, inv: &Invocation, slot: &str, what: Store) -> CmdResult {
    let ed = cx.editor();
    origin(ed, inv.view, inv.buffer)?;
    let place = place_at(ed, inv.view)?;
    let pin = match what {
        Store::Point => place,
        Store::Rectangle(rows) => Bookmark {
            kind: RECTANGLE.to_owned(),
            ..text_pin(place, rows)
        },
        Store::Text => {
            let range = ops::region_or_mark(ed.views[inv.view].sels.primary())?;
            let text = ed
                .buffers
                .get(inv.buffer)
                .ok_or_else(|| CmdError::user("No such buffer"))?
                .text()
                .slice(range)
                .to_string();
            text_pin(place, text)
        }
        Store::PointOrRegion => match ops::nonempty_region(&ed.views[inv.view].sels)
            .and_then(|(i, _)| prompt::region_text_at(ed, inv.view, i))
        {
            Some(text) => text_pin(place, text),
            None => place,
        },
    };
    if holds_text(&pin) {
        ops::deactivate(ed, inv.view);
    }
    let mut name = String::new();
    let doc = document(cx);
    doc.update(|pins| name = store_in_slot(pins, pin, slot));
    after_store(cx, &doc, &name);
    Ok(())
}

fn store(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let kind = match args.get(0) {
            None => None,
            Some(ArgValue::Text(s) | ArgValue::Value(Value::Str(s)))
                if matches!(&**s, "point" | "text" | RECTANGLE) =>
            {
                Some(&**s)
            }
            _ => return Err(CmdError::user("Expected point, text or rectangle")),
        };
        let label = core.update(|cx| format!("Store in pin slot{}: ", slots_label(&document(cx).get())))?;
        let key = match prompt::read_choice(&core, Asker::of(&inv), SLOT_MAP, &label, "").await? {
            KeyAnswer::Other(key) => key,
            KeyAnswer::Answer(answer) if &*answer == SLOT_LIST => {
                return Err(not_a_slot(
                    &core,
                    SLOT_LIST,
                    "lists the pins: store in another slot",
                ));
            }
            KeyAnswer::Answer(_) => return Err(not_a_slot(&core, SLOT_NONE, "is no slot: store in a slot")),
        };
        let (rect, active_rect) = core.update(|cx| {
            let ed = cx.editor();
            origin(ed, inv.view, inv.buffer)?;
            let sels = &ed.views[inv.view].sels;
            let active = sels.rect && sels.region.is_active() && ops::nonempty_region(sels).is_some();
            Ok::<_, CmdError>((sels.rect, active))
        })??;
        let what = match kind {
            None if !active_rect => Store::PointOrRegion,
            Some("point") => Store::Point,
            Some("text") if !rect => Store::Text,
            _ => {
                let rows = kill::rectangle_text(&core, &inv).await?;
                // A zero-width rectangle can span lines. Only the row separators were copied.
                if kind.is_none() && rows.bytes().all(|b| b == b'\n') {
                    Store::Point
                } else {
                    Store::Rectangle(rows)
                }
            }
        };
        core.update(|cx| store_slot(cx, &inv, &key.to_string(), what))?
    })
}

fn answer_text(answer: ArgValue) -> Result<Arc<str>, CmdError> {
    match answer {
        ArgValue::Text(text) => Ok(text),
        _ => Err(CmdError::user("No text was given")),
    }
}

fn set(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let default = core.read(|r| place_at(r.editor(), inv.view).map(|p| default_base(&p)))??;
        let spec = ArgSpec::Text {
            prompt: Arc::from("Set pin named: "),
            history: None,
            initial: Initial::Empty,
        };
        let answer = answer_text(prompt::ask_with_default(&core, Asker::of(&inv), &spec, &default).await?)?;
        core.update(|cx| set_here(cx, inv.view, inv.buffer, &answer))?
    })
}

fn set_here(cx: &mut Cx<'_>, view: ViewId, buffer: BufferId, name: &str) -> CmdResult {
    let ed = cx.editor();
    origin(ed, view, buffer)?;
    let place = place_at(ed, view)?;
    let name = match name.trim() {
        "" => default_base(&place),
        given => given.to_owned(),
    };
    check_name(&name)?;
    let doc = document(cx);
    doc.update(|pins| {
        set_named(pins, place, &name);
    });
    after_store(cx, &doc, &name);
    Ok(())
}

async fn choose(core: &AsyncCx, inv: &Invocation, label: &str) -> Result<String, CmdError> {
    let pins = core.update(document)?.read().await.map_err(unreadable)?;
    let names: Arc<[Arc<str>]> = ordered(&pins)
        .into_iter()
        .map(|p| Arc::from(p.name.as_str()))
        .collect();
    if names.is_empty() {
        return Err(CmdError::user("No pins"));
    }
    let spec = ArgSpec::Choose {
        prompt: Arc::from(label),
        source: SourceSpec::Static(names),
    };
    Ok(answer_text(prompt::ask(core, Asker::of(inv), &spec, None).await?)?.to_string())
}

fn delete(cx: &mut Cx<'_>, name: &str) -> CmdResult {
    let doc = document(cx);
    let Some(shown) = doc.get().get(name).map(label) else {
        return Err(CmdError::user(format!("No pin named {name}")));
    };
    doc.update(|pins| pins.remove(name, SystemTime::now()));
    refresh(cx);
    cx.editor().message(format!("Deleted pin {shown}"));
    Ok(())
}

fn delete_command(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let name = choose(&core, &inv, "Delete pin: ").await?;
        core.update(|cx| delete(cx, &name))?
    })
}

async fn rename_pin(core: &AsyncCx, inv: &Invocation, old: &str) -> CmdResult {
    let doc = core.update(document)?;
    let previous = old.to_owned();
    let answer = prompt::ask_name(core, Asker::of(inv), old, move |_, name| {
        if name != previous && doc.get().get(name).is_some() {
            return Err(CmdError::user(format!("A pin named {name} exists")));
        }
        Ok(())
    })
    .await?;
    core.update(|cx| {
        let name = change_pins(cx, |pins| {
            if answer.is_empty()
                && let Some(pin) = pins.get(old)
            {
                let base = default_base(pin);
                let auto = free_name(pins, &base, Some(old));
                return rename(pins, old, &auto);
            }
            rename(pins, old, &answer)
        })?;
        refresh(cx);
        cx.editor().message_literal(format!("Renamed {old} to {name}"));
        Ok(())
    })?
}

fn rename_command(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let old = choose(&core, &inv, "Rename pin: ").await?;
        rename_pin(&core, &inv, &old).await
    })
}

async fn slot_pin(core: &AsyncCx, inv: &Invocation, name: &str) -> CmdResult {
    let label = format!("Slot for {name} ");
    let keys = format!("(\\[{SLOT_NONE}]: none): ");
    let described = match prompt::read_choice(core, Asker::of(inv), SLOT_MAP, &label, &keys).await? {
        KeyAnswer::Other(key) => Some(key.to_string()),
        KeyAnswer::Answer(answer) if &*answer == SLOT_NONE => None,
        KeyAnswer::Answer(_) => {
            return Err(not_a_slot(core, SLOT_LIST, "lists the pins: choose another slot"));
        }
    };
    let slot = described.as_deref();
    core.update(|cx| {
        change_pins(cx, |pins| reslot(pins, name, slot))?;
        refresh(cx);
        let shown = label_of(&document(cx).get(), name);
        cx.editor().message(format!("Pin {shown}"));
        Ok(())
    })?
}

fn list_command(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move { list(&core, &inv, true).await })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    session::define_picker(
        reg,
        PickerDef {
            name: Arc::from(NAME),
            build: Rc::new(build),
        },
    )?;
    session::child_map(reg, MAP, session::SESSION_MAP);
    choice::install_map(reg, SLOT_MAP);
    choice::install_map(reg, ACT_MAP);
    let answers = [
        (
            SLOT_LIST,
            StaticPlace::States(&[SLOT_MAP]),
            "In the question for a pin's slot (`pin.jump`): list the pins instead.",
        ),
        (
            SLOT_NONE,
            StaticPlace::States(&[SLOT_MAP]),
            "In the question for a pin's new slot (`pin.act`, then its slot action): take it out of its slot.",
        ),
        (
            ACT_RENAME,
            StaticPlace::States(&[ACT_MAP]),
            "In the question what to do to a pin (`pin.act`): rename it.",
        ),
        (
            ACT_DELETE,
            StaticPlace::States(&[ACT_MAP]),
            "In the question what to do to a pin (`pin.act`): delete it.",
        ),
        (
            ACT_SLOT,
            StaticPlace::States(&[ACT_MAP]),
            "In the question what to do to a pin (`pin.act`): move it to another slot.",
        ),
    ];
    for (name, place, doc) in answers {
        reg.command(choice::answer(place, name, doc))?;
    }
    super::subscribe(reg, EventKind::Feature(Arc::from(VISITED)), on_visit);
    super::subscribe(reg, EventKind::BufferSaved, on_save);
    command(
        reg,
        "pin.jump",
        "Jump to the pin in a slot (\\<question:pin-key>\\[pin.slot_list]: list the pins); a text pin is inserted. Pass `register` to leave the mark at the previous point.",
        jump,
    )?;
    command(
        reg,
        "pin.store",
        "Store point or the active region in a pin slot. Pass `point` for the position, `text` for the text between point and mark, or `rectangle` for the columns between them.",
        store,
    )?;
    command(
        reg,
        "pin.list",
        "Pick a pin and go to it, or set a pin at point named as typed; \\<picker:pins>\\[pin.act] renames, deletes or re-slots it.",
        list_command,
    )?;
    command(reg, "pin.set", "Set a named pin at point.", set)?;
    command(reg, "pin.delete", "Delete a pin.", delete_command)?;
    command(reg, "pin.rename", "Rename a pin.", rename_command)?;
    super::command_in(
        reg,
        StaticPlace::States(&[MAP]),
        "pin.act",
        "In the pin picker of `pin.list`: act on the current pin: rename, delete or re-slot it.",
        act_key,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pin_named_after_an_edit_tracks_the_mapped_point() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        h.type_text("word");
        h.update(|cx| {
            let ed = cx.editor();
            let view = ed.focused_view(ed.focused_frame().expect("frame")).expect("view");
            let buffer = ed.views[view].buffer;
            cx.edit(buffer).expect("edit").insert(0, "new ").expect("prefix");
            set_here(cx, view, buffer, "after").expect("pin");
            let saved = document(cx).get();
            assert_eq!(saved.get("after").and_then(|p| p.pos).map(|p| p.byte), Some(8));
        });
    }

    fn place(path: &str, byte: u64, rear: &str, front: &str) -> Bookmark {
        Bookmark {
            name: String::new(),
            kind: FILE.to_owned(),
            path: PathBuf::from(path),
            pos: Some(BookmarkPos {
                line: 0,
                col: 0,
                byte,
            }),
            front: front.to_owned(),
            rear: rear.to_owned(),
            created: 1,
            modified: 1,
            slot: None,
            stored: false,
        }
    }

    fn labels(pins: &Bookmarks) -> Vec<String> {
        let mut all: Vec<String> = pins.bookmarks.iter().map(label).collect();
        all.sort_unstable();
        all
    }

    #[test]
    fn a_slot_store_replaces_an_unnamed_holder_and_unslots_a_named_one() {
        let mut pins = Bookmarks::default();
        assert_eq!(
            store_in_slot(&mut pins, place("/p/main.rs", 0, "", ""), "a"),
            "main.rs"
        );
        assert_eq!(
            store_in_slot(&mut pins, place("/p/lib.rs", 0, "", ""), "a"),
            "lib.rs"
        );
        assert_eq!(labels(&pins), ["lib.rs [a]"], "the unnamed pin in the slot went");
        assert_eq!(rename(&mut pins, "lib.rs", "plan").ok().as_deref(), Some("plan"));
        assert_eq!(labels(&pins), ["plan [a]"], "a rename keeps the slot");
        assert!(
            pins.removed_slots.contains_key("a"),
            "the stored pin renamed is remembered as removed from its slot"
        );
        store_in_slot(&mut pins, place("/p/x.rs", 0, "", ""), "a");
        assert_eq!(
            labels(&pins),
            ["plan", "x.rs [a]"],
            "the named pin keeps its name, not the slot"
        );
        assert_eq!(
            in_slot(&pins, "a").map(|p| p.path.clone()),
            Some(PathBuf::from("/p/x.rs"))
        );
        assert!(
            pins.removed.is_empty(),
            "a stored pin is merged by its slot, so its name is never a removal"
        );
    }

    #[test]
    fn a_pin_set_under_its_default_name_stays_when_its_slot_is_taken() {
        let mut pins = Bookmarks::default();
        assert_eq!(
            set_named(&mut pins, place("/p/a.txt", 0, "", ""), "a.txt"),
            "a.txt"
        );
        assert!(reslot(&mut pins, "a.txt", Some("b")).is_ok());
        assert_eq!(labels(&pins), ["a.txt [b]"]);
        assert!(named(&pins.bookmarks[0]), "re-slotting keeps it the user's");
        store_in_slot(&mut pins, place("/p/b.txt", 0, "", ""), "b");
        assert_eq!(
            labels(&pins),
            ["a.txt", "b.txt [b]"],
            "the named pin only lost the slot"
        );
        reslot(&mut pins, "a.txt", Some("a")).ok();
        assert_eq!(
            store_in_slot(&mut pins, place("/p/a.txt", 9, "", ""), "a"),
            "a.txt<2>"
        );
        assert_eq!(labels(&pins), ["a.txt", "a.txt<2> [a]", "b.txt [b]"]);
        assert!(pins.get("a.txt").is_some_and(named));
        assert!(pins.get("a.txt<2>").is_some_and(|p| !named(p)));
    }

    #[test]
    fn a_slot_store_never_replaces_a_pin_of_its_default_name() {
        let mut pins = Bookmarks::default();
        set_named(&mut pins, place("/p/one.rs", 0, "", ""), "x.rs");
        store_in_slot(&mut pins, place("/p/x.rs", 0, "", ""), "a");
        assert_eq!(free_name(&pins, "x.rs", Some("x.rs<2>")), "x.rs<2>");
        store_in_slot(&mut pins, place("/p/x.rs", 4, "", ""), "b");
        assert_eq!(
            labels(&pins),
            ["x.rs", "x.rs<2> [a]", "x.rs<3> [b]"],
            "no pin was lost"
        );
        assert_eq!(
            pins.get("x.rs").map(|p| p.path.clone()),
            Some(PathBuf::from("/p/one.rs"))
        );
    }

    #[test]
    fn relocation_follows_the_context_as_emacs_does() {
        let text = "fn a() {}\nfn target() {}\n";
        let at = text.find("target").unwrap_or_default();
        let (rear, front) = (&text[at - 3..at], &text[at..at + 6]);
        assert_eq!(relocate_in(text, at, front, rear), at, "unchanged");
        let moved = format!("// new line\n{text}");
        let now = moved.find("target").unwrap_or_default();
        assert_eq!(
            relocate_in(&moved, at, front, rear),
            now,
            "forward to the text after it"
        );
        let earlier = "fn target() {}\n";
        assert_eq!(
            relocate_in(earlier, at.min(earlier.len()), front, rear),
            3,
            "back to the text before"
        );
        let pin = place("/f", at as u64, rear, front);
        assert_eq!(relocate(&Text::from(moved.as_str()), &pin, &mut None), now);
    }

    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "the test keeps the instances' document in a directory of its own"
    )]
    fn pins_survive_a_restart_and_merge_with_another_instance() {
        let dir = std::env::temp_dir().join(format!("ned-pins-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("the directory");
        let file = dir.join("bookmarks.json");
        let open = || ned_store::Document::<Bookmarks>::open(file.clone()).expect("opened");
        let (mut mine, mut theirs) = (open(), open());
        let mut pins = mine.get().clone();
        store_in_slot(&mut pins, place("/p/a.rs", 4, "one\n", "two\n"), "a");
        set_named(&mut pins, place("/p/n.rs", 0, "", ""), "notes");
        mine.set(pins);
        mine.save().expect("saved");
        let mut other = theirs.get().clone();
        store_in_slot(
            &mut other,
            text_pin(place("/p/b.rs", 0, "", ""), "hello".to_owned()),
            "h",
        );
        theirs.set(other);
        assert_eq!(
            theirs.save().expect("saved"),
            ned_store::SaveOutcome::Merged,
            "the other instance's save merges this one's"
        );
        let restarted = open();
        let pins = restarted.get();
        assert_eq!(
            in_slot(pins, "a").map(|p| p.path.clone()),
            Some(PathBuf::from("/p/a.rs"))
        );
        assert_eq!(in_slot(pins, "a").and_then(|p| p.pos).map(|p| p.byte), Some(4));
        assert_eq!(in_slot(pins, "h").map(|p| p.front.as_str()), Some("hello"));
        assert!(pins.get("notes").is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "the test keeps the instances' document in a directory of its own"
    )]
    fn two_instances_stores_under_one_name_keep_both_slots() {
        let dir = std::env::temp_dir().join(format!("ned-pins-apart-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("the directory");
        let file = dir.join("bookmarks.json");
        let open = || ned_store::Document::<Bookmarks>::open(file.clone()).expect("opened");
        let (mut mine, mut theirs) = (open(), open());
        let mut pins = mine.get().clone();
        store_in_slot(&mut pins, place("/p/a.txt", 0, "", ""), "a");
        mine.set(pins);
        mine.save().expect("saved");
        theirs.save().expect("merged");
        let mut pins = mine.get().clone();
        store_in_slot(&mut pins, place("/p/src/mod.rs", 0, "", ""), "c");
        store_in_slot(&mut pins, place("/p/b.txt", 0, "", ""), "a");
        mine.set(pins);
        let mut other = theirs.get().clone();
        store_in_slot(&mut other, place("/p/tests/mod.rs", 0, "", ""), "b");
        theirs.set(other);
        mine.save().expect("saved");
        theirs.save().expect("saved");
        mine.save().expect("saved");
        assert_eq!(labels(mine.get()), labels(theirs.get()), "both instances agree");
        let restarted = open();
        let pins = restarted.get();
        assert_eq!(labels(pins), ["b.txt [a]", "mod.rs [b]", "mod.rs<2> [c]"]);
        assert_eq!(
            in_slot(pins, "c").map(|p| p.path.clone()),
            Some(PathBuf::from("/p/src/mod.rs"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
