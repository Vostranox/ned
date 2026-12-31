// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Narrow bars shorten directories first and try compact activities before hiding them.

use std::ops::Range;

use ned_display::{Advance, scaled_class};

use super::*;

const ELLIPSIS: &str = "…";
const PROCESS_PREFIX_CELLS: u32 = 8;

#[derive(Clone, Copy, Debug)]
pub(super) struct Placed {
    pub(super) style: StyleId,
    pub(super) flags: RunFlags,
    pub(super) cells: u16,
    pub(super) w: u32,
    pub(super) advance: Advance,
}

impl Placed {
    /// Return the prefix that fits in `room` pixels and its byte length.
    pub(super) fn clipped(self, text: &str, room: u32) -> Option<(Placed, usize)> {
        let fit = self.advance.cols_in(room);
        let (mut cells, mut end) = (0, 0);
        for cluster in text.graphemes(true) {
            let width = u32::from(cluster_cells(cluster));
            if cells + width > fit {
                break;
            }
            cells += width;
            end += cluster.len();
        }
        if end == 0 {
            return None;
        }
        let flags = if text[..end].is_ascii() {
            self.flags | RunFlags::ASCII
        } else {
            self.flags
        };
        let clipped = Placed {
            flags,
            cells: u16::try_from(cells).unwrap_or(u16::MAX),
            w: self.advance.col_x(cells),
            ..self
        };
        Some((clipped, end))
    }

    /// Return the ellipsized suffix and its starting byte in the original text.
    fn shortened(self, text: &str, room: u32) -> Option<(Placed, usize)> {
        let ellipsis = u32::from(cluster_cells(ELLIPSIS));
        let fit = self.advance.cols_in(room).checked_sub(ellipsis)?;
        let (mut cells, mut start) = (0, text.len());
        for cluster in text.graphemes(true).rev() {
            let width = u32::from(cluster_cells(cluster));
            if cells + width > fit {
                break;
            }
            cells += width;
            start -= cluster.len();
        }
        let cells = cells + ellipsis;
        let shortened = Placed {
            flags: self.flags.difference(RunFlags::ASCII),
            cells: u16::try_from(cells).unwrap_or(u16::MAX),
            w: self.advance.col_x(cells),
            ..self
        };
        Some((shortened, start))
    }
}

/// Return the shortened bit and the index of the first whole bit to keep.
/// `(None, dir.end)` omits the directory.
fn shortened_dir(
    bits: &[Bit],
    placed: &[Placed],
    dir: Range<usize>,
    mut room: u32,
) -> (Option<(Bit, Placed)>, usize) {
    let mut from = dir.end;
    while from > dir.start && placed[from - 1].w <= room {
        from -= 1;
        room -= placed[from].w;
    }
    if from == dir.start {
        return (None, from);
    }
    let cut = from - 1;
    let Bit::Text { text, stack, seg, .. } = &bits[cut] else {
        return (None, dir.end);
    };
    match placed[cut].shortened(text, room) {
        // Omit a lone ellipsis followed only by blanks.
        Some((p, start)) if !text[start..].trim().is_empty() || from < dir.end => {
            let bit = Bit::Text {
                text: format!("{ELLIPSIS}{}", &text[start..]),
                stack: stack.clone(),
                seg: *seg,
                elide: false,
            };
            (Some((bit, p)), from)
        }
        _ => (None, dir.end),
    }
}

/// Share a crowded bar with the process label. Keep its first few cells and the spinner or retry hint.
fn process_room(groups: &Groups, placed: &Placements, end: usize, width_px: u32) -> Option<u32> {
    let mut fixed = 0;
    let mut command = None;
    for (bit, size) in groups.right[..end].iter().zip(&placed.right) {
        if matches!(bit, Bit::Text { elide: true, .. }) {
            command.get_or_insert(size);
        } else {
            fixed += size.w;
        }
    }
    let command = command?;
    let prefix = command.advance.col_x(PROCESS_PREFIX_CELLS);
    Some((fixed + command.w).min((width_px / 2).max(fixed + prefix)))
}

