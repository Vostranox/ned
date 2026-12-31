// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ned_base::{AnchorId, BufferId, Pos, Version, ViewId};
use ned_layout::view::ViewLayout;
use ned_layout::{Doc, LayoutParams, RecenterAt, StoreDecor, Top};
use ned_text::{Assoc, RegionState, SelectionSet};

use super::history::{HistoryEntry, WindowHistory};
use crate::editor::Editor;
use crate::face::realize::FaceRemap;
use crate::list::align::{self, Aligned};
use crate::option::OptType;
use crate::option::scope::OptionCell;
use crate::registry::{RegisterError, Registrar};

pub use ned_layout::ScrollPolicy;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ViewRole {
    #[default]
    Window,
    /// The view in the bottom or top side slot.
    Popup {
        /// Requests that `window.other` skip this slot unless it already has focus.
        no_other_window: bool,
    },
    /// A float at this z order.
    Float(u16),
    Prompt,
    /// Applies changes even to hidden buffers without overwriting the next window's saved selections.
    Preview,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Dedication {
    #[default]
    None,
    /// Display rules avoid it; explicit switches still work.
    Weak,
    /// It always shows its buffer.
    Strong,
}

/// Lines in the last published snapshot, which may lag behind the buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct VisibleRange {
    pub first_line: u32,
    pub last_line: u32,
    pub version: Version,
    /// Width changes must notify providers that lay out rows to fit the window.
    pub text_cols: u32,
}

#[derive(Debug)]
pub struct View {
    pub id: ViewId,
    pub buffer: BufferId,
    /// A shared panel can be open on different hosts in two windows.
    pub(crate) inherited_dir: Option<PathBuf>,
    pub(crate) refused_file: Option<Arc<Path>>,
    pub sels: SelectionSet,
    /// An output producer's follow decision for these selections (generation and version).
    output_follow: Option<(u64, u64, bool)>,
    /// A newly added secondary cursor to follow until the selections change.
    reveal_selection: Option<(u64, u64, Pos)>,
    /// A placeholder selected by the editor, until the user changes the selections.
    placeholder: Option<(u64, u64)>,
    /// An edit's retained selection. Its version survives identical writes and changes on removal.
    kept: Option<crate::kill::Cursors>,
    pub layout: ViewLayout,
    /// Where heads go when text is inserted at them: `After` follows output (compilations).
    pub head_gravity: Assoc,
    pub scroll: ScrollPolicy,
    pub(super) wheel_remainder: f32,
    /// Reveal the end before point so Messages shows the entries preceding the newest one.
    pub(crate) reveal_end: Option<BufferId>,
    /// Narrowing, per view.
    pub clip: Option<(AnchorId, AnchorId)>,
    pub history: WindowHistory,
    /// Source window and listing for this visit to a temporary buffer.
    pub quit_to: Option<(ViewId, super::history::SavedPlace)>,
    pub role: ViewRole,
    pub dedicated: Dedication,
    pub opts: OptionCell,
    pub face_remap: FaceRemap,
    pub visible: Option<VisibleRange>,
    /// The bytes the last snapshot's rows showed, in order, at the version [`View::visible`] names.
    pub shown: Vec<Range<Pos>>,
    /// The displayed section document and selections while a provider replaces the live sections.
    pub(crate) shown_section: Option<crate::redisplay::SectionTarget>,
    /// Editor selection counter, zero if never selected.
    pub used: u64,
    /// `window.other` checks both skip flags unless the view already has focus.
    pub no_other_window: bool,
    /// Record untracked switches from the position saved at the last batch or history walk.
    pub(crate) seen: Option<HistoryEntry>,
    /// Quitting while this buffer is still shown deletes the window unless it's the last main window.
    pub made_for: Option<BufferId>,
    /// Overrides the buffer's line numbering, as during `goto.line`.
    pub numbers: Option<ned_layout::LineNumbers>,
    pub(crate) rows: super::rows::OnRows,
}

/// This state follows the buffer when a layout change moves it to another window.
pub(super) struct ViewPosition {
    inherited_dir: Option<PathBuf>,
    selections: SelectionSet,
    output_follow: Option<bool>,
    top: Top,
    hscroll: u32,
    scroll: ScrollPolicy,
    gravity: Assoc,
    reveal_end: Option<BufferId>,
}

impl ViewPosition {
    pub(super) fn capture(ed: &mut Editor, view: ViewId) -> Option<Self> {
        super::flushed_buffer_of(ed, view).ok()?;
        let v = ed.views.get(view)?;
        Some(Self {
            inherited_dir: v.inherited_dir.clone(),
            selections: v.sels.clone(),
            output_follow: v.output_following(),
            top: v.layout.top(),
            hscroll: v.layout.hscroll(),
            scroll: v.scroll,
            gravity: v.head_gravity,
            reveal_end: v.reveal_end,
        })
    }

