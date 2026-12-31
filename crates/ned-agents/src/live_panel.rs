// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The Live side window shows this instance's terminals and agents.
//! Its rows use the shared measurements from Zed's project panel.
//! Section geometry belongs to the tab, entries to the instance.

use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, ItemKey, ViewId};
use ned_core::buffer::state::STATE_CHANGED;
use ned_core::buffer::{BufferFlags, BufferKind, BufferSpec};
use ned_core::command::{CmdResult, CommandDef, Handler, StaticPlace};
use ned_core::decor::lines::{LineLook, LineLookSlot, LineSight};
use ned_core::event::bus::{BufferKinds, Scope, SubOptions, Subscription, subscribe_with};
use ned_core::event::kinds::EventKind;
use ned_core::list::{self, Item, ItemFlags, ItemKind, ListBehavior, Target, Visit};
use ned_core::mode::{self, ModeDef, ModeKind, activate};
use ned_core::option::opt;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::section::{KeyedBlock, keyed::keyed_doc, render_inline};
use ned_core::session::recipe::{self, BufferRecipe, Saver};
use ned_core::session::restore;
use ned_core::value::Handle;
use ned_core::view::display_rule::Fit;
use ned_core::view::pointer::OnHover;
use ned_core::view::side::style::{self as side_style, INDENT};
use ned_core::view::side::{self, KeepsWindow, Section, SideFamily};
use ned_core::view::{DisplayAction, DisplayParams, display_buffer, ops};
use ned_core::{AsyncCx, Callback, CmdError, Cx, Editor, Value};
use ned_display::{Icon, IconShape};
use ned_text::{DecorKind, DecorScope, Decoration, HistoryPolicy, SpanProps, StyledText};
use smallvec::SmallVec;

use crate::{
    live, live_actions,
    live_rows::{self, Entry, GroupKey},
};

const KIND: &str = "live";

#[derive(Debug)]
struct Look {
    side: Option<side_style::Faces>,
    prose: Option<ned_base::FaceId>,
    numbers: bool,
}

impl LineLook for Look {
    fn epoch(&self) -> u64 {
        u64::from(self.prose.is_some()) | u64::from(self.numbers) << 1
    }

    fn line(&self, sight: &LineSight<'_>, line: u32, draw: &mut dyn FnMut(ned_text::Decoration)) {
        let Some(faces) = &self.side else {
            return;
        };
        let range = sight.text.line_range(line);
        let Some(payload) = sight.items.starting_at(range.start).map(|(_, payload)| payload) else {
            return;
        };
        let text = sight.text.slice(range.clone()).to_cow();
        let column = |cells| byte_offset(&text, cells);
        let prose = self.prose.is_some();
        if payload.downcast_ref::<Message>().is_some() {
            let style = prose.then_some(ned_text::ProseStyle::Regular);
            let words = range.start + column(INDENT + side_style::LEAD)..range.end;
            draw(side::sized(words, faces.detail, side_style::DETAIL_PCT, style));
            return;
        }
        let entry = payload.downcast_ref::<Entry>().is_some();
        if sight.current.is_some_and(|(_, focused)| focused) {
            side_style::current_row(faces, sight, line, draw);
        }
        if let Some(Heading { title, .. }) = payload.downcast_ref::<Heading>() {
            let start = column(INDENT + side_style::LEAD);
            let end = (start + title.len()).min(text.len());
            let count = end + side_style::DETAIL_GAP;
            let pct = side_style::DETAIL_PCT;
            let style = |weight| prose.then(|| ned_text::ProseStyle::of(weight, false));
            let title = range.start + start..range.start + end;
            draw(side::sized(
                title,
                faces.title.0,
                pct,
                style(side_style::TITLE_WEIGHT),
            ));
            if count < text.len() {
                draw(side::sized(
                    range.start + count..range.end,
                    faces.detail,
                    pct,
                    style(400),
                ));
            }
        } else if let Some(face) = self.prose
            && entry
        {
            draw(side::prose(
                range.start + column(name_column(self.numbers))..range.end,
                face,
            ));
        }
    }
}

fn name_column(numbers: bool) -> usize {
    side_style::NAME + usize::from(numbers)
}

fn numbers(ed: &Editor) -> bool {
    opt(
        ed,
        live_rows::SHOW_NUMBERS,
        BufferId::default(),
        ViewId::default(),
    )
}

fn byte_offset(text: &str, chars: usize) -> usize {
    text.char_indices().nth(chars).map_or(text.len(), |(at, _)| at)
}

fn font(ed: &mut Editor, buf: BufferId) {
    let (family, scale) = side::font(ed);
    side::apply_font(ed, buf, family, scale);
    let look = Look {
        side: side_style::faces(ed),
        prose: ed
            .reg
            .faces
            .id(ned_core::face::VARIABLE_PITCH_FACE)
            .filter(|_| family == SideFamily::Prose),
        numbers: numbers(ed),
    };
    if let Some(b) = ed.buffers.get_mut(buf) {
        b.ext.insert(LineLookSlot(Arc::new(look)));
    }
    // The details at the rows' edge follow the family too.
    ed.ext.get_or_default::<Watch>().dirty = true;
}