/// Remove whole tabs, farthest from the current one first. The gaps between
/// tabs have their own segment. Marks and status tags belong to their tab.
fn compact_tabs(groups: &Groups, bits: &mut Vec<Bit>, sizes: &mut Vec<Placed>, room: u32) {
    let Some(current) = groups.current_tab else { return };
    let mut tabs: Vec<(usize, Range<usize>)> = Vec::new();
    for (at, bit) in bits.iter().enumerate() {
        let Some(Target::Tab(i) | Target::TabMark(i, _)) =
            seg_of(bit).and_then(|id| groups.targets.get(usize::from(id)))
        else {
            continue;
        };
        if let Some((_, range)) = tabs.last_mut().filter(|(last, _)| last == i) {
            range.end = at + 1;
        } else {
            tabs.push((*i, at..at + 1));
        }
    }
    let Some(selected) = tabs.iter().position(|(i, _)| *i == current) else {
        return;
    };
    let width = |range: Range<usize>| sizes[range].iter().map(|p| p.w).sum::<u32>();
    let mut total = width(0..sizes.len());
    let (mut first, mut last) = (0, tabs.len() - 1);
    // The bar's leading pad is one cell in its base style.
    let Bit::Text { stack, .. } = &bits[0] else { return };
    let dots = text_bit(ELLIPSIS, stack, &[], None);
    let size = Placed {
        flags: sizes[0].flags.difference(RunFlags::ASCII),
        ..sizes[0]
    };
    while first < last && total > room {
        if selected - first >= last - selected {
            if first == 0 {
                total += size.w;
            }
            total -= width(tabs[first].1.start..tabs[first + 1].1.start);
            first += 1;
        } else {
            if last == tabs.len() - 1 {
                total += size.w;
            }
            total -= width(tabs[last - 1].1.end..tabs[last].1.end);
            last -= 1;
        }
    }
    let cuts = [
        tabs[last].1.end..tabs[tabs.len() - 1].1.end,
        tabs[0].1.start..tabs[first].1.start,
    ];
    for cut in cuts.into_iter().filter(|cut| !cut.is_empty()) {
        bits.splice(cut.clone(), [dots.clone()]);
        sizes.splice(cut, [size]);
    }
}

/// Once the directory and visit hint are gone, shorten the tab strip before the title.
fn compact_title(groups: &Groups, placed: &Placements, room: u32) -> (Vec<Bit>, Vec<Placed>) {
    let mut bits = Vec::new();
    let mut sizes = Vec::new();
    let mut blob = false;
    for (i, bit) in groups.left.iter().enumerate() {
        if groups.dir.as_ref().is_some_and(|dir| dir.contains(&i)) {
            continue;
        }
        if let Some(Target::Segment(name)) = seg_of(bit).and_then(|id| groups.targets.get(usize::from(id)))
            && &**name == "blob"
        {
            blob = true;
            // The preceding gap belongs to the visit hint.
            if bits.last().is_some_and(|b| seg_of(b).is_none()) {
                bits.pop();
                sizes.pop();
            }
            continue;
        }
        bits.push(bit.clone());
        sizes.push(placed.left[i]);
    }
    compact_tabs(groups, &mut bits, &mut sizes, room);
    let width = sizes.iter().map(|p| p.w).sum::<u32>();
    if width > room
        && let Some(i) = bits.iter().position(|bit| {
            matches!(seg_of(bit).and_then(|id| groups.targets.get(usize::from(id))),
                Some(Target::Segment(name)) if &**name == "file")
        })
        && let Bit::Text { text, .. } = &mut bits[i]
    {
        let space = sizes[i].w.saturating_sub(width - room);
        // Keep a recognizable prefix and the extension. Very short titles
        // and revision labels need the available space for the suffix.
        let p = sizes[i];
        let prefix = (!blob && p.advance.cols_in(space) >= 16)
            .then(|| p.clipped(text, space / 2))
            .flatten();
        let (cells, start) = prefix.map_or((0, 0), |(p, end)| (p.cells, end));
        let rest = space.saturating_sub(p.advance.col_x(u32::from(cells)));
        if let Some((mut size, from)) = p.shortened(text, rest) {
            text.replace_range(start..from, ELLIPSIS);
            size.cells = size.cells.saturating_add(cells);
            size.w = size.advance.col_x(u32::from(size.cells));
            sizes[i] = size;
        } else {
            bits.remove(i);
            sizes.remove(i);
        }
    }
    (bits, sizes)
}

