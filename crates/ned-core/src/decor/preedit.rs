// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Show IME preedit as inline text at the primary cursor. Clear it in the same frame that
//! shows the commit. The UI draws terminal compositions separately.

use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::sync::Arc;

use ned_base::{FaceId, FrameId, Pos, ViewId};
use ned_display::UnderlineKind;
use ned_layout::DecorSource;
use ned_text::{CursorRel, DecorKind, DecorScope, Decoration, Gravity, Side, StyledText};
use rustc_hash::FxHasher;

use crate::command::dispatch::PreeditSink;
use crate::cx::Cx;
use crate::editor::Editor;
use crate::face::spec::{FaceSpec, Underline};
use crate::keymap::transient::{self, TransientId};
use crate::registry::{RegisterError, Registrar};

pub const PREEDIT_FACE: &str = "ime-preedit";

/// Double underline distinguishes the IME's target clause.
pub const SEGMENT_FACE: &str = "ime-preedit-segment";

#[derive(Clone, Debug, Default)]
pub(crate) struct Compositions {
    epoch: u64,
    shown: Option<Composition>,
}

#[derive(Clone, Debug)]
struct Composition {
    view: ViewId,
    owner: Option<TransientId>,
    text: Arc<str>,
    /// The cursor's byte offset in `text`.
    cursor: u16,
    segment: Option<Range<u16>>,
    /// Part of the view signature.
    epoch: u64,
}

impl Compositions {
    pub(crate) fn active(ed: &Editor) -> bool {
        ed.ext.get::<Self>().is_some_and(|state| state.shown.is_some())
    }

    /// A transient's preedit and commit belong to the same interaction, even across focus changes.
    pub(crate) fn accepts_commit(ed: &Editor, view: ViewId) -> bool {
        let shown = ed.ext.get::<Self>().and_then(|state| state.shown.as_ref());
        shown
            .and_then(|c| c.owner)
            .is_none_or(|owner| ed.views.get(view).and_then(|v| transient::ime_owner(ed, v)) == Some(owner))
    }

    /// Drop a hiding frame's preedit without clearing another window's composition.
    pub(crate) fn clear_frame(ed: &mut Editor, frame: FrameId) {
        let shown = ed.ext.get::<Self>().and_then(|state| state.shown.as_ref());
        if shown.is_some_and(|c| ed.frame_showing(c.view) == Some(frame)) {
            ed.ext.get_or_default::<Self>().shown = None;
        }
    }

    pub(crate) fn of(ed: &Editor, view: ViewId, head: Pos) -> Option<(Decoration, u64)> {
        let shown = ed.ext.get::<Compositions>()?.shown.as_ref()?;
        if shown.view != view || crate::prompt::buffer::is_masked(ed, view) || !Self::accepts_commit(ed, view)
        {
            return None;
        }
        let faces = (ed.reg.faces.id(PREEDIT_FACE), ed.reg.faces.id(SEGMENT_FACE));
        Some((decoration(shown, head, faces), shown.epoch))
    }
}

fn decoration(shown: &Composition, head: Pos, faces: (Option<FaceId>, Option<FaceId>)) -> Decoration {
    Decoration {
        range: head..head,
        kind: DecorKind::Inline {
            text: styled(shown, faces),
            side: Side::Before,
            cursor: CursorRel::Inside(shown.cursor),
        },
        priority: i32::MAX,
        scope: DecorScope::View(shown.view),
        gravity: (Gravity::Left, Gravity::Left),
        evaporate: false,
        data: None,
    }
}

fn styled(shown: &Composition, (face, segment_face): (Option<FaceId>, Option<FaceId>)) -> StyledText {
    let (Some(face), Some(segment), Some(segment_face)) = (face, &shown.segment, segment_face) else {
        return StyledText::plain(&shown.text, face);
    };
    let (start, end) = (u32::from(segment.start), u32::from(segment.end));
    let len = u32::try_from(shown.text.len()).unwrap_or(u32::MAX);
    let faces = [(0..start, face), (start..end, segment_face), (end..len, face)]
        .into_iter()
        .filter(|(range, _)| !range.is_empty())
        .collect();
    StyledText {
        text: Arc::clone(&shown.text),
        faces,
    }
}

#[derive(Debug, Default)]
pub(crate) struct InlinePreedit;