fn font_changed(cx: &mut Cx<'_>, _: &[Value]) -> Result<Value, CmdError> {
    look_changed(cx.editor());
    Ok(Value::Nil)
}

pub(crate) fn look_changed(ed: &mut Editor) {
    if let Some(buf) = existing(ed) {
        font(ed, buf);
    }
}

struct PanelBuffer {
    query: String,
    id: BufferId,
    hovered: Option<(ViewId, Entry)>,
    hover_echo: Option<(ned_base::FrameId, Arc<str>)>,
    folded: Vec<GroupKey>,
}

#[derive(Default)]
struct Watch {
    dirty: bool,
    /// Panels to position on the editor's entry once the rows are ready.
    follow: SmallVec<[ViewId; 1]>,
    bands_dirty: bool,
    renders: u64,
    scans: u64,
}

pub fn counts(ed: &Editor) -> (u64, u64) {
    ed.ext.get::<Watch>().map_or((0, 0), |w| (w.renders, w.scans))
}

#[derive(Debug)]
struct Heading {
    key: GroupKey,
    title: Arc<str>,
}

pub(crate) fn is_heading(item: &Item) -> bool {
    item.payload
        .as_ref()
        .is_some_and(|p| p.downcast_ref::<Heading>().is_some())
}

pub(crate) fn existing(ed: &Editor) -> Option<BufferId> {
    ed.ext
        .get::<PanelBuffer>()
        .map(|b| b.id)
        .filter(|id| ed.buffers.get(*id).is_some())
}

fn buffer(cx: &mut Cx<'_>) -> Result<BufferId, CmdError> {
    let ed = cx.editor();
    if let Some(buf) = existing(ed) {
        return Ok(buf);
    }
    let mode =
        mode::named(ed, "live-panel").ok_or_else(|| CmdError::user("The live-panel mode is not defined"))?;
    let buf = ed.create_singleton(BufferSpec {
        history: HistoryPolicy::None,
        ..BufferSpec::new("Live", BufferKind::Special)
            .tool(KIND)
            .with_flags(BufferFlags::READ_ONLY | BufferFlags::NO_LINE_NUMBERS)
    });
    if let Some(b) = ed.buffers.get_mut(buf) {
        b.ext.insert(KeepsWindow);
        b.ext.insert(Section::Live);
        b.ext.insert(ned_core::buffer::name::RenameRow(|ed, view, _| {
            at(ed, view)
                .map(|entry| entry.buffer)
                .ok_or_else(|| CmdError::user("Choose a Live entry first"))
        }));
        b.ext.insert(OnHover(hover_moved));
    }
    activate::set_major(cx, buf, mode)?;
    font(cx.editor(), buf);
    cx.editor().ext.insert(PanelBuffer {
        id: buf,
        hovered: None,
        hover_echo: None,
        query: String::new(),
        folded: Vec::new(),
    });
    Ok(buf)
}

/// Only the hovered window draws the cross over the shared row's state icon.
fn hover_moved(cx: &mut Cx<'_>, buf: BufferId, _: Option<(ViewId, ned_base::Pos)>) {
    let ed = cx.editor();
    ed.flush(buf);
    let now = hovered_entry(ed);
    if ed.ext.get::<PanelBuffer>().is_some_and(|p| p.hovered != now) {
        draw_cross(ed, buf, now);
    }
}

fn hover_echo(ed: &mut Editor, hover: Option<(ViewId, Entry)>) {
    let shown = hover.and_then(|(view, entry)| {
        let frame = ops::locate(ed, view)?.frame;
        if !ed.frames.get(frame)?.echo.prompts.is_empty() {
            return None;
        }
        let b = ed.buffers.get(entry.buffer)?;
        let dir = live_rows::Saved::of(ed, b).map_or(b.dir.as_path(), |s| s.dir);
        let dir = ned_core::files::visit::abbreviate_dir(dir);
        Some((frame, Arc::<str>::from(dir)))
    });
    let Some(panel) = ed.ext.get_mut::<PanelBuffer>() else {
        return;
    };
    let moved = panel.hovered != hover;
    panel.hovered = hover;
    if !moved && panel.hover_echo == shown {
        return;
    }
    if let Some((frame, previous)) = panel.hover_echo.take()
        && let Some(frame) = ed.frames.get_mut(frame)
        && frame.echo.message.as_ref() == Some(&previous)
    {
        frame.echo.message = None;
    }
    if let Some((frame, text)) = shown
        && (moved || ed.frames[frame].echo.message.is_none())
    {
        panel.hover_echo = Some((frame, Arc::clone(&text)));
        ned_core::prompt::echo::flash(ed, frame, &text);
    }
}