/// When even the first context item would disappear, shorten its process label. Leave the
/// measured groups intact so that a wider frame can immediately show the full label again.
fn fit_process(
    ed: &mut Editor,
    groups: &Groups,
    placed: &Placements,
    context: Range<usize>,
    room: u32,
    metrics: &MetricsTable,
) -> Option<(Vec<Bit>, Vec<Placed>)> {
    let end = context.end;
    let process = |bit: &Bit| matches!(bit, Bit::Text { elide: true, .. });
    let mut label = groups.right[..end].iter().position(process)?;
    let mut bits = groups.right[..end].to_vec();
    let mut sizes = placed.right[..end].to_vec();
    // Keep the command ahead of secondary status spans such as an earlier error.
    let mut width = sizes.iter().map(|p| p.w).sum::<u32>();
    let mut last = bits.iter().rposition(process)?;
    while width > room && last > label {
        bits.remove(last);
        width -= sizes.remove(last).w;
        last -= 1;
    }
    if width <= room {
        return Some((bits, sizes));
    }
    // At the smallest widths the mode name itself can crowd out the spinner.
    let prefix = sizes[label]
        .advance
        .col_x(PROCESS_PREFIX_CELLS)
        .min(sizes[label].w);
    if width - sizes[label].w + prefix > room {
        bits.drain(context.start..label);
        width -= sizes.drain(context.start..label).map(|p| p.w).sum::<u32>();
        label = context.start;
        if width <= room {
            return Some((bits, sizes));
        }
    }
    let fixed = width - sizes[label].w;
    let available = room.saturating_sub(fixed);
    if sizes[label].advance.cols_in(available) < 2 {
        // Keep the agent dots and the first non-blank suffix (spinner or retry hint).
        let suffix = (label + 1..bits.len())
            .find(|&i| matches!(&bits[i], Bit::Text { text, .. } if !text.trim().is_empty()))?;
        if sizes[..label].iter().map(|p| p.w).sum::<u32>() + sizes[suffix].w > room {
            return None;
        }
        bits.swap(label, suffix);
        sizes.swap(label, suffix);
        bits.truncate(label + 1);
        sizes.truncate(label + 1);
        return Some((bits, sizes));
    }
    let Bit::Text { text, .. } = &mut bits[label] else {
        return None;
    };
    let p = sizes[label];
    let cells = p.advance.cols_in(available).checked_sub(1)?;
    let (_, kept) = p.clipped(text, p.advance.col_x(cells))?;
    text.truncate(kept);
    text.push_str(ELLIPSIS);
    sizes[label] = measure(ed, text, p.style, metrics);
    Some((bits, sizes))
}

#[derive(Debug, Default)]
pub(super) struct Placements {
    pub(super) left: Vec<Placed>,
    pub(super) right: Vec<Placed>,
    pub(super) activity: Vec<Placed>,
}

#[derive(Clone, Copy)]
pub(super) enum Side {
    Left,
    Right,
    Activity,
}

impl Groups {
    pub(super) fn side(&self, side: Side) -> &[Bit] {
        match side {
            Side::Left => &self.left,
            Side::Right => &self.right,
            Side::Activity => &self.activity,
        }
    }
}

impl Placements {
    pub(super) fn side(&self, side: Side) -> &[Placed] {
        match side {
            Side::Left => &self.left,
            Side::Right => &self.right,
            Side::Activity => &self.activity,
        }
    }
}

pub(super) enum Keep<'a> {
    Nothing,
    /// Reuse requires matching faces, remap and metrics, plus unchanged text for the position.
    Equal(Earlier<'a>),
}