impl PreeditSink for InlinePreedit {
    fn preedit(&self, cx: &mut Cx<'_>, text: &str, cursor: Option<(u32, u32)>) {
        let ed = cx.editor();
        let view = ed.focused_frame().and_then(|f| ed.focused_view(f));
        let next = match view {
            Some(view) if !text.is_empty() && !crate::prompt::buffer::is_masked(ed, view) => {
                let owner = ed.views.get(view).and_then(|v| transient::ime_owner(ed, v));
                let state = ed.ext.get_or_default::<Compositions>();
                let owner = state.shown.as_ref().map_or(owner, |c| c.owner);
                state.epoch = state.epoch.wrapping_add(1);
                let epoch = state.epoch;
                // The IME's cursor; a range is the segment it converts (fcitx5's highlight).
                let end = boundary_at(text, text.len());
                let (start, end) = cursor.map_or((end, end), |(start, end)| {
                    let at = |b: u32| boundary_at(text, usize::try_from(b).unwrap_or(text.len()));
                    (at(start), at(end))
                });
                let byte = |at: usize| u16::try_from(at).unwrap_or(u16::MAX);
                Some(Composition {
                    view,
                    owner,
                    text: Arc::from(text),
                    cursor: byte(start),
                    segment: (start < end).then(|| byte(start)..byte(end)),
                    epoch,
                })
            }
            _ => None,
        };
        ed.ext.get_or_default::<Compositions>().shown = next;
    }
}

fn boundary_at(text: &str, at: usize) -> usize {
    let mut at = at.min(text.len()).min(usize::from(u16::MAX));
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

/// Preedit belongs in the Doc layer so it shifts the rest of the line during layout.
#[derive(Debug)]
pub(crate) struct WithPreedit<'a, S> {
    pub(crate) store: S,
    pub(crate) preedit: Option<&'a (Decoration, u64)>,
}

impl<S: DecorSource> DecorSource for WithPreedit<'_, S> {
    fn epoch(&self) -> u64 {
        match self.preedit {
            None => self.store.epoch(),
            Some((decoration, epoch)) => {
                let mut h = FxHasher::default();
                (self.store.epoch(), *epoch, decoration.range.start).hash(&mut h);
                h.finish()
            }
        }
    }

    fn each(&self, range: Range<Pos>, f: &mut dyn FnMut(Range<Pos>, &Decoration)) {
        self.each_with_id(range, &mut |range, _, decoration| f(range, decoration));
    }

    fn each_with_id(&self, range: Range<Pos>, f: &mut ned_layout::DecorVisit<'_>) {
        self.store.each_with_id(range.clone(), f);
        if let Some((decoration, _)) = self.preedit {
            let at = decoration.range.start;
            if range.start <= at && (at < range.end || range.is_empty()) {
                f(decoration.range.clone(), None, decoration);
            }
        }
    }

    fn is_empty(&self) -> bool {
        self.preedit.is_none() && self.store.is_empty()
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    if reg.editor().reg.faces.id(PREEDIT_FACE).is_none() {
        reg.face(
            PREEDIT_FACE,
            FaceSpec {
                underline: Some(Underline {
                    kind: UnderlineKind::Line,
                    color: None,
                }),
                ..FaceSpec::default()
            },
        );
    }
    if reg.editor().reg.faces.id(SEGMENT_FACE).is_none() {
        reg.face(
            SEGMENT_FACE,
            FaceSpec {
                underline: Some(Underline {
                    kind: UnderlineKind::Double,
                    color: None,
                }),
                ..FaceSpec::default()
            },
        );
    }
    reg.preedit_sink(std::rc::Rc::new(InlinePreedit));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_password_prompt_never_shows_the_composition() {
        use crate::prompt::Asker;
        use crate::prompt::buffer::{Kind, Opening, open, sync_secrets, watch_mask};

        let t = crate::server::tests::TestCore::new();
        t.update(|cx| {
            let asker = Asker::focused(cx.editor(), ned_base::CancelToken::never()).unwrap();
            let opening = Opening::new(Kind::Text, "Send input: ", "/".into());
            let (id, _replies) = open(cx, &asker, opening, None).unwrap();
            let view = cx.editor().prompts[id].view;
            InlinePreedit.preedit(cx, "かな", Some((0, 6)));
            assert!(Compositions::of(cx.editor(), view, 0).is_some());
            watch_mask(cx.editor(), id, |_| true);
            sync_secrets(cx);
            assert!(Compositions::of(cx.editor(), view, 0).is_none());
            InlinePreedit.preedit(cx, "かな", Some((0, 6)));
            assert!(Compositions::of(cx.editor(), view, 0).is_none());
        });
    }

    #[test]
    fn restarting_composition_changes_the_epoch_and_bounds_offsets() {
        let t = crate::server::tests::TestCore::new();
        t.update(|cx| {
            InlinePreedit.preedit(cx, "a", None);
            let shown = |ed: &Editor| ed.ext.get::<Compositions>().unwrap().shown.clone().unwrap();
            let old = shown(cx.editor());
            InlinePreedit.preedit(cx, "", None);
            let text = format!("{}字", "a".repeat(65534));
            InlinePreedit.preedit(cx, &text, Some((0, 65537)));
            let new = shown(cx.editor());
            assert_ne!(old.epoch, new.epoch);
            assert_eq!(new.segment, Some(0..65534));
            InlinePreedit.preedit(cx, &text, None);
            assert_eq!(shown(cx.editor()).cursor, 65534);
        });
    }
}