fn draw_cross(ed: &mut Editor, buf: BufferId, hover: Option<(ViewId, Entry)>) {
    let Some(faces) = side_style::faces(ed) else {
        return;
    };
    let ns = ned_core::decor::namespace(ed, "live-hover");
    let start = name_column(numbers(ed)) - side_style::ICON - 1;
    let mut decorations = Vec::new();
    if let Some((view, entry)) = hover
        && let Some(h) = list::mouse::hovered(ed)
        && let Some(b) = ed.buffers.get(buf)
    {
        // The lead consists of ASCII spaces and an optional digit. The two icon cells
        // can occupy more than two bytes.
        let from = h.range.start + start;
        let text = b.text().slice(from..h.range.end).to_cow();
        let len = byte_offset(&text, side_style::ICON);
        let shape = IconShape::Close;
        let cross = StyledText::plain(
            &side_style::icon_text(shape.frames()[0]),
            Some(faces.shape(shape)),
        );
        let button = Decoration {
            kind: DecorKind::Button {
                command: "live.kill".into(),
                args: Some(format!(r#"["{}"]"#, entry.key()).into()),
            },
            priority: 10,
            scope: DecorScope::View(view),
            ..Decoration::highlight(from..from + len, faces.icon)
        };
        decorations.push(Decoration {
            kind: DecorKind::Overlay { text: cross },
            ..button.clone()
        });
        decorations.push(button);
    }
    if let Some(b) = ed.buffers.get_mut(buf) {
        b.derived().decor.replace(ns, None, decorations);
    }
    hover_echo(ed, hover);
}

pub(crate) fn query(ed: &Editor) -> &str {
    ed.ext.get::<PanelBuffer>().map_or("", |p| p.query.as_str())
}

pub(crate) fn set_filter(cx: &mut Cx<'_>, query: String) -> CmdResult {
    let panel = cx
        .editor()
        .ext
        .get_mut::<PanelBuffer>()
        .ok_or_else(|| CmdError::user("Live is closed"))?;
    panel.query = query;
    let id = panel.id;
    render(cx, id)
}

pub(crate) fn at(ed: &Editor, view: ViewId) -> Option<Entry> {
    let v = ed.views.get(view)?;
    if Some(v.buffer) != existing(ed) {
        return None;
    }
    let items = &ed.buffers.get(v.buffer)?.items;
    let key = items.at(v.sels.primary().head)?;
    items.get(key)?.payload.as_ref()?.downcast_ref::<Entry>().copied()
}

fn push(out: &mut KeyedBlock, text: &str, face: Option<ned_base::FaceId>) {
    let start = out.text.len();
    out.text.push_str(text);
    if face.is_some() {
        out.runs.push((
            start..out.text.len(),
            SpanProps {
                face,
                ..SpanProps::default()
            },
        ));
    }
}

fn heading(faces: &side_style::Faces, group: &live_rows::Group, open: bool) -> KeyedBlock {
    let title = &group.title;
    let rows = group.rows.len();
    let styled = side_style::header(faces, open, title, &rows.to_string(), false);
    let mut block = KeyedBlock::new(&format!("group:{:?}", group.key), &styled.text);
    block.runs = styled
        .faces
        .iter()
        .map(|(range, face)| {
            (
                range.start as usize..range.end as usize,
                SpanProps {
                    face: Some(*face),
                    ..SpanProps::default()
                },
            )
        })
        .collect();
    block.item = Some(
        Item::new(ItemKind::Entry)
            .with_flags(ItemFlags::SKIP)
            .with_payload(Arc::new(Heading {
                key: group.key,
                title: title.clone(),
            })),
    );
    block
}

const NOTHING_RUNS: &str = "No terminals or agents";

fn quiet(key: &str, text: &str, face: Option<ned_base::FaceId>) -> KeyedBlock {
    let mut block = KeyedBlock::new(key, if text.is_empty() { "\n" } else { "" });
    let mut item = Item::new(ItemKind::Entry).with_flags(ItemFlags::SKIP);
    if !text.is_empty() {
        block.text.push_str(&" ".repeat(INDENT + side_style::LEAD));
        push(&mut block, text, face);
        item = item.with_payload(Arc::new(Message));
    }
    block.item = Some(item);
    block
}

#[derive(Debug)]
struct Message;

fn state_icon(icon: Icon) -> Option<IconShape> {
    icon.shape.or(match icon.fallback {
        "●" | "?" => Some(IconShape::Indicator),
        "✓" => Some(IconShape::Check),
        "×" => Some(IconShape::Error),
        "○" | "⋯" | "–" => Some(IconShape::IndicatorRing),
        _ => None,
    })
}

fn group_at(ed: &Editor, buf: BufferId, p: ned_base::Pos) -> Option<GroupKey> {
    let items = &ed.buffers.get(buf)?.items;
    items
        .iter()
        .take_while(|(_, range, _)| range.start <= p)
        .filter_map(|(_, _, item)| Some(item.payload.as_ref()?.downcast_ref::<Heading>()?.key))
        .last()
}

fn render(cx: &mut Cx<'_>, buf: BufferId) -> CmdResult {
    let now = cx.services().clock.now();
    let ed = cx.editor();
    ed.flush(buf);
    // A folded group's header has no entry, so remember the group too.
    let selected: Vec<_> = ed
        .views
        .iter()
        .filter(|(_, v)| v.buffer == buf)
        .map(|(v, view)| (v, at(ed, v), group_at(ed, buf, view.sels.primary().head)))
        .collect();
    let (groups, mut changes_in) = live_rows::groups(ed, now, live_rows::Scope::All, query(ed));
    let faces = side_style::faces(ed).ok_or_else(|| CmdError::user("Live is unavailable"))?;
    let folded = ed
        .ext
        .get::<PanelBuffer>()
        .map(|p| p.folded.clone())
        .unwrap_or_default();
    let (blocked, blocked_mark) = (
        ed.reg.faces.id("agents-blocked"),
        ed.reg.faces.id("agents-blocked-mark"),
    );
    let numbers = numbers(ed);
    let mut rows = Vec::new();
    let mut looks = Vec::new();
    let mut count = 0;
    for group in groups {
        if !rows.is_empty() {
            rows.push(quiet(&format!("gap:{:?}", group.key), "", None));
        }
        let open = !folded.contains(&group.key);
        rows.push(heading(&faces, &group, open));
        if !open {
            continue;
        }
        for row in group.rows {
            count += 1;
            let mut block = KeyedBlock::new(&row.entry.key(), &" ".repeat(INDENT));
            let lead = match (numbers, count < 10) {
                (true, true) => format!("{count} "),
                (true, false) => " ".repeat(2),
                (false, _) => " ".to_owned(),
            };
            push(&mut block, &lead, Some(faces.detail));
            let state = row.state.as_ref().and_then(|s| {
                let (icon, face) = s.icon?;
                // Keep the waiting label's background off the icon.
                let face = if Some(face) == blocked {
                    blocked_mark.unwrap_or(face)
                } else {
                    face
                };
                Some((state_icon(icon)?, icon.fallback, face))
            });
            let icon = state.map(|(shape, glyph, face)| {
                let at = block.text.len();
                push(
                    &mut block,
                    &side_style::icon_text(glyph),
                    Some(faces.shape(shape)),
                );
                (at..block.text.len(), face)
            });
            if icon.is_none() {
                block.text.push_str(&" ".repeat(side_style::ICON));
            }
            block.text.push(' ');
            block.text.push_str(&row.name);
            if let Some(after) = row.changes_in {
                changes_in = Some(changes_in.map_or(after, |soonest| soonest.min(after)));
            }
            looks.push(RowLook {
                entry: row.entry,
                icon,
                activity: row.activity(ed),
                brief: row.brief,
                clock: row.state.and_then(|s| s.clock),
            });
            block.item = Some(
                Item::new(ItemKind::Entry)
                    .with_target(Target::Buffer(row.entry.buffer))
                    .with_payload(Arc::new(row.entry)),
            );
            rows.push(block);
        }
    }
    let q = query(ed);
    if rows.is_empty() {
        let empty = if q.is_empty() {
            NOTHING_RUNS.to_owned()
        } else {
            format!("No matches for {q}")
        };
        rows.push(quiet("empty", &empty, Some(faces.detail)));
    }
    if let Some(after) = changes_in {
        live_rows::tick(cx, after);
    } else {
        live_rows::stop_panel_clock(cx.editor());
    }
    render_inline(cx, buf, keyed_doc(&rows))
        .map_err(|err| err.on_stale(|| CmdError::user("Live was closed")))?;
    for (view, entry, group) in selected {
        // Keep a surviving row through a redraw, including between a mouse press and release.
        if entry.is_some() && at(cx.editor(), view) == entry {
            continue;
        }
        let ed = cx.editor();
        if ops::locate(ed, view).is_some_and(|loc| ops::selected(ed, loc.frame) != Some(view)) {
            follow_editor(cx, view, false);
            continue;
        }
        // Only point follows a saved row into its new process. An action
        // already underway still has to match the original Entry.
        let current = entry
            .filter(|e| e.saved())
            .and_then(|e| Entry::of(ed, restore::live(ed, e.buffer)?))
            .or(entry);
        let items = &cx
            .editor()
            .buffers
            .get(buf)
            .ok_or_else(|| CmdError::user("Live was closed"))?
            .items;
        let to_header = entry.is_none() || current != entry || group.is_some_and(|g| folded.contains(&g));
        let holds = |i: &Item, entry: Option<Entry>| {
            let Some(p) = i.payload.as_ref() else {
                return false;
            };
            match entry {
                Some(entry) => p.downcast_ref::<Entry>() == Some(&entry),
                None => p.downcast_ref::<Heading>().is_some_and(|h| Some(h.key) == group),
            }
        };
        let key = items
            .first(|_, i| holds(i, current))
            .or_else(|| to_header.then(|| items.first(|_, i| holds(i, None))).flatten())
            .or_else(|| items.first(|_, i| i.target.is_some()));
        if let Some(key) = key {
            list::grammar::goto_item(cx, view, buf, key);
        }
    }
    let metrics = cx.services().metrics.load_full();
    let ed = cx.editor();
    let prose = side::font(ed).0 == SideFamily::Prose;
    let widths: SmallVec<[_; 1]> = windows(ed)
        .filter_map(|(view, _)| side_style::RowWidth::of(ed, view, &metrics, prose))
        .collect();
    let ns = ned_core::decor::namespace(ed, "live-rows");
    if let Some(b) = ed.buffers.get_mut(buf) {
        let text = b.text();
        let mut decor = Vec::new();
        // Headers and gaps have no matching entry in `looks`.
        let mut looks = looks.iter();
        for (_, range, item) in b.items.iter() {
            let Some(entry) = item.payload.as_ref().and_then(|p| p.downcast_ref::<Entry>()) else {
                continue;
            };
            let Some(look) = looks.next().filter(|look| look.entry == *entry) else {
                continue;
            };
            if let Some((at, face)) = &look.icon {
                let icon = range.start + at.start..range.start + at.end;
                decor.push(Decoration::highlight(icon, *face));
            }
            let line = text.line_range(text.line_of(range.start));
            let row = text.slice(line.clone()).to_cow();
            for width in &widths {
                width.details(
                    &faces,
                    line.start,
                    &row,
                    name_column(numbers),
                    (&look.activity, &look.brief, look.clock.as_deref()),
                    &mut |d| decor.push(d),
                );
            }
        }
        b.derived().decor.replace(ns, None, decor);
    }
    let hover = hovered_entry(ed);
    if hover.is_some() || ed.ext.get::<PanelBuffer>().is_some_and(|p| p.hovered.is_some()) {
        draw_cross(ed, buf, hover);
    }
    let watch = ed.ext.get_or_default::<Watch>();
    watch.renders += 1;
    watch.bands_dirty = true;
    Ok(())
}

/// The icon's byte range is relative to the start of the row.
struct RowLook {
    entry: Entry,
    icon: Option<(std::ops::Range<usize>, ned_base::FaceId)>,
    activity: String,
    brief: String,
    clock: Option<String>,
}

fn fold(cx: &mut Cx<'_>, group: GroupKey) -> CmdResult {
    let panel = cx
        .editor()
        .ext
        .get_mut::<PanelBuffer>()
        .ok_or_else(|| CmdError::user("Live is closed"))?;
    if let Some(at) = panel.folded.iter().position(|t| *t == group) {
        panel.folded.remove(at);
    } else {
        panel.folded.push(group);
    }
    let id = panel.id;
    let ed = cx.editor();
    ed.flush(id);
    let inside: Vec<ViewId> = ed
        .views
        .iter()
        .filter(|(_, v)| v.buffer == id && group_at(ed, id, v.sels.primary().head) == Some(group))
        .map(|(v, _)| v)
        .collect();
    render(cx, id)?;
    let ed = cx.editor();
    let header = ed.buffers.get(id).and_then(|b| {
        b.items.first(|_, i| {
            i.payload
                .as_ref()
                .and_then(|p| p.downcast_ref::<Heading>())
                .is_some_and(|h| h.key == group)
        })
    });
    if let Some(header) = header {
        for view in inside {
            list::grammar::goto_item(cx, view, id, header);
        }
    }
    Ok(())
}

fn fold_here(cx: &mut Cx<'_>, view: ViewId) -> CmdResult {
    let ed = cx.editor();
    let buf = ned_core::view::flushed_buffer_of(ed, view)?;
    let group = group_at(ed, buf, ed.views[view].sels.primary().head)
        .ok_or_else(|| CmdError::user("No Live group here"))?;
    fold(cx, group)
}

pub(crate) fn changed(cx: &mut Cx<'_>, _: &[Value]) -> Result<Value, CmdError> {
    cx.editor().ext.get_or_default::<Watch>().dirty = true;
    Ok(Value::Nil)
}

/// A selected panel keeps its cursor unless its main window changed buffers.
fn follow_after_refresh(ed: &mut Editor, changed: Option<ViewId>) {
    if existing(ed).is_none() {
        return;
    }
    let panels: SmallVec<[_; 1]> = windows(ed)
        .filter_map(|(panel, focused)| {
            (!focused || changed.is_some_and(|v| side::main_window(ed, panel) == Some(v))).then_some(panel)
        })
        .collect();
    let watch = ed.ext.get_or_default::<Watch>();
    watch.bands_dirty = true;
    let pending = &mut watch.follow;
    for panel in panels {
        if !pending.contains(&panel) {
            pending.push(panel);
        }
    }
}

fn window_changed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(Value::Handle(Handle::View(view))) = args.get(1) {
        follow_after_refresh(cx.editor(), Some(*view));
    }
    Ok(Value::Nil)
}

fn focus_changed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    live::dismiss_unfocused_preview(cx.editor());
    follow_after_refresh(cx.editor(), None);
    preview_at_point(cx, args)
}