impl Keep<'_> {
    pub(super) fn of(&self, side: Side, i: usize, bit: &Bit, position: &str) -> Option<Placed> {
        let Keep::Equal(earlier) = self else {
            return None;
        };
        let unchanged = earlier.groups.side(side).get(i) == Some(bit)
            && (!matches!(bit, Bit::Position { .. }) || earlier.position == position);
        unchanged
            .then(|| earlier.placed.side(side).get(i).copied())
            .flatten()
    }
}

pub(super) fn lay_out(
    ed: &mut Editor,
    groups: &Groups,
    placed: &Placements,
    position: &str,
    width_px: u32,
    metrics: &MetricsTable,
) -> DisplayRow {
    let width = |placed: &[Placed]| -> u32 { placed.iter().map(|p| p.w).sum() };
    let gap = u32::from(metrics.cell_w);
    let (activity_w, right_w) = (width(&placed.activity), width(&placed.right));
    let activity_gap = if placed.activity.is_empty() { 0 } else { gap };
    // The left padding gives the width of one cell at the bar's scale.
    let cell = placed.left.first().map_or(0, |pad| pad.w);
    let parting = if placed.right.is_empty() && placed.activity.is_empty() {
        0
    } else {
        2 * cell
    };
    let wanted = width(&placed.left) + parting + right_w + activity_gap + activity_w;
    let (head, cut, tail) = match groups.dir.clone().filter(|_| wanted > width_px) {
        Some(dir) => {
            let room = width(&placed.left[dir.clone()]).saturating_sub(wanted - width_px);
            let (cut, tail) = if groups.dir_shortens {
                shortened_dir(&groups.left, &placed.left, dir.clone(), room)
            } else {
                (None, dir.end)
            };
            (dir.start, cut, tail)
        }
        None => (groups.left.len(), None, groups.left.len()),
    };
    let left_w =
        width(&placed.left[..head]) + cut.as_ref().map_or(0, |(_, p)| p.w) + width(&placed.left[tail..]);
    // The first context item follows the agent dots and their separator, if present.
    // Keep the dots together, giving up the outer padding on an exact fit.
    let mut ends = groups.right_ends.iter().copied();
    let dots_end = groups
        .right
        .first()
        .and_then(seg_of)
        .filter(|&i| matches!(groups.targets[usize::from(i)], Target::Agent(_)))
        .and_then(|_| ends.next())
        .unwrap_or(0);
    let dots_w = width(&placed.right[..dots_end]);
    let pad = placed
        .right
        .last()
        .map_or(0, |p| p.w)
        .min(width_px.saturating_sub(dots_w));
    let dots_room = if dots_w > 0 && dots_w <= width_px {
        dots_w + pad
    } else {
        0
    };
    let context = ends.next().filter(|_| wanted > width_px && dots_w <= width_px);
    let reserve = context
        .and_then(|end| process_room(groups, placed, end, width_px))
        .map_or(0, |w| w + pad);
    let left_room = width_px.saturating_sub(parting + reserve);
    let compact = (left_w > left_room).then(|| compact_title(groups, placed, left_room));
    let (left, left_sizes, head, cut, tail) = match &compact {
        Some((bits, sizes)) => (&bits[..], &sizes[..], bits.len(), None, bits.len()),
        None => (&groups.left[..], &placed.left[..], head, cut, tail),
    };
    let left_w = if compact.is_some() {
        width(left_sizes).min(left_room)
    } else {
        left_w.min(width_px)
    };
    let fits_activity =
        |w| left_w + parting + w + reserve <= width_px && (dots_room == 0 || dots_room + w + gap <= width_px);
    let compact_sizes;
    let (activity_bits, activity_placed, activity_w) = if !fits_activity(activity_w)
        && let Some(bits) = &groups.compact_activity
    {
        compact_sizes = bits
            .iter()
            .map(|bit| place(ed, bit, &groups.remap, position, metrics))
            .collect::<Vec<_>>();
        (bits, &compact_sizes, width(&compact_sizes))
    } else {
        (&groups.activity, &placed.activity, activity_w)
    };
    let activity = !activity_placed.is_empty() && fits_activity(activity_w);
    let shown_activity_w = if activity { activity_w + gap } else { 0 };
    let room = width_px
        .saturating_sub(left_w + parting + shown_activity_w)
        .max(dots_room);
    // Reserve the trailing padding even when dropping whole items from the right.
    let right_end = if right_w <= room {
        groups.right.len()
    } else {
        groups
            .right_ends
            .iter()
            .rev()
            .copied()
            .find(|&end| width(&placed.right[..end]) + pad <= room)
            .unwrap_or(0)
    };
    let shortened = if right_end == dots_end
        && let Some(end) = context
    {
        let start = if dots_end == 0 { 0 } else { dots_end + 1 };
        fit_process(ed, groups, placed, start..end, room.saturating_sub(pad), metrics)
    } else {
        None
    };
    let (right, sizes) = match &shortened {
        Some((bits, sizes)) => (&bits[..], &sizes[..]),
        None => (&groups.right[..right_end], &placed.right[..right_end]),
    };
    let right_at = if right_end == groups.right.len() {
        width_px.saturating_sub(shown_activity_w + right_w)
    } else {
        width_px.saturating_sub(shown_activity_w + pad + width(sizes))
    };
    // Count bytes and bits up front to allocate the row text and runs once.
    let bits = (left[..head].iter())
        .chain(cut.as_ref().map(|(bit, _)| bit))
        .chain(&left[tail..])
        .chain(right)
        .chain(if activity { &activity_bits[..] } else { &[] });
    let (len, count) = bits.fold((0, 0), |(len, count), bit| {
        (len + bit_text(bit, position).len(), count + 1)
    });
    let mut text = String::with_capacity(len);
    let mut runs: Vec<Run> = Vec::with_capacity(count);
    let mut stops: Vec<MapStop> = Vec::new();
    let mut put = |bits: &[Bit], placed: &[Placed], mut x: u32, limit: u32| -> u32 {
        for (bit, &p) in bits.iter().zip(placed) {
            let room = limit.saturating_sub(x);
            let whole = bit_text(bit, position);
            let (p, shown, crosses) = if p.w <= room {
                (p, whole, false)
            } else {
                match p.clipped(whole, room) {
                    Some((clipped, end)) => (clipped, &whole[..end], true),
                    None => break,
                }
            };
            let start = u32::try_from(text.len()).unwrap_or(u32::MAX);
            text.push_str(shown);
            let end = u32::try_from(text.len()).unwrap_or(u32::MAX);
            match runs.last_mut() {
                Some(last)
                    if last.style == p.style
                        && last.flags == p.flags
                        && last.text.1 == start
                        && last.x + last.w == x =>
                {
                    last.text.1 = end;
                    last.w += p.w;
                    last.cells = last.cells.saturating_add(p.cells);
                }
                _ => runs.push(Run {
                    x,
                    w: p.w,
                    cells: p.cells,
                    text: (start, end),
                    style: p.style,
                    fg: None,
                    bg: None,
                    flags: p.flags,
                    marks: StyleId::DEFAULT,
                }),
            }
            if groups.clickable {
                let target = seg_of(bit)
                    .filter(|&i| groups.pressable(i))
                    .map_or(HitTarget::None, |i| Groups::hit(&groups.targets, i));
                // A gap between the groups has no action, including just left of the first dot.
                let previous_end = stops.last().map_or(0, |stop| stop.x + stop.w);
                if previous_end < x {
                    stops.push(MapStop {
                        x: previous_end,
                        w: x - previous_end,
                        cells: 0,
                        bytes: 0,
                        target: HitTarget::None,
                    });
                }
                match stops.last_mut() {
                    Some(last) if last.target == target && last.x + last.w == x => {
                        last.w += p.w;
                        last.cells = last.cells.saturating_add(p.cells);
                    }
                    _ => stops.push(MapStop {
                        x,
                        w: p.w,
                        cells: p.cells,
                        bytes: 0,
                        target,
                    }),
                }
            }
            x += p.w;
            if crosses {
                break;
            }
        }
        x
    };
    let left_w = if dots_room > 0 {
        left_w.min(right_at.saturating_sub(parting))
    } else {
        left_w
    };
    let mut x = put(&left[..head], &left_sizes[..head], 0, left_w);
    if let Some((bit, p)) = &cut {
        x = put(std::slice::from_ref(bit), std::slice::from_ref(p), x, left_w);
    }
    put(&left[tail..], &left_sizes[tail..], x, left_w);
    put(right, sizes, right_at, width_px);
    if activity {
        put(activity_bits, activity_placed, width_px - activity_w, width_px);
    }
    let mut row = DisplayRow::new(
        RowKind::ModeLine,
        metrics.cell_h,
        baseline(groups.text_pct, metrics),
    );
    row.text = text.into_boxed_str();
    row.runs = runs.into_boxed_slice();
    row.map = RowMap {
        stops: stops.into_boxed_slice(),
        end: None,
        grid: None,
    };
    row.extend = Some(face::realize(ed, &[groups.outer], &groups.remap));
    row.sealed()
}

