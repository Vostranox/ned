// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Deltas can edit individual integers inside a token. Reconstruct the stream before
//! grouping it into five-integer tokens.

use std::ops::Range;

use lsp_types::Position;
use ned_base::Pos;
use ned_rpc::RawJson;
use ned_text::Text;
use serde::Deserialize;

use crate::PositionEncoding;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Reply {
    result_id: Option<String>,
    data: Option<Vec<u32>>,
    edits: Option<Vec<Edit>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Edit {
    start: usize,
    delete_count: usize,
    data: Option<Vec<u32>>,
}

#[derive(Debug, Default)]
pub struct Tokens {
    /// A full result with an id can serve as the next delta's base.
    pub result_id: Option<String>,
    data: Vec<u32>,
}

impl Tokens {
    /// A delta request may return a full result. JSON `null` clears colours, while
    /// `None` signals an invalid response requiring a fresh full result.
    pub fn decode(raw: &RawJson, previous: Option<&Self>) -> Option<Self> {
        let Some(reply) = raw.decode::<Option<Reply>>().ok()? else {
            return Some(Self::default());
        };
        let data = match (reply.data, reply.edits) {
            (Some(data), None) => data,
            (None, Some(edits)) => apply(&previous?.data, edits)?,
            _ => return None,
        };
        data.len().is_multiple_of(5).then_some(Self {
            result_id: reply.result_id,
            data,
        })
    }

    /// Each token's byte range, type index and modifier bits in the server's legend. Relative positions
    /// always start at the beginning of the document, including for a range request.
    pub fn ranges<'a>(
        &'a self,
        text: &'a Text,
        encoding: PositionEncoding,
    ) -> impl Iterator<Item = (Range<Pos>, usize, u32)> + 'a {
        let mut position = Position::default();
        let (records, _) = self.data.as_chunks::<5>();
        records
            .iter()
            .map(move |&[line, column, length, kind, modifiers]| {
                if line != 0 {
                    position.line = position.line.saturating_add(line);
                    position.character = 0;
                }
                position.character = position.character.saturating_add(column);
                let end = Position::new(position.line, position.character.saturating_add(length));
                let bytes = encoding.byte_range(text, lsp_types::Range::new(position, end));
                (bytes, kind as usize, modifiers)
            })
    }
}

/// All offsets refer to the old stream. Copy its surviving runs once, regardless of edit order.
fn apply(old: &[u32], mut edits: Vec<Edit>) -> Option<Vec<u32>> {
    edits.sort_by_key(|edit| edit.start);
    let mut data = Vec::with_capacity(old.len());
    let mut from = 0;
    for edit in edits {
        data.extend_from_slice(old.get(from..edit.start)?);
        from = edit.start.checked_add(edit.delete_count)?;
        if let Some(inserted) = edit.data {
            data.extend(inserted);
        }
    }
    data.extend_from_slice(old.get(from..)?);
    Some(data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn decode(json: serde_json::Value, previous: Option<&Tokens>) -> Option<Tokens> {
        Tokens::decode(&RawJson::encode(&json).unwrap(), previous)
    }

    #[test]
    fn columns_are_relative_to_the_previous_start_and_reset_on_a_new_line() {
        let text = Text::from("a😀é f\r\n  g");
        for (encoding, emoji, accent) in [
            (PositionEncoding::Utf8, 4, 2),
            (PositionEncoding::Utf16, 2, 1),
            (PositionEncoding::Utf32, 1, 1),
        ] {
            let tokens = decode(
                json!({"data":[
                    0, 1 + emoji, accent, 2, 4, 0, accent + 1, 1, 1, 8, 1, 2, 1, 3, 0
                ]}),
                None,
            )
            .unwrap();
            assert_eq!(
                tokens.ranges(&text, encoding).collect::<Vec<_>>(),
                [(5..7, 2, 4), (8..9, 1, 8), (13..14, 3, 0)]
            );
        }
    }

    #[test]
    fn delta_edits_individual_integers_in_the_previous_stream() {
        let base = decode(json!({"resultId":"a","data":[0,1,2,3,4, 1,0,1,2,0]}), None).unwrap();
        let changed = decode(
            json!({"resultId":"b","edits":[
                {"start":5,"deleteCount":5},
                {"start":1,"deleteCount":1,"data":[3]},
                {"start":0,"deleteCount":0,"data":[0,0,2,1,1]}
            ]}),
            Some(&base),
        )
        .unwrap();
        assert_eq!(changed.result_id.as_deref(), Some("b"));
        assert_eq!(changed.data, [0, 0, 2, 1, 1, 0, 3, 2, 3, 4]);
        assert_eq!(
            decode(json!({"edits":[]}), Some(&changed)).unwrap().data,
            changed.data
        );
        assert_eq!(
            decode(json!({"data":[1,2,3,4,5]}), Some(&base)).unwrap().data,
            [1, 2, 3, 4, 5]
        );
        assert!(decode(json!(null), Some(&base)).unwrap().data.is_empty());
    }

    #[test]
    fn invalid_deltas_are_discarded_without_corrupting_the_base() {
        let base = decode(json!({"data":[0,1,2,3,4]}), None).unwrap();
        for edits in [
            json!([{"start":6,"deleteCount":0}]),
            json!([{"start":1,"deleteCount":5}]),
            json!([{"start":1,"deleteCount":1}]),
            json!([{"start":0,"deleteCount":3},{"start":2,"deleteCount":2}]),
        ] {
            assert!(decode(json!({"edits":edits}), Some(&base)).is_none());
        }
        assert_eq!(base.data, [0, 1, 2, 3, 4]);
        assert!(decode(json!({"edits":[]}), None).is_none());
        assert!(decode(json!({"data":[1]}), None).is_none());
    }
}
