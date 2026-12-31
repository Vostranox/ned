// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![cfg(feature = "ghostty")]
#![allow(clippy::unwrap_used, reason = "a test stops at its first broken expectation")]

use ned_vt::{
    Effects, GridRefId, Moved, PAGE_ROWS, Screen, ScreenPoint, TermConfig, TermSize, TerminalBackend,
    VtTerminal,
};

struct Lcg(u64);

impl Lcg {
    fn below(&mut self, n: u32) -> u32 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        u32::try_from(self.0 >> 33).unwrap() % n.max(1)
    }

    fn one_in(&mut self, n: u32) -> bool {
        self.below(n) == 0
    }

    fn size(&mut self) -> TermSize {
        let cols = u16::try_from(2 + self.below(38)).unwrap();
        let rows = u16::try_from(1 + self.below(14)).unwrap();
        TermSize::new(cols, rows, 8, 20)
    }
}

fn feed(t: &mut VtTerminal, bytes: &[u8]) {
    for slice in bytes.chunks(16 << 10) {
        t.feed(slice, &mut Effects::default());
    }
}

fn output(r: &mut Lcg, size: TermSize, lines: u32) -> Vec<u8> {
    let mut out = Vec::new();
    for _ in 0..lines {
        let cells = if r.one_in(4) {
            0
        } else {
            r.below(3 * u32::from(size.cols))
        };
        for _ in 0..cells {
            let c = match r.below(12) {
                0..=1 => " ",
                2..=3 => "中",
                4 => "e\u{301}",
                _ => ["a", "b", "c", "d", "-"][r.below(5) as usize],
            };
            out.extend_from_slice(c.as_bytes());
        }
        if r.one_in(9) {
            out.extend_from_slice(b"\x1b[31mred\x1b[0m   ");
        }
        out.extend_from_slice(b"\r\n");
    }
    for save in [true, false] {
        if r.one_in(2) {
            continue;
        }
        let (row, col) = (
            1 + r.below(u32::from(size.rows)),
            1 + r.below(u32::from(size.cols)),
        );
        out.extend_from_slice(format!("\x1b[{row};{col}H").as_bytes());
        if r.one_in(4) {
            out.extend_from_slice(b"xy");
        }
        if save {
            out.extend_from_slice(b"\x1b7");
        }
    }
    out
}

type Tracked = Vec<(ScreenPoint, String, GridRefId)>;

/// Give tracking its own random stream so both terminals get identical output for a seed.
fn grid(seed: u64, track: fn(&mut VtTerminal, &mut Lcg) -> Tracked) -> (VtTerminal, Lcg, TermSize, Tracked) {
    let mut r = Lcg(seed);
    let size = r.size();
    let scrollback_bytes = match r.below(4) {
        0 => 0,
        1 => 1,
        _ => 8 << 20,
    };
    let mut t = VtTerminal::new(&TermConfig {
        size,
        scrollback_bytes,
        ..TermConfig::default()
    })
    .unwrap();
    // Pruning takes whole storage pages, so some grids are long.
    let lines = if r.one_in(6) {
        1500 + r.below(2500)
    } else {
        r.below(60)
    };
    let bytes = output(&mut r, size, lines);
    feed(&mut t, &bytes);
    let mut left = Tracked::new();
    if r.one_in(5) {
        left = track(&mut t, &mut Lcg(!seed));
        feed(&mut t, b"\x1b[?1049h\x1b[H");
        let lines = r.below(20);
        let bytes = output(&mut r, size, lines);
        feed(&mut t, &bytes);
    }
    (t, r, size, left)
}

fn track_nothing(_: &mut VtTerminal, _: &mut Lcg) -> Tracked {
    Tracked::new()
}

fn track_any(t: &mut VtTerminal, r: &mut Lcg) -> Tracked {
    let cells = cells(t, r, 40).into_iter();
    cells.map(|at| (at, shown(t, at), t.track(at).unwrap())).collect()
}

/// Tracking a blank row can make a plain resize keep it and move the cursor.
fn track_text(t: &mut VtTerminal, r: &mut Lcg) -> Tracked {
    let before = text(t);
    let cells = cells(t, r, 40).into_iter();
    cells
        .filter(|at| at.col < width(before.get(at.row as usize).map_or("", String::as_str)))
        .map(|at| (at, shown(t, at), t.track(at).unwrap()))
        .collect()
}

fn rows(t: &VtTerminal) -> u32 {
    u32::try_from(t.scrollbar().total).unwrap()
}

fn text(t: &VtTerminal) -> Vec<String> {
    let (mut out, mut row, total) = (String::new(), 0, rows(t));
    while row < total {
        let read = t
            .read_plain_rows(row..total.min(row + PAGE_ROWS), false, &mut out)
            .unwrap();
        assert!(read > 0);
        row += read;
    }
    out.lines().map(str::to_owned).collect()
}