fn layout_changed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    live::dismiss_unfocused_preview(cx.editor());
    follow_after_refresh(cx.editor(), None);
    changed(cx, args)
}

/// A visit from the agents list can put the terminal in a selected popup.
fn shown_entry(ed: &Editor, panel: ViewId) -> Option<Entry> {
    let loc = ops::locate(ed, panel)?;
    let tab = ed.frames.get(loc.frame)?.tabs.get(loc.tab)?;
    let entry = |view| {
        let buffer = ned_core::term::ScreenPreview::target(ed, view).unwrap_or(ed.views.get(view)?.buffer);
        Entry::of(ed, buffer)
    };
    entry(tab.selected).or_else(|| entry(side::main_window(ed, panel)?))
}

fn entry_key(b: &ned_core::buffer::Buffer, entry: Entry) -> Option<ItemKey> {
    b.items
        .first(|_, i| matches!(i.target, Some(Target::Buffer(id)) if id == entry.buffer))
}

/// Scrolling can move point away from the entry shown in the tab's editor.
fn inactive_bands(ed: &mut Editor) {
    let Some(buf) = existing(ed) else { return };
    let Some(faces) = side_style::faces(ed) else {
        return;
    };
    ed.flush(buf);
    let ns = ned_core::decor::namespace(ed, "live-current");
    let Some(b) = ed.buffers.get(buf) else { return };
    let bands = windows(ed)
        .filter_map(|(view, selected)| {
            if selected {
                return None;
            }
            let key = entry_key(b, shown_entry(ed, view)?)?;
            let line = b.text().line_of(b.items.range(key)?.start);
            Some(Decoration {
                scope: DecorScope::View(view),
                ..side_style::current_band(&faces, b.text().line_range(line), false)
            })
        })
        .collect();
    if let Some(b) = ed.buffers.get_mut(buf) {
        b.derived().decor.replace(ns, None, bands);
    }
}

