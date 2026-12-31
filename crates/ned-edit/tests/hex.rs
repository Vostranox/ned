// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Keep the `hex` module so the `hex::` test filter includes these integration tests.
#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod hex {
    use ned_edit::hex::{Cell, cell_of, parse_rows, write_rows};

    fn bytes(n: usize) -> Vec<u8> {
        let mut x: u32 = 0x1234_5678;
        (0..n)
            .map(|_| {
                x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (x >> 24) as u8
            })
            .collect()
    }

    #[test]
    fn rows_written_in_parts_parse_back_into_the_bytes() {
        let all = bytes(100_003);
        let mut text = String::new();
        let mut at = 0;
        for part in all.chunks(4096) {
            write_rows(&mut text, at as u64, part);
            at += part.len();
        }
        assert_eq!(parse_rows(&text).expect("rows"), all);
        assert_eq!(text.lines().count(), all.len().div_ceil(16));
        let last = text.lines().last().expect("a last row");
        assert!(
            last.starts_with(&format!("{:08x}: ", all.len() / 16 * 16)),
            "{last}"
        );
    }

    #[test]
    fn typing_walks_every_byte_once() {
        let total = 37_u64;
        let mut text = String::new();
        write_rows(&mut text, 0, &bytes(total as usize));
        for first in [Cell::Nibble { byte: 0, low: false }, Cell::Ascii { byte: 0 }] {
            let mut at = first.column();
            let mut seen = Vec::new();
            loop {
                let (row, cell) = cell_of(at, total).expect("a cell");
                seen.push(row * 16 + cell.byte() as u64);
                let next = cell.next(row, total);
                if next == at {
                    break;
                }
                at = next;
            }
            seen.dedup();
            assert_eq!(seen, (0..total).collect::<Vec<_>>(), "from {first:?}");
        }
    }
}