    pub(super) fn restore(self, v: &mut View) {
        v.inherited_dir = self.inherited_dir;
        v.sels = self.selections;
        v.set_output_following(self.output_follow);
        v.layout.set_top(self.top);
        v.layout.set_hscroll(self.hscroll);
        v.scroll = self.scroll;
        v.head_gravity = self.gravity;
        v.reveal_end = self.reveal_end;
    }
}

impl View {
    pub fn directory<'a>(&'a self, buffer: &'a crate::Buffer) -> &'a Path {
        self.inherited_dir
            .as_deref()
            .filter(|_| self.buffer == buffer.id)
            .unwrap_or(&buffer.dir)
    }

    pub fn new(id: ViewId, buffer: BufferId, role: ViewRole, head: Pos, params: LayoutParams) -> Self {
        Self {
            id,
            buffer,
            inherited_dir: None,
            refused_file: None,
            sels: SelectionSet::new(head),
            output_follow: None,
            reveal_selection: None,
            placeholder: None,
            kept: None,
            layout: ViewLayout::new(params),
            head_gravity: Assoc::Before,
            scroll: ScrollPolicy::default(),
            wheel_remainder: 0.0,
            reveal_end: None,
            clip: None,
            history: WindowHistory::default(),
            quit_to: None,
            role,
            dedicated: Dedication::default(),
            opts: OptionCell::default(),
            face_remap: FaceRemap::default(),
            visible: None,
            shown: Vec::new(),
            shown_section: None,
            used: 0,
            no_other_window: false,
            seen: None,
            made_for: None,
            numbers: None,
            rows: super::rows::OnRows::default(),
        }
    }

    /// A plain motion ends the selection. Mapping an edit such as a late import preserves it.
    pub fn select_placeholder(&mut self) {
        self.sels.set_region(RegionState::Temporary);
        self.placeholder = Some((self.sels.generation(), self.sels.writes()));
    }

    pub fn keep_selection(&mut self) {
        self.kept = Some(crate::kill::Cursors::of(self));
    }

    pub fn kept_selection(&self) -> bool {
        self.kept == Some(crate::kill::Cursors::of(self))
    }

    pub fn placeholder_selected(&self) -> bool {
        self.sels.region == RegionState::Temporary
            && !self.sels.rect
            && self.placeholder == Some((self.sels.generation(), self.sels.writes()))
    }

    /// Shows the new selection without changing which cursor survives dismissal.
    pub fn reveal_selection(&mut self, head: Pos) {
        self.reveal_selection = Some((self.sels.generation(), self.sels.version(), head));
    }

    pub(super) fn clear_reveal_selection(&mut self) {
        self.reveal_selection = None;
    }

    pub(crate) fn scroll_head(&self) -> Pos {
        if let Some((generation, version, head)) = self.reveal_selection
            && generation == self.sels.generation()
            && version == self.sels.version()
        {
            return head;
        }
        self.sels.primary().head
    }

    /// Moving or replacing the selections leaves the producer to decide again.
    pub fn output_following(&self) -> Option<bool> {
        let (generation, version, follow) = self.output_follow?;
        (generation == self.sels.generation() && version == self.sels.version()).then_some(follow)
    }

    pub fn set_output_following(&mut self, follow: Option<bool>) {
        self.output_follow = follow.map(|f| (self.sels.generation(), self.sels.version(), f));
    }

    pub fn skipped_by_other(&self) -> bool {
        self.no_other_window
            || matches!(
                self.role,
                ViewRole::Popup {
                    no_other_window: true
                }
            )
    }
}

/// An empty EOF row can lie megabytes beyond the last visible byte of a truncated line.
pub(crate) fn shown_range(parts: &[Range<Pos>]) -> Option<Range<Pos>> {
    let mut text = parts.iter().filter(|r| !r.is_empty());
    let first = text.next()?;
    Some(first.start..text.next_back().unwrap_or(first).end)
}

