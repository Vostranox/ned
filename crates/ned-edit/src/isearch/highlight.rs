// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The viewport decorator reads highlights set by isearch and query-replace.

use super::*;

pub(crate) struct MatchHighlight {
    pub view: ViewId,
    pub searcher: Option<Searcher>,
    pub current: Option<Range<Pos>>,
    pub current_face: FaceId,
    pub lazy_face: FaceId,
    pub version: Version,
    pub epoch: u64,
    pub bound: Option<Range<Pos>>,
}

/// Changes here must also bump the buffer's `MatchHighlight` epoch.
pub(super) struct OtherMatches {
    pub(super) view: ViewId,
    pub(super) matches: Vec<Range<Pos>>,
    pub(super) version: Version,
}

pub(crate) fn set_highlight(ed: &mut Editor, buffer: BufferId, hl: Option<MatchHighlight>) {
    let Some(b) = ed.buffers.get_mut(buffer) else {
        return;
    };
    match hl {
        Some(hl) => {
            b.ext.insert(hl);
        }
        None => {
            b.ext.remove::<MatchHighlight>();
        }
    }
}

#[derive(Default)]
struct HighlightEpochs(u64);

/// Zero means no highlight. Replacing a highlight needs a fresh epoch.
pub(crate) fn highlight_epoch(ed: &mut Editor) -> u64 {
    let epochs = ed.ext.get_or_default::<HighlightEpochs>();
    epochs.0 += 1;
    epochs.0
}

pub(crate) fn highlight_faces(ed: &Editor, current: &str) -> Option<(FaceId, FaceId)> {
    Some((ed.reg.faces.id(current)?, ed.reg.faces.id(LAZY_FACE)?))
}

/// Search only visible bytes so a long minified line cannot stall redisplay.
pub(super) struct LazyHighlight;

impl ViewportDecorator for LazyHighlight {
    fn decorate(&mut self, v: &ViewCtx<'_>, r: Range<Pos>, out: &mut HighlightSink) {
        let Some(hl) = v
            .buffer_ext
            .get::<MatchHighlight>()
            .filter(|hl| hl.view == v.view)
        else {
            return;
        };
        let current = hl
            .current
            .clone()
            .filter(|m| !m.is_empty() && hl.version == v.version);
        if let Some(searcher) = &hl.searcher {
            for part in v.shown {
                let part = match &hl.bound {
                    Some(b) if part.start.max(b.start) <= part.end.min(b.end) => {
                        part.start.max(b.start)..part.end.min(b.end)
                    }
                    Some(_) => continue,
                    None => part.clone(),
                };
                // The search reports engine errors. The decorator keeps any highlights found so far.
                let _ = searcher.for_each_within(v.text, part, |m| {
                    if !m.is_empty() && current.as_ref() != Some(&m) {
                        out.push(m, hl.lazy_face, LAZY_PRIORITY);
                    }
                });
            }
        }
        if let Some(current) = current {
            out.push(current, hl.current_face, CURRENT_PRIORITY);
        }
        let others = v
            .buffer_ext
            .get::<OtherMatches>()
            .filter(|o| o.view == v.view && o.version == v.version);
        for m in others.iter().flat_map(|o| &o.matches) {
            if !m.is_empty() && m.end >= r.start && m.start <= r.end {
                out.push(m.clone(), hl.current_face, CURRENT_PRIORITY);
            }
        }
    }

    fn epoch(&self, v: &ViewCtx<'_>) -> u64 {
        v.buffer_ext
            .get::<MatchHighlight>()
            .filter(|hl| hl.view == v.view)
            .map_or(0, |hl| hl.epoch)
    }
}