fn shown(t: &VtTerminal, at: ScreenPoint) -> String {
    let mut out = String::new();
    t.read_cells(at, at.col + 1, &mut out).unwrap();
    out.trim_end().to_owned()
}

fn width(line: &str) -> u16 {
    let wide = line.chars().filter(|c| *c == '中').count();
    let marks = line.chars().filter(|c| *c == '\u{301}').count();
    u16::try_from(line.chars().count() + wide - marks).unwrap()
}

fn resized(r: &mut Lcg, from: TermSize) -> TermSize {
    let to = r.size();
    match r.below(4) {
        0 => TermSize {
            cols: from.cols,
            ..to
        },
        1 => TermSize {
            rows: from.rows,
            ..to
        },
        _ => to,
    }
}

fn cells(t: &VtTerminal, r: &mut Lcg, count: usize) -> Vec<ScreenPoint> {
    let (total, cols) = (rows(t), u32::from(t.size().cols));
    (0..count)
        .map(|_| ScreenPoint {
            row: if r.one_in(2) {
                r.below(total)
            } else {
                total - 1 - r.below(total.min(20))
            },
            col: u16::try_from(r.below(cols)).unwrap(),
        })
        .collect()
}

#[test]
fn the_map_agrees_with_the_cells_the_engine_tracks() {
    let (mut primary, mut alternate, mut wrapped, mut moved_on) = (0, 0, 0, 0);
    let (mut left_gone, mut left_there) = (0, 0);
    for seed in 0..600 {
        let (mut plain, _, _, plain_left) = grid(seed, track_text);
        let (mut mapped, mut r, mut size, mapped_left) = grid(seed, track_text);
        for step in 0..3 {
            let before = text(&mapped);
            let line = |at: &ScreenPoint| before.get(at.row as usize).map_or("", String::as_str);
            // Only cells with text: a tracked blank row would change the plain resize.
            let cells = cells(&mapped, &mut r, 40).into_iter();
            let cells: Vec<_> = cells
                .filter(|at| at.col < width(line(at)))
                .map(|at| (at, plain.track(at).unwrap(), shown(&plain, at)))
                .collect();
            let to = resized(&mut r, size);
            let map = mapped.resize_mapped(to, &mut Effects::default()).unwrap();
            plain.resize(to, &mut Effects::default()).unwrap();
            for (at, id, was) in cells {
                match (map.cell(at), plain.screen()) {
                    (Moved::Pruned, Screen::Primary) => primary += 1,
                    (Moved::Pruned, Screen::Alternate) => alternate += 1,
                    _ => wrapped += usize::from(map.runs(at.row).count() > 1),
                }
                let what = format!("seed {seed}, step {step}, {size:?} to {to:?}, {at:?}");
                let moved = map.cell(at);
                match plain.resolve(id) {
                    // The alternate screen does not reflow: what is past its new width is cut.
                    Some(now) if plain.screen() == Screen::Alternate && at.col >= to.cols => {
                        assert_eq!(moved, Moved::Past(now), "{what}");
                    }
                    Some(now) if moved != Moved::Cell(now) => {
                        // A wide character can wrap while its tracked cell stays behind.
                        let next = ScreenPoint {
                            row: now.row + 1,
                            col: 0,
                        };
                        assert_eq!((was.as_str(), now.col), ("中", to.cols - 1), "{what}");
                        assert_eq!(moved, Moved::Cell(next), "{what}");
                        moved_on += 1;
                    }
                    Some(now) => assert_eq!(
                        map.back(now),
                        Some(at),
                        "back, {what}, now {now:?}, {:?}, runs {:?}",
                        line(&at),
                        map.runs(at.row).collect::<Vec<_>>()
                    ),
                    None => assert_eq!(moved, Moved::Pruned, "{what}"),
                }
                plain.untrack(id);
            }
            size = to;
        }
        if plain.screen() == Screen::Primary {
            continue;
        }
        feed(&mut plain, b"\x1b[?1049l");
        feed(&mut mapped, b"\x1b[?1049l");
        for ((at, was, in_plain), (_, _, in_mapped)) in plain_left.into_iter().zip(mapped_left) {
            let what = format!("seed {seed}, {at:?} on the primary screen, {was:?}");
            let (tracked, now) = (plain.resolve(in_plain), mapped.resolve(in_mapped));
            if was != "中" {
                assert_eq!(now, tracked, "{what}");
            }
            match now {
                Some(now) => {
                    assert_eq!(shown(&mapped, now), was, "{what}, now {now:?}");
                    left_there += 1;
                }
                None => left_gone += 1,
            }
        }
    }
    assert!(left_gone > 0 && left_there > 0, "{left_gone} {left_there}");
    assert!(
        primary > 0 && alternate > 0 && wrapped > 0 && moved_on > 0,
        "the grids cover pruning and wraps: {primary} {alternate} {wrapped} {moved_on}"
    );
}