fn follow_editor(cx: &mut Cx<'_>, view: ViewId, focus: bool) {
    let ed = cx.editor();
    let Ok(buf) = ned_core::view::flushed_buffer_of(ed, view) else {
        return;
    };
    // Clearing a preview for an unopened row also changes the main window.
    // Don't follow that change back to the file or agent under the preview.
    if !focus
        && let Some(preview) = ed.ext.get::<Previewed>().filter(|p| p.panel == view)
        && let Some(main) = side::main_window(ed, view)
        && preview.shown == (main, ed.views[main].buffer)
    {
        return;
    }
    let shown = shown_entry(ed, view);
    if (!focus || shown.is_some()) && at(ed, view) == shown {
        return;
    }
    let Some(b) = ed.buffers.get(buf) else { return };
    let row = shown.and_then(|entry| entry_key(b, entry)).or_else(|| {
        b.items
            .first(|_, i| if focus { i.target.is_some() } else { is_heading(i) })
    });
    if let Some(row) = row {
        list::grammar::goto_item(cx, view, buf, row);
    }
}

fn refresh_step(cx: &mut Cx<'_>) {
    let watch = cx.editor().ext.get_or_default::<Watch>();
    let follow = std::mem::take(&mut watch.follow);
    if std::mem::take(&mut watch.dirty) {
        refresh_rows(cx);
    }
    for view in follow {
        follow_editor(cx, view, false);
    }
    let ed = cx.editor();
    if std::mem::take(&mut ed.ext.get_or_default::<Watch>().bands_dirty) {
        inactive_bands(ed);
    }
}

