// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Only LF ends a line in ned. The LSP line rules also count lone CRs, so compare
//! both interpretations only when every CR is part of a CRLF pair.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use ned_lsp::lsp_types::{DidChangeTextDocumentParams, Position, TextDocumentContentChangeEvent};
use ned_lsp::sync::{DidChange, apply_changes};
use ned_lsp::{DocSync, PositionEncoding, SyncBatch, SyncKind, Uri};
use ned_text::{ChangeSet, Text};

const EDITS: usize = 10_000;

const CURSORS: usize = 1_000;

/// SplitMix64 with a fixed seed for reproducible edits.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        usize::try_from(self.next() % u64::try_from(n.max(1)).expect("a small n")).expect("below n")
    }

    fn percent(&mut self, p: usize) -> bool {
        self.below(100) < p
    }
}

#[derive(Clone, Copy)]
struct Kind {
    pieces: &'static [&'static str],
    /// Only an insertion starting with LF can split a pair without leaving a lone CR.
    crlf_only: bool,
}

const ANY_BREAK: Kind = Kind {
    pieces: &[
        "a", "b", "xyz", " ", "\t", "\n", "\r\n", "\r", "é", "中", "😀", "\"", "\\", "\u{1}", "fn ", "let ",
    ],
    crlf_only: false,
};

const CRLF_ONLY: Kind = Kind {
    pieces: &[
        "a", "b", "xyz", " ", "\t", "\n", "\r\n", "é", "中", "😀", "\"", "\\", "fn ",
    ],
    crlf_only: true,
};

fn string(text: &Text) -> String {
    text.slice(0..text.len()).to_string()
}

fn piece(rng: &mut Rng, kind: Kind) -> String {
    (0..1 + rng.below(8))
        .map(|_| kind.pieces[rng.below(kind.pieces.len())])
        .collect()
}

fn has_lone_cr(text: &str) -> bool {
    text.ends_with('\r') || text.as_bytes().windows(2).any(|w| w[0] == b'\r' && w[1] != b'\n')
}

fn inside_crlf(text: &Text, p: usize) -> bool {
    p > 0 && p < text.len() && text.rope().byte(p - 1) == b'\r' && text.rope().byte(p) == b'\n'
}

fn outside_crlf(text: &Text, p: usize, kind: Kind) -> usize {
    if kind.crlf_only && inside_crlf(text, p) {
        p - 1
    } else {
        p
    }
}

fn single(rng: &mut Rng, text: &Text, kind: Kind) -> ChangeSet {
    let len = text.len();
    let mut builder = ChangeSet::builder(len);
    let start = text.floor_char_boundary(rng.below(len + 1));
    if kind.crlf_only && inside_crlf(text, start) && rng.percent(50) {
        builder.insert(start, &format!("\n{}", piece(rng, kind)));
        return builder.build();
    }
    let start = outside_crlf(text, start, kind);
    let grow = len < 50_000 || (len < 400_000 && rng.percent(55));
    let end = if grow && rng.percent(70) {
        start
    } else {
        outside_crlf(text, text.floor_char_boundary(start + rng.below(16)), kind).max(start)
    };
    let insert = if !grow && end > start {
        String::new()
    } else {
        piece(rng, kind)
    };
    builder.replace(start..end, &insert);
    builder.build()
}

fn transaction(rng: &mut Rng, text: &Text, cursors: usize, kind: Kind) -> ChangeSet {
    let lines = text.line_count().max(1) as usize;
    let mut chosen: Vec<usize> = if rng.percent(50) && lines > cursors {
        let first = rng.below(lines - cursors);
        (first..first + cursors).collect()
    } else {
        (0..cursors).map(|_| rng.below(lines)).collect()
    };
    chosen.sort_unstable();
    chosen.dedup();
    let typed = piece(rng, kind);
    let delete = rng.percent(40);
    let mut builder = ChangeSet::builder(text.len());
    for line in chosen {
        let range = text.line_range(u32::try_from(line).expect("few lines"));
        if delete && range.start < range.end {
            let next = text
                .rope()
                .char_to_byte(text.rope().byte_to_char(range.start) + 1);
            let end = outside_crlf(text, next.min(range.end), kind).max(range.start);
            builder.delete(range.start..end);
        } else {
            builder.insert(range.start, &typed);
        }
    }
    builder.build()
}

fn first_text(rng: &mut Rng, kind: Kind) -> Text {
    let mut text = String::new();
    for _ in 0..6_000 {
        text.push_str(&piece(rng, kind).replace(['\n', '\r'], " "));
        text.push_str(if kind.crlf_only || rng.percent(80) {
            "\n"
        } else {
            "\r\n"
        });
    }
    Text::from(text.as_str())
}

fn apply_by_the_specification(
    text: &mut String,
    changes: &[TextDocumentContentChangeEvent],
    encoding: PositionEncoding,
) {
    for change in changes {
        let Some(range) = change.range else {
            text.clone_from(&change.text);
            continue;
        };
        let start = offset_by_the_specification(text, range.start, encoding);
        let end = offset_by_the_specification(text, range.end, encoding).max(start);
        text.replace_range(start..end, &change.text);
    }
}