#[test]
fn a_mapped_resize_leaves_the_same_screen_and_cursors_whatever_is_tracked() {
    for seed in 0..600 {
        let (mut plain, _, _, _) = grid(seed, track_nothing);
        let (mut mapped, mut r, mut size, _) = grid(seed, track_any);
        for step in 0..3 {
            let before = text(&mapped);
            let cells: Vec<_> = cells(&mapped, &mut r, 40)
                .into_iter()
                .map(|at| (at, shown(&mapped, at), mapped.track(at).unwrap()))
                .collect();
            let to = resized(&mut r, size);
            let map = mapped.resize_mapped(to, &mut Effects::default()).unwrap();
            plain.resize(to, &mut Effects::default()).unwrap();
            let what = format!("seed {seed}, step {step}, {size:?} to {to:?}");
            assert_eq!(text(&mapped), text(&plain), "{what}");
            assert_eq!(mapped.cursor(), plain.cursor(), "{what}");
            assert_eq!(mapped.scrollbar(), plain.scrollbar(), "{what}");
            for (at, was, id) in cells {
                let what = format!("{what}, {at:?}");
                let line = before.get(at.row as usize).map_or("", String::as_str);
                let now = match map.cell(at) {
                    Moved::Pruned => None,
                    Moved::Cell(now) => {
                        // A grid that does not reflow cuts a wide character in half at its edge.
                        let cut = mapped.screen() == Screen::Alternate && now.col == to.cols - 1;
                        if at.col < width(line) && !cut {
                            assert_eq!(shown(&mapped, now), was, "{what}");
                        }
                        Some(now)
                    }
                    Moved::Past(now) => {
                        assert_eq!(now.col, to.cols - 1, "{what}");
                        Some(now)
                    }
                    Moved::Dropped => {
                        assert_eq!(line.trim(), "", "only blank rows are dropped, {what}");
                        Some(ScreenPoint {
                            row: rows(&mapped) - 1,
                            col: 0,
                        })
                    }
                };
                assert_eq!(mapped.resolve(id), now, "a tracked cell follows the map, {what}");
                mapped.untrack(id);
            }
            for (row, line) in text(&mapped).iter().enumerate() {
                let at = ScreenPoint {
                    row: u32::try_from(row).unwrap(),
                    col: 0,
                };
                assert!(line.trim().is_empty() || map.back(at).is_some(), "{what}, {at:?}");
            }
            size = to;
        }
        // Exercise both the current and saved cursors.
        for bytes in [b"on".as_slice(), b"\x1b8", b"back"] {
            feed(&mut plain, bytes);
            feed(&mut mapped, bytes);
            assert_eq!(mapped.cursor(), plain.cursor(), "seed {seed}, after {bytes:?}");
        }
        assert_eq!(text(&mapped), text(&plain), "seed {seed}");
        let other: &[u8] = match plain.screen() {
            Screen::Primary => b"\x1b[?1049hon",
            Screen::Alternate => b"\x1b[?1049lon",
        };
        feed(&mut plain, other);
        feed(&mut mapped, other);
        assert_eq!(text(&mapped), text(&plain), "seed {seed}, the other screen");
        assert_eq!(mapped.cursor(), plain.cursor(), "seed {seed}, the other screen");
        assert_eq!(
            mapped.scrollbar(),
            plain.scrollbar(),
            "seed {seed}, the other screen"
        );
    }
}

fn twins(size: TermSize, bytes: &str) -> [VtTerminal; 2] {
    [(); 2].map(|()| {
        let mut t = VtTerminal::new(&TermConfig {
            size,
            ..TermConfig::default()
        })
        .unwrap();
        feed(&mut t, bytes.as_bytes());
        t
    })
}

#[test]
fn a_cell_tracked_on_the_screen_not_shown_does_not_move_that_screens_cursor() {
    let [mut plain, mut mapped] = twins(TermSize::new(8, 6, 8, 20), "abcdefgh\r\n$ ");
    let ids = [(0, 6), (5, 3)].map(|(row, col)| mapped.track(ScreenPoint { row, col }).unwrap());
    let to = TermSize::new(4, 6, 8, 20);
    for t in [&mut plain, &mut mapped] {
        feed(t, b"\x1b[?1049hfull screen");
    }
    mapped.resize_mapped(to, &mut Effects::default()).unwrap();
    plain.resize(to, &mut Effects::default()).unwrap();
    assert_eq!(
        ids.map(|id| mapped.resolve(id)),
        [None, None],
        "not on this screen"
    );
    for t in [&mut plain, &mut mapped] {
        feed(t, b"\x1b[?1049l");
    }
    assert_eq!(text(&mapped), text(&plain));
    assert_eq!(mapped.cursor(), plain.cursor());
    assert_eq!(mapped.scrollbar(), plain.scrollbar());
    let last = rows(&mapped) - 1;
    assert_eq!(
        ids.map(|id| mapped.resolve(id)),
        [ScreenPoint { row: 1, col: 2 }, ScreenPoint { row: last, col: 0 }].map(Some),
        "back on their own screen"
    );
}