fn refresh_rows(cx: &mut Cx<'_>) {
    let ed = cx.editor();
    ed.ext.get_or_default::<Watch>().scans += 1;
    if windows(ed).next().is_none() {
        live_rows::stop_panel_clock(ed);
        return;
    }
    let Some(id) = existing(ed) else {
        return;
    };
    if let Err(err) = render(cx, id) {
        cx.editor().report_error("live.refresh", &err);
    }
}

fn windows(ed: &Editor) -> impl Iterator<Item = (ViewId, bool)> + '_ {
    ed.frames.iter().filter_map(|(f, frame)| {
        if ned_core::server::frontend_of(ed, f).is_none() || ned_core::server::quick_hidden(ed, f) {
            return None;
        }
        let panel = side::windows(ed, f, frame.current)
            .iter()
            .find(|w| w.section.is_some_and(|s| s.kind == Section::Live))?;
        Some((panel.view, frame.tab()?.selected == panel.view))
    })
}

pub(crate) fn panel(cx: &mut Cx<'_>, toggle: bool) -> CmdResult {
    let ed = cx.editor();
    let source = ed.focused_frame().and_then(|f| ops::selected(ed, f));
    if let Some(source) = source {
        ned_core::view::flushed_buffer_of(ed, source)?;
    }
    if let Some(view) = Section::Live.window(ed) {
        let focused = ops::locate(ed, view).is_some_and(|l| ops::selected(ed, l.frame) == Some(view));
        // Closing Live from another panel must return focus to the editor.
        if focused || toggle && side::panel_selected(ed, view) {
            let main = side::main_window(ed, view).ok_or_else(|| CmdError::user("No editor window"))?;
            ops::select(ed, main)?;
        }
        if toggle {
            ops::delete(ed, view)?;
        } else if !focused {
            ops::select(ed, view)?;
            follow_editor(cx, view, true);
        }
        return Ok(());
    }
    let (position, cols) = side::placement(ed);
    let buf = buffer(cx)?;
    let action = DisplayAction::Side {
        side: position.into(),
        slot: 0,
        size: Some(Fit::MaxRows(cols)),
    };
    let view = display_buffer(
        cx,
        buf,
        action,
        DisplayParams {
            select: true,
            dedicated: true,
            ..DisplayParams::PLAIN
        },
    )
    .ok_or_else(|| CmdError::user("No room for Live"))?;
    render(cx, buf)?;
    follow_editor(cx, view, true);
    Ok(())
}

struct Entries;

