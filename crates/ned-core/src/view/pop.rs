// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! A popped-out split remembers only the neighbours that inherited its space.

use ned_base::{BufferId, FrameId, ViewId};
use serde::{Deserialize, Serialize};

use super::display_rule::{self, DisplayParams, Fit};
use super::ops::{self, WindowError};
use super::side::{self, SidePlace};
use super::{Axis, Dedication, ViewRole, tab};
use crate::cx::Cx;
use crate::editor::Editor;

/// A return address uses live handles in the editor and frame, tab and window indices on disk.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PopOrigin<F, V, B = BufferId> {
    pub(crate) frame: Option<F>,
    anchors: Vec<V>,
    place: Place,
    #[serde(skip_serializing_if = "Option::is_none")]
    display: Option<SplitDisplay<B>>,
}

/// A display's window parameters belong to the buffer that left the split.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct SplitDisplay<B> {
    buffer: B,
    made_for: Option<B>,
    dedicated: Dedication,
    no_other_window: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
enum Place {
    Window,
    Split {
        axis: Axis,
        after: bool,
        share: f32,
    },
    Panel {
        place: SidePlace,
        #[serde(default)]
        slot_index: usize,
        skip: bool,
    },
    Slot {
        top: bool,
        height: Fit,
        skip: bool,
    },
}

impl<F, V: Copy, B> PopOrigin<F, V, B> {
    pub(crate) fn remap<G, W, C>(
        &self,
        frame: Option<G>,
        buffer: impl Fn(&B) -> Option<C>,
        window: impl Fn(V) -> Option<W>,
    ) -> PopOrigin<G, W, C> {
        // Any surviving main window identifies a panel's tab. A split needs its entire subtree.
        let mut anchors: Vec<_> = self.anchors.iter().copied().filter_map(window).collect();
        if matches!(self.place, Place::Split { .. }) && anchors.len() != self.anchors.len() {
            anchors.clear();
        }
        PopOrigin {
            frame,
            anchors,
            place: self.place.clone(),
            display: self.display.as_ref().and_then(|d| {
                Some(SplitDisplay {
                    buffer: buffer(&d.buffer)?,
                    made_for: d.made_for.as_ref().and_then(buffer),
                    dedicated: d.dedicated,
                    no_other_window: d.no_other_window,
                })
            }),
        }
    }
}

impl PopOrigin<FrameId, ViewId> {
    pub(crate) fn of(ed: &Editor, frame: FrameId, view: ViewId) -> Result<Self, WindowError> {
        let f = ed.frames.get(frame).ok_or(WindowError::NoWindow)?;
        let tab = f.tab().filter(|t| t.shows(view)).ok_or(WindowError::NoWindow)?;
        let sides = side::windows(ed, frame, f.current);
        let main = side::main_tree(&tab.root, sides);
        let mut display = None;
        let (anchors, place) = if let Some(top) = tab.slot_of(view) {
            let slot = tab.slot(top).ok_or(WindowError::NoWindow)?;
            (
                main.views(),
                Place::Slot {
                    top,
                    height: slot.fit.map_or(Fit::MaxRows(slot.rows), |s| s.fit),
                    skip: ed.views[view].skipped_by_other(),
                },
            )
        } else if let Some((at, panel)) = sides.iter().enumerate().find(|(_, s)| s.view == view) {
            let slot_index = sides[..at]
                .iter()
                .filter(|s| s.side == panel.side && s.slot == panel.slot)
                .count();
            (
                main.views(),
                Place::Panel {
                    place: SidePlace::from(panel),
                    slot_index,
                    skip: ed.views[view].no_other_window,
                },
            )
        } else if let Some((heirs, axis, after, share)) = main.split_position(view) {
            let v = &ed.views[view];
            display = Some(SplitDisplay {
                buffer: v.buffer,
                made_for: v.made_for,
                dedicated: v.dedicated,
                no_other_window: v.no_other_window,
            });
            (heirs, Place::Split { axis, after, share })
        } else {
            (vec![view], Place::Window)
        };
        Ok(Self {
            frame: Some(frame),
            anchors,
            place,
            display,
        })
    }

    /// A missing or occupied position leaves the last-worked window selected.
    pub(crate) fn reopen(&self, cx: &mut Cx<'_>, frame: FrameId, source: ViewId) -> Option<ViewId> {
        let ed = cx.editor();
        let (anchor, loc) = self.anchors.iter().find_map(|&anchor| {
            let loc = ops::locate(ed, anchor)?;
            (loc.frame == frame).then_some((anchor, loc))
        })?;
        let tab = ops::tab_at(ed, loc)?;
        let buffer = ed.views[source].buffer;
        match &self.place {
            Place::Window => Some(anchor),
            Place::Split { axis, after, share } => {
                let sides = side::windows(ed, frame, loc.tab);
                let mut main = side::main_tree(&tab.root, sides);
                if !main.split_around(&self.anchors, source, *axis, *after, *share) {
                    return None;
                }
                let metrics = super::frame::metrics_of(cx, frame);
                let ed = cx.editor();
                let f = &ed.frames[frame];
                let area = f.areas_of(f.tabs.get(loc.tab), &metrics).windows;
                let mut root = side::compose(main, side::windows(ed, frame, loc.tab), area.cols);
                if root.min_span(*axis) > area.span(*axis) {
                    return None;
                }
                let _ = tab::select_tab(ed, frame, loc.tab);
                tab::before_change(ed, frame);
                let new = ops::open_view(ed, buffer, ViewRole::Window);
                if let Some(display) = &self.display
                    && crate::session::restore::live(ed, display.buffer) == Some(buffer)
                {
                    let made_for = display
                        .made_for
                        .and_then(|id| crate::session::restore::live(ed, id));
                    let v = &mut ed.views[new];
                    v.made_for = made_for;
                    v.dedicated = display.dedicated;
                    v.no_other_window = display.no_other_window;
                }
                root.replace(source, new);
                ed.frames[frame].tabs[loc.tab].root = root;
                ops::layout_changed(ed, frame);
                Some(new)
            }
            Place::Panel {
                place,
                slot_index,
                skip,
            } => side::reopen(ed, frame, loc.tab, buffer, place, *slot_index, *skip),
            Place::Slot { top, height, skip } => {
                if tab.slot(*top).is_some() {
                    return None;
                }
                let _ = tab::select_tab(ed, frame, loc.tab);
                display_rule::show_slot(
                    cx,
                    frame,
                    buffer,
                    DisplayParams {
                        height: *height,
                        no_other_window: *skip,
                        ..DisplayParams::PLAIN
                    },
                    *top,
                )
            }
        }
    }
}
