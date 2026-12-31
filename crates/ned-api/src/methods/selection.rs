// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `selection.get` uses UTF-16 columns to match Claude Code's `getCurrentSelection`.

use futures_util::future::BoxFuture;
use ned_api_proto::methods::{Empty, Position, Range, SelectionGet, SelectionResult};
use ned_base::{ColumnUnit, ErrorKind, Pos, WireId};
use ned_core::registry::{RegisterError, Registrar};
use ned_rpc::{RawJson, RpcError};
use ned_text::Text;
use serde::Serialize;

use super::buffer::{MAX_READ, TextRange, hidden, shown_path};
use super::{Exec, MethodCx, encode, encode_large, encoded, refused};
use crate::server::policy::{CallerClass, Policy};

pub(crate) fn position(text: &Text, at: Pos) -> Result<Position, RpcError> {
    if at > text.len() || text.floor_char_boundary(at) != at {
        return Err(refused(
            ErrorKind::Conflict,
            "a position is outside the text of its batch: read again",
        ));
    }
    let (line, character) = text.to_line_col(at, ColumnUnit::Utf16);
    Ok(Position { line, character })
}

/// Keep the fields in sync with `SelectionResult` while encoding text directly from the rope.
#[derive(Serialize)]
struct SelectionReply {
    buffer: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    ranges: Vec<Range>,
    primary: usize,
    text: TextRange,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    truncated: bool,
}

fn capped(text: &Text, from: Pos, to: Pos) -> (std::ops::Range<Pos>, bool) {
    if to - from <= MAX_READ {
        return (from..to, false);
    }
    (from..text.floor_char_boundary(from + MAX_READ), true)
}

fn get(cx: MethodCx, _params: Empty) -> BoxFuture<'static, Result<RawJson, RpcError>> {
    Box::pin(async move {
        let selections = &cx.view.selections;
        let found = selections
            .focused
            .and_then(|focused| selections.views.iter().find(|(view, ..)| *view == focused));
        let Some((_, buffer, sels)) = found else {
            return encode(&SelectionResult::default());
        };
        let snap = cx
            .view
            .buffers
            .get(*buffer)
            .ok_or_else(|| refused(ErrorKind::Conflict, "the focused buffer is not in the batch"))?;
        let text = &snap.text;
        let mut ranges = Vec::with_capacity(sels.sels.len());
        let mut primary = 0..0;
        for (i, sel) in sels.sels.iter().enumerate() {
            let mark = sel.mark.filter(|_| sels.region.is_active()).unwrap_or(sel.head);
            let (from, to) = (mark.min(sel.head), mark.max(sel.head));
            ranges.push(Range {
                start: position(text, from)?,
                end: position(text, to)?,
            });
            if i == sels.primary {
                primary = from..to;
            }
        }
        let hidden = cx.caller.class == CallerClass::Agent && hidden(snap).is_some();
        let (range, truncated) = if hidden {
            (0..0, false)
        } else {
            capped(text, primary.start, primary.end)
        };
        let bytes = range.len();
        let reply = SelectionReply {
            buffer: snap.id.to_wire(),
            path: shown_path(snap),
            ranges,
            primary: sels.primary,
            text: TextRange {
                text: text.clone(),
                range,
            },
            truncated,
        };
        encode_large(&cx, bytes, move || reply).await
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.api_method(encoded::<SelectionGet>(Exec::View, Policy::Allow, get));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_selection_over_the_cap_is_cut_on_a_character_boundary() {
        let text = Text::from("é".repeat(MAX_READ / 2 + 8).as_str());
        let (range, truncated) = capped(&text, 0, text.len());
        assert!(truncated);
        assert!(range.len() <= MAX_READ && range.len() > MAX_READ - 2);
        assert_eq!(text.floor_char_boundary(range.end), range.end);
        assert_eq!(capped(&text, 2, 10), (2..10, false));
    }
}