fn heading_of(ed: &Editor, buf: BufferId, item: ItemKey) -> Option<GroupKey> {
    let payload = ed.buffers.get(buf)?.items.get(item)?.payload.as_ref()?;
    Some(payload.downcast_ref::<Heading>()?.key)
}

impl ListBehavior for Entries {
    fn visit(
        &self,
        core: AsyncCx,
        buf: BufferId,
        item: ItemKey,
        how: Visit,
    ) -> LocalBoxFuture<'static, CmdResult> {
        Box::pin(async move {
            core.update(|cx| {
                let ed = cx.editor();
                ed.flush(buf);
                if let Some(group) = heading_of(ed, buf, item) {
                    return if how == Visit::Preview {
                        Ok(())
                    } else {
                        fold(cx, group)
                    };
                }
                let Some(Target::Buffer(b)) = ed
                    .buffers
                    .get(buf)
                    .and_then(|b| b.items.get(item))
                    .and_then(|i| i.target.as_ref())
                else {
                    return Err(CmdError::user("No live entry here"));
                };
                let target = *b;
                let frame = ed
                    .focused_frame()
                    .ok_or_else(|| CmdError::user("No focused frame"))?;
                if how == Visit::Preview {
                    live_rows::reject_saved(ed, target)?;
                    live::preview(ed, frame, target)
                } else {
                    live::visit(cx, frame, target)
                }
            })?
        })
    }

    fn click(
        &self,
        core: AsyncCx,
        buf: BufferId,
        item: ItemKey,
        button: ned_display::MouseButton,
        clicks: u8,
    ) -> LocalBoxFuture<'static, Result<bool, CmdError>> {
        Box::pin(async move {
            if button == ned_display::MouseButton::Left {
                return core.update(|cx| {
                    let Some(group) = heading_of(cx.editor(), buf, item) else {
                        return Ok(false);
                    };
                    if clicks == 1 {
                        fold(cx, group)?;
                    }
                    Ok(true)
                })?;
            }
            if button != ned_display::MouseButton::Right {
                return Ok(false);
            }
            let Some((view, entry)) = core
                .update(|cx| {
                    let ed = cx.editor();
                    ed.flush(buf);
                    let view = Section::Live.window(ed)?;
                    let row = ed.buffers.get(buf)?.items.get(item)?;
                    if row.flags.contains(ItemFlags::SKIP) {
                        return Some(None);
                    }
                    let entry = *row.payload.as_ref()?.downcast_ref::<Entry>()?;
                    Some(Some((view, entry)))
                })?
                .ok_or_else(|| CmdError::user("No live entry here"))?
            else {
                return Ok(true);
            };
            live_actions::menu(core, view, entry).await?;
            Ok(true)
        })
    }

    fn landing(&self, ed: &Editor, buf: BufferId, item: ItemKey) -> Option<ned_base::Pos> {
        let b = ed.buffers.get(buf)?;
        let start = b.items.range(item)?.start;
        let line = b.text().line_range(b.text().line_of(start));
        let text = b.text().slice(line).to_cow();
        let heading = heading_of(ed, buf, item).is_some();
        let cells = if heading {
            INDENT + side_style::LEAD
        } else {
            name_column(numbers(ed))
        };
        Some(start + byte_offset(&text, cells))
    }

    fn line_moves(&self) -> bool {
        true
    }
}

/// The entry the panel's selected row last previewed.
struct Previewed {
    panel: ViewId,
    entry: Entry,
    shown: (ViewId, BufferId),
}

fn hovered_entry(ed: &Editor) -> Option<(ViewId, Entry)> {
    let h = list::mouse::hovered(ed)?;
    let v = ed.views.get(h.view)?;
    if Some(v.buffer) != existing(ed) {
        return None;
    }
    let items = &ed.buffers.get(v.buffer)?.items;
    items
        .get(items.at(h.range.start)?)?
        .payload
        .as_ref()?
        .downcast_ref::<Entry>()
        .map(|entry| (h.view, *entry))
}

