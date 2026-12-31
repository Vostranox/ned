// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Track text prompts even in the echo area so child prompts can inherit their
//! layout. A nested prompt hides the parent's card until it closes.

use std::collections::HashMap;

use ned_base::{BufferId, FrameId, PromptId, SubId, ViewId};
use ned_core::{Cx, Editor};

use super::Layout;
use super::canvas::{Canvas, Room};
use super::picker::Picker;
use super::style::PreviewAt;
use crate::session::{self, PromptDecor};

#[derive(Default)]
struct TextCards {
    map: HashMap<PromptId, TextCard>,
    by_buffer: HashMap<BufferId, PromptId>,
}

struct TextCard {
    frame: FrameId,
    view: ViewId,
    buffer: BufferId,
    layout: Layout,
    /// The card; `None` in the echo area and while another prompt covers the prompt.
    picker: Option<Picker>,
    rows: Option<Canvas>,
    subscription: SubId,
}

fn cards(ed: &mut Editor) -> &mut TextCards {
    ed.ext.get_or_default::<TextCards>()
}

pub(crate) fn host(cx: &mut Cx<'_>, prompt: PromptId, card: bool) {
    let Some(p) = cx.editor().prompts.get(prompt).cloned() else {
        return;
    };
    let placed = session::place_prompt(cx, &p);
    let layout = if card {
        Layout::Float
    } else {
        session::in_echo_area(cx.editor(), p.view, placed)
    };
    let ed = cx.editor();
    let Some(frame) = ed
        .frames
        .iter()
        .find(|(_, f)| f.echo.prompts.contains(&prompt))
        .map(|(id, _)| id)
    else {
        return;
    };
    let subscription = session::subscribe(ed, p.buffer);
    let picker = card.then(|| Picker::open(cx, frame, p.view, None, true));
    let cards = cards(cx.editor());
    cards.by_buffer.insert(p.buffer, prompt);
    cards.map.insert(
        prompt,
        TextCard {
            frame,
            view: p.view,
            buffer: p.buffer,
            layout,
            picker,
            rows: None,
            subscription,
        },
    );
    show(cx, prompt);
}

pub(crate) fn layout(ed: &Editor, prompt: PromptId) -> Option<Layout> {
    Some(ed.ext.get::<TextCards>()?.map.get(&prompt)?.layout)
}

/// Wheel events can target either the card or the prompt line inside it.
pub(crate) fn card_in(ed: &Editor, view: ViewId) -> Option<PromptId> {
    let cards = ed.ext.get::<TextCards>()?;
    cards
        .map
        .iter()
        .find(|(_, card)| {
            let picker = card.picker.as_ref();
            picker.is_some_and(|p| card.view == view || p.list_view() == Some(view))
        })
        .map(|(prompt, _)| *prompt)
}

pub(crate) fn follow(cx: &mut Cx<'_>, buffer: BufferId) {
    let prompt = cx
        .editor()
        .ext
        .get::<TextCards>()
        .and_then(|cards| cards.by_buffer.get(&buffer).copied());
    if let Some(prompt) = prompt {
        show(cx, prompt);
    }
}

pub(crate) fn relayout(cx: &mut Cx<'_>) {
    let Some(cards) = cx.editor().ext.get::<TextCards>() else {
        return;
    };
    let laid: Vec<(PromptId, FrameId, Option<Room>)> = cards
        .map
        .iter()
        .filter_map(|(prompt, card)| Some((*prompt, card.frame, card.picker.as_ref()?.room())))
        .collect();
    for (prompt, frame, room) in laid {
        if Room::changed(room, cx, frame) {
            show(cx, prompt);
        }
    }
}

pub(crate) fn close(cx: &mut Cx<'_>, prompt: PromptId) {
    let cards = cards(cx.editor());
    let Some(card) = cards.map.remove(&prompt) else {
        return;
    };
    cards.by_buffer.remove(&card.buffer);
    cx.editor().reg.subscriptions.remove(card.subscription);
    if let Some(picker) = card.picker {
        picker.close(cx);
    }
}

pub(crate) fn suspend(cx: &mut Cx<'_>, prompt: PromptId) {
    let picker = cards(cx.editor())
        .map
        .get_mut(&prompt)
        .and_then(|card| card.picker.take());
    if let Some(picker) = picker {
        picker.close(cx);
    }
}

pub(crate) fn resume(cx: &mut Cx<'_>, prompt: PromptId) {
    let Some((frame, view)) = cards(cx.editor())
        .map
        .get(&prompt)
        .filter(|card| card.layout == Layout::Float && card.picker.is_none())
        .map(|card| (card.frame, card.view))
    else {
        return;
    };
    let picker = Picker::open(cx, frame, view, None, true);
    if let Some(card) = cards(cx.editor()).map.get_mut(&prompt) {
        card.picker = Some(picker);
    }
    if !crate::pickers::lines::resume(cx, prompt) {
        show(cx, prompt);
    }
}

/// Changing the preview position reopens the card. Returns columns, rows and
/// the optional preview pane.
pub(crate) fn rows_room(
    cx: &mut Cx<'_>,
    prompt: PromptId,
    place: PreviewAt,
) -> Option<(usize, usize, Option<ViewId>)> {
    let card = cards(cx.editor()).map.get_mut(&prompt)?;
    let (frame, view) = (card.frame, card.view);
    let mut picker = card.picker.take()?;
    if picker.preview_place() != place {
        picker.close(cx);
        let previews = (place != PreviewAt::Off).then_some(place);
        picker = Picker::open(cx, frame, view, previews, true);
    }
    let room = picker.rows_room(cx);
    let pane = picker.preview_view();
    cards(cx.editor()).map.get_mut(&prompt)?.picker = Some(picker);
    room.map(|(width, page)| (width, page, pane))
}

/// Keep caller-supplied rows across input changes until explicitly cleared.
pub(crate) fn show_rows(cx: &mut Cx<'_>, prompt: PromptId, rows: Option<Canvas>) {
    let Some(card) = cards(cx.editor()).map.get_mut(&prompt) else {
        return;
    };
    card.rows = rows;
    show(cx, prompt);
}

fn show(cx: &mut Cx<'_>, prompt: PromptId) {
    let Some(mut card) = cards(cx.editor()).map.remove(&prompt) else {
        return;
    };
    let fill = match &mut card.picker {
        Some(picker) => {
            match &card.rows {
                Some(rows) => picker.render_rows(cx, rows),
                None => picker.render_text(cx),
            }
            Some(picker.prompt_fill(cx.editor()))
        }
        // A nested prompt has hidden this card. Skip decoration until it resumes.
        None if card.layout == Layout::Float => None,
        None => Some(None),
    };
    if let Some(fill) = fill {
        let decor = PromptDecor {
            fill,
            ..PromptDecor::default()
        };
        session::decorate_prompt(cx.editor(), card.buffer, &decor);
    }
    cards(cx.editor()).map.insert(prompt, card);
}
