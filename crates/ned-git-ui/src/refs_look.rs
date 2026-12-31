// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The refs buffer pads names in the text. Decorations align subjects without changing copied text.

use std::ops::Range;

use ned_base::{FaceId, Pos};
use ned_core::prompt::annotation::cells;
use ned_text::{CursorRel, DecorKind, Decoration, Side, StyledText};

use crate::log_look::{self, LookFaces};
use crate::refs::RefLine;
use crate::status::RefKind;
use crate::status_look;

/// Offsets are bytes within the line. `pad` is measured in display cells.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RowParts {
    pub kind: RefKind,
    pub mark: Range<usize>,
    pub name: Range<usize>,
    pub upstream: Option<Range<usize>>,
    /// Where the space before the subject is.
    pub subject: usize,
    pub pad: usize,
}

/// The cells of a row of `r` between its name's column and its subject: its count, hash and upstream.
pub(crate) fn lead(r: &RefLine) -> usize {
    let count = cells(&r.count.text());
    let upstream = r
        .upstream
        .as_deref()
        .map_or(0, |u| 1 + cells(ned_git::parse::refs::short_name(u)));
    count + cells(&r.short) + upstream
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct RowFaces {
    pub pills: LookFaces,
    pub upstream: FaceId,
}

pub(crate) fn row(parts: &RowParts, start: Pos, len: usize, faces: RowFaces, decos: &mut Vec<Decoration>) {
    if parts.subject > len || parts.name.end > parts.subject {
        return;
    }
    let at = |range: &Range<usize>| start + range.start..start + range.end;
    // The pill identifies HEAD. Other refs still need `@` to mark the focus.
    if parts.kind == RefKind::Head {
        decos.push(status_look::conceal(
            at(&parts.mark),
            StyledText::plain(&" ".repeat(parts.mark.len()), None),
        ));
    }
    log_look::pill_over(at(&parts.name), faces.pills.pill(parts.kind), &mut |d| {
        decos.push(d)
    });
    if let Some(upstream) = &parts.upstream {
        decos.push(log_look::decoration(
            at(upstream),
            DecorKind::Highlight { face: faces.upstream },
        ));
    }
    if parts.pad > 0 {
        let subject = start + parts.subject;
        decos.push(log_look::decoration(
            subject..subject,
            DecorKind::Inline {
                text: StyledText::plain(&" ".repeat(parts.pad), None),
                side: Side::Before,
                cursor: CursorRel::AfterText,
            },
        ));
    }
}
