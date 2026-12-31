// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! UAX #9 implicit levels for right-to-left rows (paragraph level 1). Each cluster
//! takes its first character's class. Explicit embeddings, isolates and mirrored
//! brackets are treated as neutrals. Rows with prose runs skip reordering.
//! Hit stops and cursors must follow the same clusters as the reordered glyphs.

use ned_display::{Advance, DisplayRow, HitTarget, MapStop, Run, RunFlags, cluster_cells};
use swash::text::{BidiClass, Codepoint};
use unicode_segmentation::UnicodeSegmentation;

use crate::conv::{u16_of, u32_of};

#[derive(Clone, Copy, Debug)]
struct Cluster {
    run: usize,
    text: (u32, u32),
    cells: u16,
    x: u32,
    w: u32,
    level: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Class {
    L,
    R,
    Al,
    En,
    An,
    Es,
    Cs,
    Et,
    Neutral,
}

fn class_of(cluster: &str) -> Class {
    match cluster.chars().next().map(Codepoint::bidi_class) {
        Some(BidiClass::L) => Class::L,
        Some(BidiClass::R) => Class::R,
        Some(BidiClass::AL) => Class::Al,
        Some(BidiClass::EN) => Class::En,
        Some(BidiClass::AN) => Class::An,
        Some(BidiClass::ES) => Class::Es,
        Some(BidiClass::CS) => Class::Cs,
        Some(BidiClass::ET) => Class::Et,
        _ => Class::Neutral,
    }
}

fn levels(classes: &[Class]) -> Vec<u8> {
    let n = classes.len();
    let mut classes = classes.to_vec();
    // W2–W3 preserve the Arabic context for digits while converting AL to R.
    let mut strong = Class::R;
    for c in &mut classes {
        match *c {
            Class::L | Class::R => strong = *c,
            Class::Al => {
                strong = Class::Al;
                *c = Class::R;
            }
            Class::En if strong == Class::Al => *c = Class::An,
            _ => {}
        }
    }
    // W4: a single separator between two numbers of its kind joins them.
    for i in 1..n.saturating_sub(1) {
        classes[i] = match (classes[i - 1], classes[i], classes[i + 1]) {
            (Class::En, Class::Es | Class::Cs, Class::En) => Class::En,
            (Class::An, Class::Cs, Class::An) => Class::An,
            (_, c, _) => c,
        };
    }
    // W5: terminators next to a European number join it.
    let mut i = 0;
    while i < n {
        if classes[i] != Class::Et {
            i += 1;
            continue;
        }
        let end = (i..n).find(|&k| classes[k] != Class::Et).unwrap_or(n);
        let before = i.checked_sub(1).map(|k| classes[k]);
        if before == Some(Class::En) || classes.get(end) == Some(&Class::En) {
            classes[i..end].fill(Class::En);
        }
        i = end;
    }
    // W6–W7 resolve leftover separators and terminators before treating EN after L as L.
    let mut strong = Class::R;
    for c in &mut classes {
        match *c {
            Class::L | Class::R => strong = *c,
            Class::Es | Class::Cs | Class::Et => *c = Class::Neutral,
            Class::En if strong == Class::L => *c = Class::L,
            _ => {}
        }
    }
    // I2: left to right and numbers at 2, right to left at 1.
    let mut out: Vec<u8> = classes
        .iter()
        .map(|c| match c {
            Class::R => 1,
            Class::Neutral => 0,
            _ => 2,
        })
        .collect();
    // N1–N2 count numbers and row boundaries as right to left when resolving neutrals.
    let direction = |k: Option<usize>| match k.map(|k| classes[k]) {
        Some(Class::L) => 2,
        _ => 1,
    };
    let mut i = 0;
    while i < n {
        if classes[i] != Class::Neutral {
            i += 1;
            continue;
        }
        let end = (i..n).find(|&k| classes[k] != Class::Neutral).unwrap_or(n);
        let (before, after) = (
            direction(i.checked_sub(1)),
            direction(Some(end).filter(|&k| k < n)),
        );
        out[i..end].fill(if before == after { before } else { 1 });
        i = end;
    }
    out
}

/// The visual order of clusters at `levels` (L2): each run at level 2 reversed, then the whole row.
fn visual_order(levels: &[u8]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..levels.len()).collect();
    let mut i = 0;
    while i < order.len() {
        if levels[order[i]] < 2 {
            i += 1;
            continue;
        }
        let end = (i..order.len())
            .find(|&k| levels[order[k]] < 2)
            .unwrap_or(order.len());
        order[i..end].reverse();
        i = end;
    }
    order.reverse();
    order
}