pub(super) fn place_all(
    ed: &mut Editor,
    groups: &Groups,
    keep: &Keep<'_>,
    position: &str,
    metrics: &MetricsTable,
) -> Placements {
    let mut side = |side: Side| -> Vec<Placed> {
        groups
            .side(side)
            .iter()
            .enumerate()
            .map(|(i, bit)| {
                keep.of(side, i, bit, position)
                    .unwrap_or_else(|| place(ed, bit, &groups.remap, position, metrics))
            })
            .collect()
    };
    Placements {
        left: side(Side::Left),
        right: side(Side::Right),
        activity: side(Side::Activity),
    }
}

pub(super) fn place_positions(
    ed: &mut Editor,
    groups: &Groups,
    placed: &mut Placements,
    position: &str,
    metrics: &MetricsTable,
) {
    for (bits, placed) in [
        (&groups.left, &mut placed.left),
        (&groups.right, &mut placed.right),
        (&groups.activity, &mut placed.activity),
    ] {
        for (bit, placed) in bits.iter().zip(placed.iter_mut()) {
            if matches!(bit, Bit::Position { .. }) {
                *placed = place(ed, bit, &groups.remap, position, metrics);
            }
        }
    }
}

pub(super) fn place(
    ed: &mut Editor,
    bit: &Bit,
    remap: &FaceRemap,
    position: &str,
    metrics: &MetricsTable,
) -> Placed {
    let (Bit::Text { stack, .. } | Bit::Position { stack, .. }) = bit;
    let style = face::realize(ed, stack, remap);
    measure(ed, bit_text(bit, position), style, metrics)
}

