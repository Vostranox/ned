// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Completion presenters render only visible rows. Inline candidates use virtual
//! text in the prompt buffer. Lists and pickers own their float buffers.

pub(crate) mod canvas;
pub mod chips;
pub mod ghost;
pub mod inline;
pub mod list;
pub mod picker;
pub mod popup;
pub(crate) mod render;
pub mod style;
pub(crate) mod text_card;
mod wheel;

use ned_base::{BufferId, FaceId, FrameId, ViewId};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{Cx, Editor};

use self::render::Rows;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Layout {
    #[default]
    Inline,
    List,
    /// The square picker follows the command's `float` layout when set.
    Picker,
    /// Card with the prompt line inside.
    Float,
}

pub(crate) struct Model<'a> {
    /// Whether the prompt's progress message takes priority over space for inline candidates.
    pub(crate) keep_label: bool,
    pub(crate) rows: Rows<'a>,
    pub(crate) footer: Vec<std::sync::Arc<str>>,
    /// The current row; `None` when the input itself is selected.
    pub(crate) selected: Option<usize>,
    pub(crate) first: usize,
    pub(crate) count: &'a str,
    /// The count's face indicates a slow or failed asynchronous search.
    pub(crate) count_face: Option<FaceId>,
    pub(crate) label: &'a str,
    pub(crate) input: &'a str,
    /// The part of a file prompt's input superseded by a later root.
    pub(crate) shadow: Option<std::ops::Range<usize>>,
    pub(crate) narrowed: Option<&'a str>,
    pub(crate) annotate: bool,
    /// Whether grouped rows show their text without the group prefix their title shows (locations).
    pub(crate) strip_groups: bool,
    /// Show group titles as paths, file name first.
    pub(crate) group_paths: bool,
    pub(crate) category: &'a crate::source::Category,
    pub(crate) icons: bool,
    /// Keep the card's height until the search settles to avoid a one-frame shrink.
    pub(crate) settled: bool,
}

pub(crate) enum Presenter {
    Inline(inline::Inline),
    List(list::List),
    Picker(picker::Picker),
}

impl Presenter {
    pub(crate) fn open(
        cx: &mut Cx<'_>,
        layout: Layout,
        frame: FrameId,
        prompt: ViewId,
        previews: Option<style::PreviewAt>,
    ) -> Presenter {
        match layout {
            Layout::Inline => Presenter::Inline(inline::Inline::open(cx, frame, prompt)),
            Layout::List => Presenter::List(list::List::open(frame, prompt)),
            Layout::Picker => Presenter::Picker(picker::Picker::open(cx, frame, prompt, previews, false)),
            Layout::Float => Presenter::Picker(picker::Picker::open(cx, frame, prompt, previews, true)),
        }
    }

    pub(crate) fn layout(&self) -> Layout {
        match self {
            Presenter::Inline(_) => Layout::Inline,
            Presenter::List(_) => Layout::List,
            Presenter::Picker(p) if p.counts() => Layout::Picker,
            Presenter::Picker(_) => Layout::Float,
        }
    }

    pub(crate) fn name(&self) -> &'static str {
        match self.layout() {
            Layout::Inline => "inline",
            Layout::List => "list",
            Layout::Picker => "picker",
            Layout::Float => "float",
        }
    }

    /// The page height and, for a floating card, the layout to draw after scrolling.
    pub(crate) fn measure(
        &self,
        cx: &mut Cx<'_>,
        narrowed: Option<&str>,
    ) -> (usize, Option<picker::CardLayout>) {
        match self {
            Presenter::Inline(_) => (crate::session::max_rows(cx.editor()), None),
            Presenter::List(v) => (v.height(cx), None),
            Presenter::Picker(p) => p.measure(cx, narrowed),
        }
    }

    pub(crate) fn groups(&self) -> bool {
        !matches!(self, Presenter::Inline(_))
    }

    /// The wheel also moves list selections when the pointer is over the prompt.
    pub(crate) fn lists(&self) -> bool {
        !matches!(self, Presenter::Inline(_))
    }

    pub(crate) fn lists_in(&self, view: ViewId) -> bool {
        match self {
            Presenter::Inline(_) => false,
            Presenter::List(v) => v.view() == Some(view),
            Presenter::Picker(p) => p.list_view() == Some(view),
        }
    }

    /// Whether the presenter draws the count itself.
    pub(crate) fn counts(&self) -> bool {
        matches!(self, Presenter::Picker(p) if p.counts())
    }

    pub(crate) fn prompt_fill(&self, ed: &Editor) -> Option<FaceId> {
        match self {
            Presenter::Picker(p) => p.prompt_fill(ed),
            Presenter::Inline(_) | Presenter::List(_) => None,
        }
    }

    pub(crate) fn resized(&self, cx: &mut Cx<'_>) -> bool {
        match self {
            Presenter::Inline(f) => f.resized(cx),
            Presenter::List(v) => v.resized(cx),
            Presenter::Picker(p) => p.resized(cx),
        }
    }

    pub(crate) fn render(&mut self, cx: &mut Cx<'_>, model: &Model<'_>, card: Option<picker::CardLayout>) {
        match self {
            Presenter::Inline(f) => {
                let page = crate::session::max_rows(cx.editor());
                f.render(cx, model, page);
            }
            Presenter::List(v) => v.render(cx, model),
            Presenter::Picker(p) => p.render(cx, model, card),
        }
    }

    /// The picker's preview pane and the empty buffer it shows between previews, when it has one.
    pub(crate) fn preview_pane(&self) -> Option<(ViewId, BufferId)> {
        match self {
            Presenter::Picker(p) => p.preview_view().map(|view| (view, p.blank())),
            Presenter::Inline(_) | Presenter::List(_) => None,
        }
    }

    pub(crate) fn close(self, cx: &mut Cx<'_>) {
        match self {
            Presenter::Inline(f) => f.close(cx),
            Presenter::List(v) => v.close(cx.editor()),
            Presenter::Picker(p) => p.close(cx),
        }
    }
}

/// `lines(from, to)` must include group titles in `from..to`.
pub(crate) fn scroll(
    first: usize,
    selected: Option<usize>,
    len: usize,
    height: usize,
    lines: impl Fn(usize, usize) -> usize,
) -> usize {
    const MARGIN: usize = 2;
    let Some(selected) = selected else {
        return first.min(len.saturating_sub(1));
    };
    let margin = MARGIN.min(height.saturating_sub(1) / 2);
    let last = (selected + margin + 1).min(len);
    // Every row takes at least one line. Bound even a jump to the end to one page of `lines` calls.
    let mut first = first
        .min(selected.saturating_sub(margin))
        .max(last.saturating_sub(height).min(selected));
    while first < selected && lines(first, last) > height {
        first += 1;
    }
    first
}

/// Run before redisplay so a resize or font change never paints the old column widths.
fn relayout(cx: &mut Cx<'_>) {
    crate::session::relayout(cx);
    // Lay out isearch first because its rows determine the card's size.
    crate::pickers::lines::relayout(cx);
    text_card::relayout(cx);
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    render::install_faces(reg);
    reg.background("complete.relayout", relayout);
    wheel::install(reg);
    style::install(reg)
}