fn clusters(row: &DisplayRow, grid: Advance) -> Vec<Cluster> {
    let mut out = Vec::new();
    for (k, run) in row.runs.iter().enumerate() {
        let text = row.run_text(run);
        let col = grid.col_at(run.x);
        let on_grid = grid.span(col, u32::from(run.cells)) == (run.x, run.w);
        // Sized runs count occupied grid cells. Their graphemes can have
        // different measured advances, recorded by the layout's hit stops.
        let mut next_x = run.x;
        let edge = |cells: u32| {
            if on_grid {
                grid.col_x(col + cells)
            } else {
                run.x + run.w * cells / u32::from(run.cells.max(1))
            }
        };
        if run.cells == 0 || run.flags.intersects(RunFlags::TAB | RunFlags::ESCAPE) {
            // Drawn whole: a TAB's blanks, an escape's `^A`, marks that take no cell.
            out.push(Cluster {
                run: k,
                text: run.text,
                cells: run.cells,
                x: run.x,
                w: run.w,
                level: 1,
            });
            continue;
        }
        let mut used = 0u32;
        for (at, cluster) in text.grapheme_indices(true) {
            let cells = u32::from(cluster_cells(cluster).max(1));
            let x = next_x;
            let end = if run.flags.intersects(RunFlags::ASCII | RunFlags::VIRTUAL) {
                edge(used + cells)
            } else {
                let i = row.map.stops.partition_point(|stop| stop.x < x);
                row.map
                    .stops
                    .get(i)
                    .filter(|stop| {
                        stop.x == x
                            && stop.w <= (run.x + run.w).saturating_sub(x)
                            && stop.bytes > 0
                            && (stop.cells != stop.bytes || stop.cells == 1)
                    })
                    .map_or_else(|| edge(used + cells).max(x), |stop| x + stop.w)
            };
            next_x = end;
            let start = run.text.0 + u32::try_from(at).unwrap_or(0);
            out.push(Cluster {
                run: k,
                text: (start, start + u32::try_from(cluster.len()).unwrap_or(0)),
                cells: u16_of(cells),
                x,
                w: end - x,
                level: 1,
            });
            used += cells;
        }
    }
    out
}

/// Returns (old left, new left, width) in pixels for cursor placement.
/// Even when no cluster moves, the line end is on the left.
pub(crate) fn reorder(row: &mut DisplayRow, grid: Advance) -> Option<Vec<(u32, u32, u32)>> {
    if row.runs.iter().any(|r| r.flags.contains(RunFlags::PROSE)) {
        return None;
    }
    let mut clusters = clusters(row, grid);
    let classes: Vec<Class> = clusters
        .iter()
        .map(|c| class_of(&row.text[c.text.0 as usize..c.text.1 as usize]))
        .collect();
    for (cluster, level) in clusters.iter_mut().zip(levels(&classes)) {
        cluster.level = level;
    }
    let order = visual_order(&clusters.iter().map(|c| c.level).collect::<Vec<_>>());
    let left = clusters.first().map_or(0, |c| c.x);
    let mut text = String::with_capacity(row.text.len());
    let mut runs: Vec<Run> = Vec::with_capacity(row.runs.len());
    let mut moved = Vec::with_capacity(clusters.len());
    let mut x = left;
    for &i in &order {
        let c = clusters[i];
        let original = row.runs[c.run];
        let begin = u32_of(text.len());
        text.push_str(&row.text[c.text.0 as usize..c.text.1 as usize]);
        let end = u32_of(text.len());
        moved.push((c.x, x, c.w));
        let joins = |run: &Run| {
            (run.style, run.flags, run.fg, run.bg, run.marks)
                == (
                    original.style,
                    original.flags,
                    original.fg,
                    original.bg,
                    original.marks,
                )
                && run.x + run.w == x
                && run.text.1 == begin
        };
        match runs.last_mut() {
            Some(run) if joins(run) => {
                run.w += c.w;
                run.cells = run.cells.saturating_add(c.cells);
                run.text.1 = end;
            }
            _ => runs.push(Run {
                x,
                w: c.w,
                cells: c.cells,
                text: (begin, end),
                ..original
            }),
        }
        x += c.w;
    }
    if moved.iter().all(|&(old, new, _)| old == new) {
        return Some(moved);
    }
    // The body is a permutation of the same bytes. Margin ranges address the suffix after it.
    if let Some(first) = row.margin.as_deref().and_then(|runs| runs.first()) {
        debug_assert_eq!(text.len(), first.text.0 as usize);
        text.push_str(&row.text[first.text.0 as usize..]);
    }
    row.text = text.into_boxed_str();
    row.runs = runs.into_boxed_slice();
    row.map.stops = moved_stops(&row.map.stops, &moved, grid);
    Some(moved)
}

