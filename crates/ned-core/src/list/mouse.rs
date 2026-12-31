// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Single left clicks on links and whole-line items wait for release so a drag can select text.

use std::ops::Range;
use std::rc::Rc;

use ned_base::{BufferId, ItemKey, Pos, ViewId};
use ned_display::{HoverSpan, MouseButton, PointerKind};
use ned_text::{DecorScope, Decoration};

use super::grammar::{self, navigable};
use super::index::{ListBehavior, Visit};
use super::{behavior_of, editable};
use crate::command::dispatch::ResolvedCall;
use crate::cx::{AsyncCx, Cx};
use crate::decor;
use crate::editor::Editor;
use crate::runtime::task::TaskScope;
use crate::view::{ops, side::Section};

pub const HOVER_FACE: &str = "highlight";
const HOVER_NAMESPACE: &str = "list.mouse";

/// Match the UI's double-click tolerance in frame pixels per axis.
pub const CLICK_FUZZ: f32 = 3.0;

#[derive(Debug, Default)]
struct Hovered(Option<(ViewId, BufferId, ItemKey)>);

struct Click {
    view: ViewId,
    buf: BufferId,
    key: ItemKey,
    behavior: Rc<dyn ListBehavior>,
    button: MouseButton,
    clicks: u8,
    fallback: Fallback,
}

#[derive(Default)]
struct Pending(Option<((f32, f32), Click)>);

#[derive(Default)]
struct Followed(bool);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fallback {
    Nothing,
    Follow,
    Visit(Visit),
}

fn item_at(ed: &Editor, buf: BufferId, p: Pos) -> Option<(Rc<dyn ListBehavior>, ItemKey)> {
    if editable::is_editing(ed, buf) {
        return None;
    }
    let behavior = behavior_of(ed, buf)?;
    let items = &ed.buffers.get(buf)?.items;
    let key = items.at(p)?;
    let item = items.get(key)?;
    navigable(Some(behavior.as_ref()), item).then_some((behavior, key))
}

fn clicked_item(ed: &Editor, buf: BufferId, p: Pos) -> Option<(Rc<dyn ListBehavior>, ItemKey)> {
    if let Some(found) = item_at(ed, buf, p) {
        return Some(found);
    }
    if editable::is_editing(ed, buf) {
        return None;
    }
    let key = grammar::line_item(ed, buf, p)?;
    Some((behavior_of(ed, buf)?, key))
}

/// Side panels also accept clicks on rows skipped by keyboard navigation.
fn line_of_item(ed: &Editor, buf: BufferId, p: Pos) -> Option<(Rc<dyn ListBehavior>, ItemKey)> {
    if editable::is_editing(ed, buf) {
        return None;
    }
    let key = ed.buffers.get(buf)?.items.at(p)?;
    first_line(ed, buf, key)
        .is_some_and(|line| (line.start..=line.end).contains(&p))
        .then_some((behavior_of(ed, buf)?, key))
}

fn first_line(ed: &Editor, buf: BufferId, key: ItemKey) -> Option<Range<Pos>> {
    let b = ed.buffers.get(buf)?;
    let range = b.items.range(key)?;
    let text = b.text();
    let line_end = text.line_range(text.line_of(range.start)).end;
    Some(range.start..range.end.min(line_end).max(range.start))
}

fn within(item: Range<Pos>, part: &Range<Pos>) -> Range<Pos> {
    let start = item.start.saturating_add(part.start).min(item.end);
    start..item.start.saturating_add(part.end).clamp(start, item.end)
}

fn mouse_face(ed: &Editor, buf: BufferId, key: ItemKey) -> Option<Range<Pos>> {
    let b = ed.buffers.get(buf)?;
    match &b.items.get(key)?.mouse {
        Some(part) => {
            let part = within(b.items.range(key)?, part);
            let text = b.text();
            let start = text.floor_char_boundary(part.start);
            Some(start..text.floor_char_boundary(part.end).max(start))
        }
        None => first_line(ed, buf, key),
    }
}

fn lit_part(ed: &Editor, buf: BufferId, key: ItemKey, p: Pos) -> Option<Range<Pos>> {
    let ranged = ed.buffers.get(buf)?.items.get(key)?.mouse.is_some();
    mouse_face(ed, buf, key).filter(|lit| !ranged || lit.contains(&p))
}

fn link_at(ed: &Editor, behavior: &dyn ListBehavior, buf: BufferId, key: ItemKey, p: Pos) -> bool {
    behavior.click_follows_link() && lit_part(ed, buf, key, p).is_some_and(|lit| lit.contains(&p))
}