fn preview_at_point(cx: &mut Cx<'_>, _: &[Value]) -> Result<Value, CmdError> {
    let ed = cx.editor();
    let selected = ed
        .focused_frame()
        .zip(Section::Live.window(ed))
        .filter(|(frame, view)| {
            let frame = &ed.frames[*frame];
            frame.echo.prompts.is_empty() && frame.tab().is_some_and(|t| t.selected == *view)
        });
    let Some((frame, view)) = selected else {
        ed.ext.remove::<Previewed>();
        return Ok(Value::Nil);
    };
    let buffer = ed.views[view].buffer;
    ed.flush(buffer);
    let Some(entry) = at(ed, view).filter(|_| opt(ed, live_rows::FOLLOW, buffer, view)) else {
        ed.ext.remove::<Previewed>();
        return Ok(Value::Nil);
    };
    if ed
        .ext
        .get::<Previewed>()
        .is_none_or(|p| p.panel != view || p.entry != entry)
    {
        live::preview(ed, frame, entry.buffer)?;
        if let Some(main) = side::main_window(ed, view) {
            ed.ext.insert(Previewed {
                panel: view,
                entry,
                shown: (main, ed.views[main].buffer),
            });
        }
    }
    Ok(Value::Nil)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    live_actions::install(reg)?;
    let parent = mode::named(reg.editor(), "list")
        .ok_or_else(|| RegisterError::Invalid(Arc::from("the list mode is not defined")))?;
    let mode = reg.mode(ModeDef {
        id: ned_base::ModeId(0),
        name: Arc::from("live-panel"),
        kind: ModeKind::Major,
        parent: Some(parent),
        extra_parents: Default::default(),
        lighter: Some(Arc::from("Live")),
        keymap: ned_base::KeymapId(0),
        options: Vec::new(),
        detect: Default::default(),
        language: None,
        initial_state: None,
        setup: None,
        teardown: None,
        globalize: None,
        owner: reg.unit(),
        doc: Arc::from("Live terminals and agents in this editor instance."),
    })?;
    list::define_behavior(reg, mode, Rc::new(Entries));
    // Saved processes are special buffers. Neither manager sees one close or get replaced.
    for kind in [
        EventKind::BufferKilled,
        EventKind::Feature(Arc::from(ned_core::session::RESTORED_EVENT)),
    ] {
        crate::subscribe_global(reg, kind, BufferKinds::SPECIAL, |cx, args| {
            crate::list_buffer::changed(cx);
            live_rows::refresh(cx, args)
        });
    }
    for kind in [
        EventKind::Feature(Arc::from(STATE_CHANGED)),
        EventKind::BufferCreated,
        EventKind::BufferRenamed,
        EventKind::BufferModeChanged,
        EventKind::BufferKilled,
        EventKind::ViewBufferChanged,
        EventKind::LayoutChanged,
        EventKind::SpaceChanged,
        EventKind::Feature(Arc::from("terminal.cwd_changed")),
        EventKind::ViewSelectionChanged,
        EventKind::Idle,
        EventKind::FocusChanged,
    ] {
        let update = match kind {
            EventKind::LayoutChanged => layout_changed,
            EventKind::ViewBufferChanged => window_changed,
            EventKind::FocusChanged => focus_changed,
            EventKind::ViewSelectionChanged | EventKind::Idle => preview_at_point,
            _ => live_rows::refresh,
        };
        let update_type = kind.clone();
        let scope = if kind == EventKind::ViewSelectionChanged {
            Scope::ModeNamed("live-panel".into())
        } else {
            Scope::Global
        };
        subscribe_with(
            reg,
            Subscription {
                id: Default::default(),
                kind,
                priority: 0,
                scope,
                once: false,
                is_async: false,
                callback: Callback::Rust(Rc::new(update)),
                owner: reg.unit(),
            },
            SubOptions {
                kinds: Some(
                    if matches!(
                        update_type,
                        EventKind::BufferCreated | EventKind::BufferKilled | EventKind::BufferModeChanged
                    ) {
                        BufferKinds::TERMINAL
                    } else {
                        BufferKinds::all()
                    },
                ),
                ..SubOptions::default()
            },
        );
    }
    for name in [side::FONT_FAMILY.name, side::FONT_SCALE.name] {
        if let Some(id) = reg.editor().reg.options.id(name) {
            subscribe_with(
                reg,
                Subscription {
                    id: Default::default(),
                    kind: EventKind::OptionChanged(id),
                    priority: 0,
                    scope: Scope::Global,
                    once: false,
                    is_async: false,
                    callback: Callback::Rust(Rc::new(font_changed)),
                    owner: reg.unit(),
                },
                SubOptions::default(),
            );
        }
    }
    ned_core::session::restore::register_singleton(reg, KIND);
    recipe::define(
        reg,
        BufferRecipe {
            kind: Arc::from(KIND),
            priority: 0,
            claims: Rc::new(|_, b| b.ext.get::<Section>() == Some(&Section::Live)),
            save: Saver::Rust(Rc::new(|ed, b| {
                let mut data = serde_json::json!({});
                recipe::record_path(&mut data, "dir", &ed.buffers.get(b)?.dir);
                Some(data)
            })),
            restore: Rc::new(|core, _| {
                Box::pin(async move {
                    core.update(|cx| {
                        let buf = buffer(cx)?;
                        render(cx, buf)?;
                        Ok::<_, CmdError>(buf)
                    })
                    .map_err(|e| e.to_string())?
                    .map_err(|e| e.to_string())
                })
            }),
        },
    );
    reg.command(CommandDef::anywhere(
        "live.side",
        "Open the Live side panel in this tab with the focus on its entries, or close it, the focus going \
         back to your last editor window.",
        Handler::Sync(|cx, _, _| panel(cx, true)),
    ))?;
    reg.background("live.refresh", refresh_step);
    reg.command(CommandDef::at(
        StaticPlace::Modes(&["live-panel"]),
        "live.fold_group",
        "In the Live panel (`live.side`): fold or unfold the group of the row at point.",
        Handler::Sync(|cx, inv, _| fold_here(cx, inv.view)),
    ))?;
    reg.command(CommandDef::anywhere(
        "live.side_focus",
        "Focus the Live panel, opening it if needed, or return from Live to the last editor window.",
        Handler::Sync(|cx, _, _| panel(cx, false)),
    ))?;
    Ok(())
}