fn offset_by_the_specification(text: &str, p: Position, encoding: PositionEncoding) -> usize {
    let bytes = text.as_bytes();
    let mut start = 0;
    for _ in 0..p.line {
        let Some(at) = memchr::memchr2(b'\r', b'\n', &bytes[start..]).map(|i| start + i) else {
            return text.len();
        };
        start = at
            + if bytes[at] == b'\r' && bytes.get(at + 1) == Some(&b'\n') {
                2
            } else {
                1
            };
    }
    let end = memchr::memchr2(b'\r', b'\n', &bytes[start..]).map_or(text.len(), |i| start + i);
    let mut units = 0;
    for (i, c) in text[start..end].char_indices() {
        let width = match encoding {
            PositionEncoding::Utf8 => c.len_utf8(),
            PositionEncoding::Utf16 => c.len_utf16(),
            PositionEncoding::Utf32 => 1,
        };
        if units + width > p.character as usize {
            return start + i;
        }
        units += width;
    }
    end
}

#[derive(Debug, Default)]
struct Tally {
    edits: usize,
    transactions: usize,
    incremental: usize,
    full: usize,
    most_changes: usize,
}

fn play(seed: u64, encoding: PositionEncoding, kind: Kind, edits: usize, cursors: usize) -> Tally {
    let mut rng = Rng(seed);
    let mut text = first_text(&mut rng, kind);
    let mut server = string(&text);
    let mut sync = DocSync::new(SyncKind::Incremental);
    let mut tally = Tally::default();
    let uri = Uri::parse("file:///golden.rs").expect("a URI");
    let mut next_take = 1 + rng.below(30);
    for step in 1..=edits {
        let changes = match rng.below(200) {
            0 => {
                tally.transactions += 1;
                transaction(&mut rng, &text, cursors, kind)
            }
            1..=4 => {
                let few = 2 + rng.below(50);
                transaction(&mut rng, &text, few, kind)
            }
            _ => single(&mut rng, &text, kind),
        };
        let before = text.clone();
        changes.apply(&mut text);
        sync.record(&before, &changes, encoding);
        tally.edits += 1;
        if step == next_take || step == edits {
            next_take = step + 1 + rng.below(30);
            let batch = sync.take(&text).expect("edits were recorded");
            check(&batch, &uri, step, encoding, kind, &mut server, &mut tally);
        }
    }
    assert!(sync.take(&text).is_none());
    tally
}

fn check(
    batch: &SyncBatch,
    uri: &Uri,
    step: usize,
    encoding: PositionEncoding,
    kind: Kind,
    server: &mut String,
    tally: &mut Tally,
) {
    let message = serde_json::to_vec(&DidChange {
        uri,
        version: i32::try_from(step).expect("few steps"),
        batch,
    })
    .expect("a message");
    let params: DidChangeTextDocumentParams = serde_json::from_slice(&message).expect("lsp-types reads it");
    match batch {
        SyncBatch::Incremental { base, ranges, .. } => {
            assert_eq!(
                &string(base),
                server,
                "step {step}: the base is the server's text"
            );
            tally.incremental += 1;
            tally.most_changes = tally.most_changes.max(ranges.len());
        }
        SyncBatch::Full(_) => tally.full += 1,
    }
    let now = string(batch.text());
    if kind.crlf_only {
        assert!(!has_lone_cr(&now), "a lone CR");
        let mut by_the_specification = server.clone();
        apply_by_the_specification(&mut by_the_specification, &params.content_changes, encoding);
        assert!(
            by_the_specification == now,
            "step {step}: the specification's lines, {encoding:?}"
        );
    }
    apply_changes(server, &params.content_changes, encoding);
    assert!(*server == now, "step {step}: incremental == full, {encoding:?}");
}

#[test]
fn incremental_sync_equals_full_sync_over_random_edits() {
    for (seed, encoding) in [
        (1, PositionEncoding::Utf8),
        (2, PositionEncoding::Utf16),
        (3, PositionEncoding::Utf32),
    ] {
        let tally = play(seed, encoding, ANY_BREAK, EDITS, CURSORS);
        println!("{encoding:?}: {tally:?}");
        assert_eq!(tally.edits, EDITS);
        assert!(tally.transactions >= 20, "{tally:?}");
        assert!(
            tally.most_changes >= CURSORS - 50,
            "a 1 000-cursor batch goes incremental: {tally:?}"
        );
        // Random byte offsets can split a CRLF pair, forcing a full batch.
        assert!(tally.incremental >= EDITS / 50 && tally.full > 0, "{tally:?}");
    }
}

#[test]
fn batches_read_alike_with_the_specifications_lines_when_crs_end_lines() {
    for (seed, encoding) in [
        (11, PositionEncoding::Utf8),
        (12, PositionEncoding::Utf16),
        (13, PositionEncoding::Utf32),
    ] {
        let tally = play(seed, encoding, CRLF_ONLY, 3_000, 100);
        println!("{encoding:?}, CRs inside CRLFs: {tally:?}");
        assert!(tally.incremental > 0 && tally.full > 0, "{tally:?}");
    }
}