/// Split multi-cell buffer stops with one byte per cell so each follows its cluster.
fn moved_stops(stops: &[MapStop], moved: &[(u32, u32, u32)], grid: Advance) -> Box<[MapStop]> {
    let new_x = |old: u32| moved.iter().find(|&&(x, _, w)| x <= old && old < x + w.max(1));
    let mut out: Vec<MapStop> = Vec::with_capacity(stops.len());
    for stop in stops {
        let linear = stop.bytes == stop.cells && stop.cells > 1;
        match stop.target {
            HitTarget::Pos(first) if linear => {
                let col = grid.col_at(stop.x);
                let on_grid = grid.span(col, u32::from(stop.cells)) == (stop.x, stop.w);
                for k in 0..u32::from(stop.cells) {
                    let old = if on_grid {
                        grid.col_x(col + k)
                    } else {
                        stop.x + stop.w * k / u32::from(stop.cells)
                    };
                    let Some(&(_, x, w)) = new_x(old) else {
                        continue;
                    };
                    out.push(MapStop {
                        x,
                        w,
                        cells: 1,
                        bytes: 1,
                        target: HitTarget::Pos(first + k as usize),
                    });
                }
            }
            _ => {
                let x = new_x(stop.x).map_or(stop.x, |&(_, x, _)| x);
                out.push(MapStop { x, ..*stop });
            }
        }
    }
    out.sort_by_key(|s| s.x);
    out.into_boxed_slice()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_count_as_right_to_left_for_the_neutrals_beside_them() {
        use Class::*;
        // N1: `03 555` after Hebrew is two numbers with a right-to-left blank between, drawn `555 03`.
        let phone = levels(&[R, Neutral, En, En, Neutral, En, En, En]);
        assert_eq!(phone, [1, 1, 2, 2, 1, 2, 2, 2]);
        assert_eq!(visual_order(&phone), [5, 6, 7, 4, 2, 3, 1, 0]);
        // W7 joins European digits to preceding LTR text. Before Arabic digits the space stays RTL.
        assert_eq!(
            levels(&[R, Neutral, L, L, Neutral, En, En]),
            [1, 1, 2, 2, 2, 2, 2]
        );
        assert_eq!(levels(&[R, Neutral, L, Neutral, An]), [1, 1, 2, 1, 2]);
        assert_eq!(levels(&[Al, Neutral, En]), [1, 1, 2]);
    }

    #[test]
    fn a_separator_joins_only_numbers_on_both_sides() {
        use Class::*;
        let sentence = levels(&[R, Neutral, En, Cs]);
        assert_eq!(sentence, [1, 1, 2, 1]);
        assert_eq!(visual_order(&sentence), [3, 2, 1, 0]);
        assert_eq!(
            levels(&[R, Neutral, An, Cs, An]),
            [1, 1, 2, 2, 2],
            "a common one Arabic ones too"
        );
        assert_eq!(
            levels(&[R, Neutral, An, Es, An]),
            [1, 1, 2, 1, 2],
            "a European one only European ones"
        );
        assert_eq!(levels(&[R, Neutral, Et, Et, En]), [1, 1, 2, 2, 2]);
        assert_eq!(levels(&[R, Neutral, En, Et, Neutral, R]), [1, 1, 2, 2, 1, 1]);
    }
}