pub fn keeps_point(ed: &mut Editor, view: ViewId, p: Pos, clicks: u8, void: bool) -> bool {
    let Some(buf) = ed.views.get(view).map(|v| v.buffer) else {
        return false;
    };
    ed.flush(buf);
    Section::of(ed, buf).is_some() && !editable::is_editing(ed, buf)
        || !void
            && clicks == 1
            && item_at(ed, buf, p).is_some_and(|(behavior, key)| link_at(ed, behavior.as_ref(), buf, key, p))
}

/// Defer focus so the panel's row outline doesn't flash before a visit.
pub fn opens_row(ed: &mut Editor, view: ViewId, p: Pos, clicks: u8) -> bool {
    let Some(buf) = ed.views.get(view).map(|v| v.buffer) else {
        return false;
    };
    ed.flush(buf);
    clicks == 1
        && Section::of(ed, buf).is_some()
        && clicked_item(ed, buf, p).is_some_and(|(_, key)| {
            first_line(ed, buf, key).is_some_and(|line| (line.start..=line.end).contains(&p))
        })
}

/// The first press can close a list and expose a different target underneath.
pub fn followed(ed: &mut Editor) {
    ed.ext.get_or_default::<Followed>().0 = true;
}

/// Consume the rest of the gesture before any binding or pointer sink can
/// handle the newly exposed window, including a terminal's mouse reporter.
pub(crate) fn spent(ed: &mut Editor, kind: PointerKind) -> bool {
    let Some(Followed(followed)) = ed.ext.get_mut::<Followed>() else {
        return false;
    };
    match kind {
        PointerKind::Press {
            button: MouseButton::Left,
            clicks,
        } => {
            *followed &= clicks > 1;
            *followed
        }
        PointerKind::Release {
            button: MouseButton::Left,
        } => *followed,
        _ => false,
    }
}

/// A visit can replace the window's buffer without moving the pointer.
pub fn hovered(ed: &Editor) -> Option<HoverSpan> {
    let (view, buf, key) = ed.ext.get::<Hovered>()?.0?;
    if ed.views.get(view)?.buffer != buf || editable::is_editing(ed, buf) {
        return None;
    }
    let range = if Section::of(ed, buf).is_some() {
        first_line(ed, buf, key)?
    } else {
        mouse_face(ed, buf, key)?
    };
    Some(HoverSpan { view, range })
}

fn near(pressed: (f32, f32), pos: (f32, f32)) -> bool {
    (pressed.0 - pos.0).abs() <= CLICK_FUZZ && (pressed.1 - pos.1).abs() <= CLICK_FUZZ
}

/// On ordinary text the pointer sink selects the window and places point before a left click.
pub fn press(
    cx: &mut Cx<'_>,
    view: ViewId,
    p: Pos,
    pos: (f32, f32),
    button: MouseButton,
    clicks: u8,
    void: bool,
) {
    let ed = cx.editor();
    // The previous release may have happened outside the window.
    ed.ext.get_or_default::<Pending>().0 = None;
    let Some(buf) = ed.views.get(view).map(|v| v.buffer) else {
        return;
    };
    ed.flush(buf);
    let side = Section::of(ed, buf).is_some();
    let (behavior, key, row) = match clicked_item(ed, buf, p) {
        Some((behavior, key)) => (behavior, key, true),
        // Live's group headers take clicks through the behaviour alone.
        None if side => match line_of_item(ed, buf, p) {
            Some((behavior, key)) => (behavior, key, false),
            None => return,
        },
        None => return,
    };
    // Empty space can map inside a clipped link for selection. Only whole rows take such clicks.
    if void && !side && !behavior.whole_lines() {
        return;
    }
    // A click below the rows must not open the last one.
    if side && row && !first_line(ed, buf, key).is_some_and(|line| (line.start..=line.end).contains(&p)) {
        return;
    }
    let single = (button, clicks) == (MouseButton::Left, 1);
    let link = single && row && (side || link_at(ed, behavior.as_ref(), buf, key, p));
    let fallback = match (button, clicks) {
        _ if !row => Fallback::Nothing,
        (MouseButton::Left, 1) if link => Fallback::Follow,
        (MouseButton::Left, 2) if !side => Fallback::Visit(Visit::Here),
        (MouseButton::Middle, 1) => Fallback::Visit(Visit::Other),
        _ => Fallback::Nothing,
    };
    let click = Click {
        view,
        buf,
        key,
        behavior,
        button,
        clicks,
        fallback,
    };
    if single && (link || click.behavior.whole_lines()) {
        if side && row {
            grammar::goto_item(cx, view, buf, key);
        }
        cx.editor().ext.get_or_default::<Pending>().0 = Some((pos, click));
        return;
    }
    run(cx, click);
}