pub(super) fn measure(ed: &mut Editor, text: &str, style: StyleId, metrics: &MetricsTable) -> Placed {
    // Measurement and clipping must agree. Only printable ASCII can skip cluster width checks.
    let cells: u32 = if text.bytes().all(|b| (0x20..0x7f).contains(&b)) {
        u32::try_from(text.len()).unwrap_or(u32::MAX)
    } else {
        text.graphemes(true)
            .map(|cluster| u32::from(cluster_cells(cluster)))
            .sum()
    };
    let pct = face::realizer(ed).style(style).map_or(100, |s| s.size_pct);
    let advance = metrics.size(pct).grid();
    let flags = if text.is_ascii() {
        RunFlags::ASCII
    } else {
        RunFlags::empty()
    };
    Placed {
        cells: u16::try_from(cells).unwrap_or(u16::MAX),
        w: advance.col_x(cells),
        style,
        flags,
        advance,
    }
}

/// Align the middle of the scaled text with the middle of the frame's text.
pub(super) fn baseline(pct: u16, metrics: &MetricsTable) -> u16 {
    if pct == 100 {
        return metrics.baseline;
    }
    let (frame, text) = (metrics.size(100), metrics.size(scaled_class(100, pct)));
    let middle = i32::from(metrics.baseline) + (i32::from(frame.descent) - i32::from(frame.ascent)) / 2;
    let baseline = middle + (i32::from(text.ascent) - i32::from(text.descent)) / 2;
    u16::try_from(baseline.clamp(0, i32::from(metrics.cell_h))).unwrap_or(metrics.baseline)
}