/// Flushes pending edits. Layout queries can lay out new rows, so call only inside `update`.
/// Row counts include the window's folds, hidden lines and alignment.
pub fn with_layout<R>(
    ed: &mut Editor,
    view: ViewId,
    f: impl FnOnce(&mut ViewLayout, &Doc<'_>) -> R,
) -> Option<R> {
    let buffer = ed.views.get(view)?.buffer;
    ed.flush(buffer);
    let rows = align::view_look(ed, buffer, view);
    let Editor { views, buffers, .. } = ed;
    let (v, b) = (views.get_mut(view)?, buffers.get(buffer)?);
    let decor = Aligned::new(StoreDecor::doc(b.decor(), Some(view)), b, rows.as_ref());
    let doc = Doc::new(buffer, b.text(), b.version()).decorations(&decor);
    Some(f(&mut v.layout, &doc))
}

/// Text-area cells after scrolling, excluding the gutter. Off-screen positions return `None`.
pub fn xy_of(ed: &mut Editor, view: ViewId, pos: Pos) -> Option<(u32, u32)> {
    with_layout(ed, view, |layout, doc| {
        let (row, x) = layout.locate(doc, pos);
        let rows = layout.rows();
        let below = layout.rows_between(doc, layout.top(), row, rows)?;
        let y = u32::try_from(below).ok().filter(|y| *y < rows.max(1))?;
        let x = x
            .checked_sub(layout.hscroll())
            .filter(|x| *x < layout.text_cols().max(1))?;
        Some((x, y))
    })
    .flatten()
}

/// Uses the same text-area coordinates as [`xy_of`].
pub fn pos_at(ed: &mut Editor, view: ViewId, x: u32, y: u32) -> Option<Pos> {
    with_layout(ed, view, |layout, doc| {
        let (at, _) = layout.move_top(doc, layout.top(), i64::from(y));
        layout.pos_at(doc, at.block, at.row, x.saturating_add(layout.hscroll()))
    })
}

pub fn visual_line(ed: &mut Editor, view: ViewId, pos: Pos) -> Option<(Pos, Pos)> {
    with_layout(ed, view, |layout, doc| layout.visual_bounds(doc, pos))
}

/// Returns the new position and actual rows moved. Truncated and horizontally scrolled views count lines.
pub fn move_visual(ed: &mut Editor, view: ViewId, pos: Pos, n: i32) -> Option<(Pos, i32)> {
    with_layout(ed, view, |layout, doc| {
        let moved = layout.move_visual(doc, pos, None, n);
        (moved.pos, moved.moved)
    })
}

pub fn window_end(ed: &mut Editor, view: ViewId) -> Option<Pos> {
    with_layout(ed, view, |layout, doc| layout.window_end(doc))
}

/// Reads the last snapshot, one line per screen row.
pub fn screen_text(ed: &mut Editor, view: ViewId) -> Option<String> {
    let frame = crate::files::marks::spinner_frame(ed);
    if frame == 0 {
        return Some(ed.views.get(view)?.layout.screen_text());
    }
    let styles = crate::face::table(ed);
    Some(ed.views.get(view)?.layout.screen_with_spinner(&styles, frame))
}

/// Keep the virtual rows above `line` with its first text row if they all fit.
pub fn reveal_above(ed: &mut Editor, view: ViewId, line: u32, rows: u32) -> Option<()> {
    with_layout(ed, view, |layout, doc| {
        let height = layout.rows();
        if rows >= height {
            return;
        }
        let start = Top::at(line);
        let shown = layout
            .rows_between(doc, layout.top(), start, height)
            .is_some_and(|n| n >= 0 && n + i64::from(rows) < i64::from(height));
        if !shown {
            layout.set_top(start);
        }
    })
}

pub fn recenter(ed: &mut Editor, view: ViewId) -> Option<()> {
    super::flushed_buffer_of(ed, view).ok()?;
    if crate::term::CopyMotion::Recenter(RecenterAt::Middle)
        .apply(ed, view)
        .is_some()
    {
        return Some(());
    }
    let head = ed.views[view].sels.primary().head;
    with_layout(ed, view, |layout, doc| {
        layout.recenter(doc, head, RecenterAt::Middle, 0)
    })
}

crate::declare_options! {
    /// Whether long lines are truncated (wrap `none`: a line runs on past the window's edge) instead of
    /// wrapped into rows: the *truncate* line mode (`view::wrap`).
    pub TRUNCATE_LINES: bool = "ui.truncate_lines", default false, scopes GLOBAL | MODE | BUFFER;
    /// Whether long lines wrap at word boundaries (wrap `word`); without truncation this is the *visual-line*
    /// line mode, whose row keys `view.visual_line` gives.
    pub WORD_WRAP: bool = "ui.word_wrap", default false, scopes GLOBAL | MODE | BUFFER;
    /// How windows number their lines: `relative` (the current line with its own number), `absolute` or
    /// `off`. Buffers that never show numbers (lists,
    /// prompts, directories) stay without them.
    pub LINE_NUMBERS: Arc<str> = "ui.line_numbers", default Arc::from(RELATIVE_NUMBERS),
        scopes GLOBAL | MODE | PROJECT | BUFFER, type line_number_values();
    /// Whether code shows indent guides: a thin line at each indentation level of a programming mode's
    /// buffer (`indent-guide`), the innermost one of the block holding the cursor brighter
    /// (`indent-guide-active`), one every `indent.width` columns. Off by default. Applies live.
    pub INDENT_GUIDES: bool = "ui.indent_guides", default false, scopes GLOBAL | MODE | PROJECT | BUFFER,
        flags PERSIST, example true;
}

pub const RELATIVE_NUMBERS: &str = "relative";

pub const ABSOLUTE_NUMBERS: &str = "absolute";

pub const NO_NUMBERS: &str = "off";

fn line_number_values() -> OptType {
    OptType::Enum(Arc::from(
        [RELATIVE_NUMBERS, ABSOLUTE_NUMBERS, NO_NUMBERS].map(Arc::from),
    ))
}

/// Register before modes so the built-in `text` mode can set these options.
pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)
}