pub fn holds(ed: &mut Editor, pos: (f32, f32)) -> bool {
    let pending = &mut ed.ext.get_or_default::<Pending>().0;
    let held = pending.as_ref().is_some_and(|(pressed, _)| near(*pressed, pos));
    if !held {
        *pending = None;
    }
    held
}

/// Use the pressed item even if the pointer is over different text on release.
pub fn release(cx: &mut Cx<'_>, pos: Option<(f32, f32)>) -> Option<ResolvedCall> {
    let ed = cx.editor();
    let (pressed, click) = ed.ext.get_or_default::<Pending>().0.take()?;
    if !near(pressed, pos?) {
        return None;
    }
    if click.fallback == Fallback::Follow {
        followed(ed);
        if let Some(section) = Section::of(ed, click.buf) {
            return panel_visit(ed, section, &click);
        }
    }
    run(cx, click);
    None
}

/// A row press leaves focus in place, so the panel needn't be selected.
fn panel_visit(ed: &mut Editor, section: Section, click: &Click) -> Option<ResolvedCall> {
    ed.flush(click.buf);
    let frame = ops::locate(ed, click.view)?.frame;
    let view = ed.views.get(click.view)?;
    if view.buffer != click.buf {
        return None;
    }
    let key = ed.buffers.get(click.buf)?.items.at(view.sels.primary().head)?;
    if key != click.key {
        return None;
    }
    let command = match section {
        Section::Files => "dir.side_visit",
        Section::Live => "list.visit_other",
    };
    ResolvedCall::mouse(ed, command, None, frame, click.view)
}

fn run(cx: &mut Cx<'_>, click: Click) {
    cx.spawn(TaskScope::QuitScoped, "list.click", move |core| {
        Box::pin(async move {
            let Click {
                view,
                buf,
                key,
                behavior,
                button,
                clicks,
                fallback,
            } = click;
            let taken = behavior.click(core.clone(), buf, key, button, clicks).await;
            let done = match taken {
                Ok(true) => Ok(()),
                Ok(false) => grammar_click(&core, view, buf, key, fallback).await,
                Err(err) => Err(err),
            };
            if let Err(err) = done {
                let _ = core.update(|cx| cx.editor().report_error("list.click", &err));
            }
        })
    });
}

async fn grammar_click(
    core: &AsyncCx,
    view: ViewId,
    buf: BufferId,
    key: ItemKey,
    action: Fallback,
) -> crate::command::def::CmdResult {
    let how = match action {
        Fallback::Nothing => return Ok(()),
        Fallback::Follow => Visit::Here,
        Fallback::Visit(how) => how,
    };
    core.update(|cx| {
        // The clicked window may have closed while the behaviour handled the click.
        let _ = crate::view::ops::select(cx.editor(), view);
    })?;
    grammar::visit_key(core, view, buf, key, how).await
}

pub fn hover(ed: &mut Editor, at: Option<(ViewId, Pos)>) {
    let target = at.and_then(|(view, p)| {
        let buf = ed.views.get(view)?.buffer;
        if Section::of(ed, buf).is_some() {
            let (behavior, key) = line_of_item(ed, buf, p)?;
            let item = ed.buffers.get(buf)?.items.get(key)?;
            let row = first_line(ed, buf, key).filter(|_| navigable(Some(behavior.as_ref()), item))?;
            return Some(((view, buf, key), (row, None)));
        }
        let (behavior, key) = item_at(ed, buf, p)?;
        let lit = lit_part(ed, buf, key, p)?;
        Some(((view, buf, key), (lit, Some(behavior.hover_face()))))
    });
    let (target, lit) = target.unzip();
    let hovered = ed.ext.get_or_default::<Hovered>();
    if hovered.0 == target {
        return;
    }
    let left = std::mem::replace(&mut hovered.0, target);
    let ns = decor::namespace(ed, HOVER_NAMESPACE);
    if let Some((_, buf, _)) = left
        && let Some(b) = ed.buffers.get_mut(buf)
    {
        b.derived().decor.replace(ns, None, Vec::new());
    }
    let Some(((view, buf, _), (range, face))) = target.zip(lit) else {
        return;
    };
    let highlight = match face {
        Some(face) => {
            let Some(face) = ed.reg.faces.id(face) else {
                return;
            };
            Decoration {
                scope: DecorScope::View(view),
                priority: 50,
                ..Decoration::highlight(range, face)
            }
        }
        None => {
            let Some(faces) = crate::view::side::style::faces(ed) else {
                return;
            };
            Decoration {
                scope: DecorScope::View(view),
                ..crate::view::side::style::hover_row(&faces, range)
            }
        }
    };
    if let Some(b) = ed.buffers.get_mut(buf) {
        b.derived().decor.replace(ns, None, vec![highlight]);
    }
}
