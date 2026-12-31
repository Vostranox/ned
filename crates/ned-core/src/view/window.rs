// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The window tree of a tab. Leaves are views and splits divide their space along an axis by shares.
//! Each split has at least two children. Child splits must use the other axis.

use std::sync::Arc;

use ned_base::ViewId;
use smallvec::SmallVec;

use crate::option::{OptType, OptValue};
use crate::registry::{RegisterError, Registrar};
use crate::value::Value;

crate::declare_options! {
    /// Columns a window needs before display splits it side by side (160: a full-width window of most
    /// frames). `window.split_direction = "auto"` reads it.
    pub SPLIT_WIDTH_THRESHOLD: u32 = "window.split_width_threshold", default 160, scopes GLOBAL,
        type OptType::Int { min: 0, max: 100_000 };
    /// Rows a window needs before display splits it vertically (160 means never on an ordinary frame).
    /// `window.split_direction = "auto"` reads it.
    pub SPLIT_HEIGHT_THRESHOLD: u32 = "window.split_height_threshold", default 160, scopes GLOBAL,
        type OptType::Int { min: 0, max: 100_000 };
    /// The most main windows displays split a tab into (side windows and the bottom popup do not count, but a
    /// list there counts its own window for what it opens). Once the tab has that many, a buffer shown in
    /// another window (`list.preview`, a jump to another window, the display actions `other`, `below` and
    /// `right`) goes to a window the tab has, one that shows it already or else the least recently used one,
    /// instead of a new window: after a split of your own, previews go to the other window, and from a list
    /// in the popup beside one window, to that window. Your own splits (`\[window.split_below]`, `\[window.split_right]`) are not limited.
    /// The default, 2, allows one split.
    pub SPLIT_MAX_WINDOWS: u32 = "window.split_max_windows", default 2, scopes GLOBAL,
        type OptType::Int { min: 1, max: 100 }, example 3;
    /// Which way display splits a window: `auto` by its size (below when it has
    /// `window.split_height_threshold` rows, else beside when it has `window.split_width_threshold` columns,
    /// else below when it is the tab's only window); `right` beside it, the new window on the right, and
    /// `below` under it, whatever the thresholds say, each the other way when the window is too small to
    /// split so.
    pub SPLIT_DIRECTION: SplitDirection = "window.split_direction", default SplitDirection::Auto,
        scopes GLOBAL, example SplitDirection::Below;
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SplitDirection {
    #[default]
    Auto,
    Right,
    Below,
}

impl SplitDirection {
    pub fn name(self) -> &'static str {
        match self {
            SplitDirection::Auto => "auto",
            SplitDirection::Right => "right",
            SplitDirection::Below => "below",
        }
    }
}

impl OptValue for SplitDirection {
    fn from_value(v: &Value) -> Option<Self> {
        match v.as_str()? {
            "auto" => Some(SplitDirection::Auto),
            "right" => Some(SplitDirection::Right),
            "below" => Some(SplitDirection::Below),
            _ => None,
        }
    }

    fn to_value(&self) -> Value {
        Value::from(self.name())
    }

    fn opt_type() -> OptType {
        OptType::Enum(Arc::from(
            [SplitDirection::Auto, SplitDirection::Right, SplitDirection::Below].map(|d| Arc::from(d.name())),
        ))
    }
}

/// A window needs at least one body row after a split or resize. The frame owns the mode line.
pub const MIN_ROWS: u32 = 1;

pub const MIN_COLS: u32 = 4;

pub fn least(axis: Axis) -> u32 {
    match axis {
        Axis::Vertical => MIN_ROWS,
        Axis::Horizontal => MIN_COLS,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum Axis {
    /// Side by side.
    Horizontal,
    /// Stacked.
    Vertical,
}

impl Axis {
    pub fn flipped(self) -> Axis {
        match self {
            Axis::Horizontal => Axis::Vertical,
            Axis::Vertical => Axis::Horizontal,
        }
    }
}

/// A rectangle in cells of the frame's default size.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct CellRect {
    pub col: u32,
    pub row: u32,
    pub cols: u32,
    pub rows: u32,
}

impl CellRect {
    pub fn span(&self, axis: Axis) -> u32 {
        match axis {
            Axis::Horizontal => self.cols,
            Axis::Vertical => self.rows,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum WindowTree {
    Leaf(ViewId),
    Split {
        axis: Axis,
        /// The children and their shares.
        children: Vec<(WindowTree, f32)>,
    },
}

impl WindowTree {
    pub fn views(&self) -> Vec<ViewId> {
        let mut out = Vec::new();
        self.collect(&mut out);
        out
    }

    fn collect(&self, out: &mut Vec<ViewId>) {
        match self {
            WindowTree::Leaf(v) => out.push(*v),
            WindowTree::Split { children, .. } => children.iter().for_each(|(c, _)| c.collect(out)),
        }
    }

    pub fn contains(&self, view: ViewId) -> bool {
        match self {
            WindowTree::Leaf(v) => *v == view,
            WindowTree::Split { children, .. } => children.iter().any(|(c, _)| c.contains(view)),
        }
    }

    pub fn all(&self, f: &mut impl FnMut(ViewId) -> bool) -> bool {
        match self {
            WindowTree::Leaf(v) => f(*v),
            WindowTree::Split { children, .. } => children.iter().all(|(c, _)| c.all(f)),
        }
    }

    pub fn full_width(&self, view: ViewId) -> bool {
        match self {
            WindowTree::Leaf(v) => *v == view,
            WindowTree::Split { axis, children } => {
                let stacked = *axis == Axis::Vertical || children.len() == 1;
                stacked && children.iter().any(|(c, _)| c.full_width(view))
            }
        }
    }

    pub fn first(&self) -> ViewId {
        match self {
            WindowTree::Leaf(v) => *v,
            WindowTree::Split { children, .. } => {
                children.first().map_or_else(ViewId::default, |(c, _)| c.first())
            }
        }
    }

    pub fn count(&self) -> usize {
        match self {
            WindowTree::Leaf(_) => 1,
            WindowTree::Split { children, .. } => children.iter().map(|(c, _)| c.count()).sum(),
        }
    }

    pub fn cycle(&self, view: ViewId, steps: i64) -> Option<ViewId> {
        let views = self.views();
        let at = views.iter().position(|v| *v == view)?;
        let len = i64::try_from(views.len()).ok()?;
        // Reduced first, so no count overflows the sum.
        let index = (i64::try_from(at).ok()? + steps.rem_euclid(len)).rem_euclid(len);
        views.get(usize::try_from(index).ok()?).copied()
    }

    pub fn split(&mut self, at: ViewId, new: ViewId, axis: Axis, after: bool, share: f32) -> bool {
        let share = share.clamp(0.05, 0.95);
        let pair = |old_share: f32| -> [(WindowTree, f32); 2] {
            let old = (WindowTree::Leaf(at), old_share * (1.0 - share));
            let added = (WindowTree::Leaf(new), old_share * share);
            if after { [old, added] } else { [added, old] }
        };
        match self {
            WindowTree::Leaf(v) if *v == at => {
                *self = WindowTree::Split {
                    axis,
                    children: pair(1.0).into(),
                };
                true
            }
            WindowTree::Leaf(_) => false,
            WindowTree::Split { axis: own, children } => {
                let leaf = children
                    .iter()
                    .position(|(c, _)| matches!(c, WindowTree::Leaf(v) if *v == at));
                match leaf {
                    Some(i) if *own == axis => {
                        let old_share = children[i].1;
                        children.splice(i..=i, pair(old_share));
                        true
                    }
                    Some(i) => {
                        children[i].0 = WindowTree::Split {
                            axis,
                            children: pair(1.0).into(),
                        };
                        true
                    }
                    None => children
                        .iter_mut()
                        .any(|(c, _)| c.split(at, new, axis, after, share)),
                }
            }
        }
    }

    pub fn split_root(&mut self, new: ViewId, axis: Axis, after: bool, share: f32) {
        self.divide_root(new, axis, after, share.clamp(0.05, 0.95));
    }

    fn divide_root(&mut self, new: ViewId, axis: Axis, after: bool, share: f32) {
        let old = std::mem::replace(self, WindowTree::Leaf(new));
        let pair = [(old, 1.0 - share), (WindowTree::Leaf(new), share)];
        let children = if after {
            Vec::from(pair)
        } else {
            pair.into_iter().rev().collect()
        };
        *self = WindowTree::Split { axis, children };
        self.normalize();
    }

    /// The windows that inherit a removed leaf's area, and how to divide that area on return.
    pub(crate) fn split_position(&self, view: ViewId) -> Option<(Vec<ViewId>, Axis, bool, f32)> {
        let Self::Split { axis, children } = self else {
            return None;
        };
        let index = children.iter().position(|(child, _)| child.contains(view))?;
        let (child, share) = &children[index];
        if !matches!(child, Self::Leaf(_)) {
            return child.split_position(view);
        }
        let heir = if index == 0 { 1 } else { index - 1 };
        let (neighbour, other_share) = children.get(heir)?;
        let total = share + other_share;
        Some((
            neighbour.views(),
            *axis,
            index != 0,
            if total > 0.0 { share / total } else { 0.5 },
        ))
    }

    /// Re-splits the area inherited by `heirs`. Collapsing a split can flatten the heir's
    /// children into their grandparent, so the area can span several consecutive children.
    pub(crate) fn split_around(
        &mut self,
        heirs: &[ViewId],
        new: ViewId,
        axis: Axis,
        after: bool,
        share: f32,
    ) -> bool {
        if self.views() == heirs {
            self.divide_root(new, axis, after, share);
            return true;
        }
        let Self::Split { axis: own, children } = self else {
            return false;
        };
        let Some(first) = heirs.first() else { return false };
        let Some(start) = children.iter().position(|(c, _)| c.contains(*first)) else {
            return false;
        };
        if children[start].0.split_around(heirs, new, axis, after, share) {
            self.normalize();
            return true;
        }
        let mut remaining = heirs;
        for end in start..children.len() {
            let leaves = children[end].0.views();
            let Some(rest) = remaining.strip_prefix(leaves.as_slice()) else {
                break;
            };
            remaining = rest;
            if remaining.is_empty() {
                let group: Vec<_> = children.drain(start..=end).collect();
                let total = group.iter().map(|(_, weight)| weight).sum();
                let mut area = Self::Split {
                    axis: *own,
                    children: group,
                };
                area.divide_root(new, axis, after, share);
                children.insert(start, (area, total));
                self.normalize();
                return true;
            }
        }
        false
    }

    /// The preceding sibling inherits the space, or the next sibling if the first window closes.
    pub fn remove(&mut self, view: ViewId) -> bool {
        let WindowTree::Split { children, .. } = self else {
            return false;
        };
        if let Some(i) = children
            .iter()
            .position(|(c, _)| matches!(c, WindowTree::Leaf(v) if *v == view))
        {
            let (_, share) = children.remove(i);
            let heir = i.saturating_sub(1).min(children.len().saturating_sub(1));
            if let Some((_, heir_share)) = children.get_mut(heir) {
                *heir_share += share;
            }
            self.normalize();
            return true;
        }
        let removed = children.iter_mut().any(|(c, _)| c.remove(view));
        if removed {
            self.normalize();
        }
        removed
    }

    pub fn replace(&mut self, old: ViewId, new: ViewId) -> bool {
        match self {
            WindowTree::Leaf(v) if *v == old => {
                *v = new;
                true
            }
            WindowTree::Leaf(_) => false,
            WindowTree::Split { children, .. } => children.iter_mut().any(|(c, _)| c.replace(old, new)),
        }
    }

    pub fn swap(&mut self, a: ViewId, b: ViewId) -> bool {
        if a == b || !self.contains(a) || !self.contains(b) {
            return false;
        }
        self.for_each_leaf(&mut |v| {
            if *v == a {
                *v = b;
            } else if *v == b {
                *v = a;
            }
        });
        true
    }

    pub fn balance(&mut self) {
        if let WindowTree::Split { children, .. } = self {
            for (child, share) in children.iter_mut() {
                *share = 1.0;
                child.balance();
            }
        }
    }

    /// Rotates clockwise.
    pub fn rotate(&mut self) {
        if let WindowTree::Split { axis, children } = self {
            *axis = axis.flipped();
            if *axis == Axis::Horizontal {
                children.reverse();
            }
            for (child, _) in children.iter_mut() {
                child.rotate();
            }
        }
    }

    pub fn layout(&self, area: CellRect) -> Vec<(ViewId, CellRect)> {
        let mut out = Vec::new();
        self.place(area, &mut out);
        out
    }

    fn place(&self, area: CellRect, out: &mut Vec<(ViewId, CellRect)>) {
        match self {
            WindowTree::Leaf(view) => out.push((*view, area)),
            WindowTree::Split { axis, children } => {
                for ((child, _), cells) in children.iter().zip(split_areas(*axis, children, area)) {
                    child.place(cells, out);
                }
            }
        }
    }

    /// Try the innermost split first. Trade with the next sibling, or the previous one for the last child.
    pub fn resize(&mut self, view: ViewId, axis: Axis, delta: i32, area: CellRect) -> bool {
        let WindowTree::Split { axis: own, children } = self else {
            return false;
        };
        let Some(i) = children.iter().position(|(c, _)| c.contains(view)) else {
            return false;
        };
        let areas = split_areas(*own, children, area);
        if children[i].0.resize(view, axis, delta, areas[i]) {
            return true;
        }
        if *own != axis || children.len() < 2 {
            return false;
        }
        let j = if i + 1 < children.len() { i + 1 } else { i - 1 };
        let span = area.span(axis).max(1) as f32;
        let total = total_share(children);
        let per_cell = total / span;
        // A squeezed pair may lack room for both minimums. NaN bounds also make `clamp` invalid.
        let lo = children[i].0.min_span(axis) as f32 * per_cell - children[i].1;
        let hi = children[j].1 - children[j].0.min_span(axis) as f32 * per_cell;
        if lo.partial_cmp(&hi).is_none_or(|order| order.is_gt()) {
            return false;
        }
        let grow = (delta as f32 * per_cell).clamp(lo, hi);
        children[i].1 += grow;
        children[j].1 -= grow;
        true
    }

    /// `edge` is a column for horizontal splits and a row for vertical splits. `cross` is on the other axis.
    /// The tree's outer edges are not boundaries, even when a child has zero span.
    pub fn boundary_at(&self, area: CellRect, axis: Axis, edge: u32, cross: u32) -> Option<Boundary> {
        let WindowTree::Split { axis: own, children } = self else {
            return None;
        };
        let from = start(&area, axis);
        if edge <= from || edge - from >= area.span(axis) {
            return None;
        }
        let other = axis.flipped();
        if !(start(&area, other)..start(&area, other) + area.span(other)).contains(&cross) {
            return None;
        }
        let areas = split_areas(*own, children, area);
        if *own == axis {
            let at = areas.iter().position(|a| start(a, axis) + a.span(axis) == edge);
            if let Some(i) = at.filter(|i| i + 1 < children.len()) {
                return Some(Boundary {
                    axis,
                    before: children[i].0.last(),
                    after: children[i + 1].0.first(),
                });
            }
            let (i, inner) = areas
                .iter()
                .enumerate()
                .find(|(_, a)| (start(a, axis) + 1..start(a, axis) + a.span(axis)).contains(&edge))?;
            return children[i].0.boundary_at(*inner, axis, edge, cross);
        }
        let (i, inner) = areas
            .iter()
            .enumerate()
            .find(|(_, a)| (start(a, other)..start(a, other) + a.span(other)).contains(&cross))?;
        children[i].0.boundary_at(*inner, axis, edge, cross)
    }

    /// A child already below its minimum may grow but cannot shrink further.
    pub fn move_boundary(&mut self, boundary: Boundary, to: u32, area: CellRect) -> bool {
        let WindowTree::Split { axis: own, children } = self else {
            return false;
        };
        let areas = split_areas(*own, children, area);
        let holds = |c: &WindowTree| c.contains(boundary.before) || c.contains(boundary.after);
        let Some(i) = children.iter().position(|(c, _)| holds(c)) else {
            return false;
        };
        let pair = i + 1 < children.len()
            && *own == boundary.axis
            && children[i].0.contains(boundary.before)
            && children[i + 1].0.contains(boundary.after);
        if !pair {
            return children[i].0.move_boundary(boundary, to, areas[i]);
        }
        let axis = boundary.axis;
        let total = total_share(children);
        let per_cell = total / area.span(axis).max(1) as f32;
        let (size, next) = (areas[i].span(axis), areas[i + 1].span(axis));
        let least = children[i].0.min_span(axis).min(size);
        let most = (size + next).saturating_sub(children[i + 1].0.min_span(axis).min(next));
        let wanted = to
            .saturating_sub(start(&areas[i], axis))
            .clamp(least, most.max(least));
        if wanted == size || !per_cell.is_finite() || per_cell <= 0.0 {
            return false;
        }
        // Recompute every share from whole cells so rounding moves no other boundary.
        for ((_, share), cells) in children.iter_mut().zip(&areas) {
            *share = cells.span(axis) as f32 * per_cell;
        }
        children[i].1 = wanted as f32 * per_cell;
        children[i + 1].1 = (size + next - wanted) as f32 * per_cell;
        true
    }

    fn last(&self) -> ViewId {
        match self {
            WindowTree::Leaf(v) => *v,
            WindowTree::Split { children, .. } => {
                children.last().map_or_else(ViewId::default, |(c, _)| c.last())
            }
        }
    }

    pub fn min_body_rows(&self) -> u32 {
        self.min_span(Axis::Vertical)
    }

    pub fn min_span(&self, axis: Axis) -> u32 {
        self.min_span_of(axis, least(axis))
    }

    fn min_span_of(&self, axis: Axis, each: u32) -> u32 {
        match self {
            WindowTree::Leaf(_) => each,
            WindowTree::Split { axis: own, children } => {
                let spans = children.iter().map(|(c, _)| c.min_span_of(axis, each));
                if *own == axis {
                    spans.sum()
                } else {
                    spans.max().unwrap_or(0)
                }
            }
        }
    }

    fn for_each_leaf(&mut self, f: &mut impl FnMut(&mut ViewId)) {
        match self {
            WindowTree::Leaf(v) => f(v),
            WindowTree::Split { children, .. } => children.iter_mut().for_each(|(c, _)| c.for_each_leaf(f)),
        }
    }

    fn normalize(&mut self) {
        let WindowTree::Split { axis, children } = self else {
            return;
        };
        let axis = *axis;
        if children.len() == 1 {
            let (only, _) = children.remove(0);
            *self = only;
            return;
        }
        let mut flat = Vec::with_capacity(children.len());
        for (child, share) in children.drain(..) {
            match child {
                WindowTree::Split {
                    axis: inner,
                    children: grand,
                } if inner == axis => {
                    let total = total_share(&grand);
                    for (g, s) in grand {
                        let part = if total > 0.0 { s.max(0.0) / total } else { 0.0 };
                        flat.push((g, share * part));
                    }
                }
                other => flat.push((other, share)),
            }
        }
        *children = flat;
    }
}

/// The adjacent leaves identify the boundary even after other boundaries move.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Boundary {
    pub axis: Axis,
    pub before: ViewId,
    pub after: ViewId,
}

fn start(rect: &CellRect, axis: Axis) -> u32 {
    match axis {
        Axis::Horizontal => rect.col,
        Axis::Vertical => rect.row,
    }
}

/// Redisplay uses the same division into cells. The last child takes the rounding remainder.
pub(crate) fn split_areas(axis: Axis, children: &[(WindowTree, f32)], area: CellRect) -> Vec<CellRect> {
    let span = area.span(axis);
    let mut sizes = shared_sizes(span, children);
    keep_minimums(axis, children, span, &mut sizes);
    let mut start = 0;
    let mut out = Vec::with_capacity(children.len());
    for size in sizes {
        out.push(match axis {
            Axis::Horizontal => CellRect {
                col: area.col + start,
                cols: size,
                ..area
            },
            Axis::Vertical => CellRect {
                row: area.row + start,
                rows: size,
                ..area
            },
        });
        start += size;
    }
    out
}

fn shared_sizes(span: u32, children: &[(WindowTree, f32)]) -> SmallVec<[u32; 4]> {
    let total = total_share(children);
    let mut start = 0;
    let mut sizes = SmallVec::with_capacity(children.len());
    for (i, (_, share)) in children.iter().enumerate() {
        let size = if i + 1 == children.len() {
            span - start
        } else if total > 0.0 {
            ((share.max(0.0) / total) * span as f32).round() as u32
        } else {
            span / children.len().max(1) as u32
        }
        .min(span - start);
        sizes.push(size);
        start += size;
    }
    sizes
}

/// If the minimums won't fit, try one cell per window before falling back to the original shares.
fn keep_minimums(axis: Axis, children: &[(WindowTree, f32)], span: u32, sizes: &mut [u32]) {
    let held = |each: u32| {
        let mins: SmallVec<[u32; 4]> = children.iter().map(|(c, _)| c.min_span_of(axis, each)).collect();
        (mins.iter().sum::<u32>() <= span).then_some(mins)
    };
    let Some(mins) = held(least(axis)).or_else(|| held(1)) else {
        return;
    };
    let min = |k: usize| mins.get(k).copied().unwrap_or(0);
    if (0..sizes.len()).all(|k| sizes[k] >= min(k)) {
        return;
    }
    for i in 0..sizes.len() {
        while sizes[i] < min(i) {
            let spare = |k: usize| sizes[k].saturating_sub(min(k));
            let Some(donor) = (0..sizes.len())
                .filter(|k| spare(*k) > 0)
                .max_by_key(|k| spare(*k))
            else {
                return;
            };
            let moved = (min(i) - sizes[i]).min(spare(donor));
            sizes[donor] -= moved;
            sizes[i] += moved;
        }
    }
}

fn total_share(children: &[(WindowTree, f32)]) -> f32 {
    children.iter().map(|(_, share)| share.max(0.0)).sum()
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)
}

#[cfg(test)]
mod tests {
    use slotmap::SlotMap;

    use super::*;

    fn views(n: usize) -> Vec<ViewId> {
        let mut map: SlotMap<ViewId, ()> = SlotMap::with_key();
        (0..n).map(|_| map.insert(())).collect()
    }

    fn area() -> CellRect {
        CellRect {
            col: 0,
            row: 0,
            cols: 80,
            rows: 24,
        }
    }

    fn rect(col: u32, row: u32, cols: u32, rows: u32) -> CellRect {
        CellRect { col, row, cols, rows }
    }

    #[test]
    fn a_split_across_the_axis_nests_and_removal_collapses_it() {
        let v = views(3);
        let mut tree = WindowTree::Leaf(v[0]);
        tree.split(v[0], v[1], Axis::Horizontal, true, 0.5);
        tree.split(v[1], v[2], Axis::Vertical, true, 0.5);
        assert_eq!(
            tree.layout(area()),
            [
                (v[0], rect(0, 0, 40, 24)),
                (v[1], rect(40, 0, 40, 12)),
                (v[2], rect(40, 12, 40, 12)),
            ]
        );
        assert!(tree.remove(v[1]));
        assert_eq!(tree.views(), [v[0], v[2]]);
        assert!(
            matches!(&tree, WindowTree::Split { axis: Axis::Horizontal, children } if children.len() == 2)
        );
        assert!(tree.remove(v[0]));
        assert_eq!(tree, WindowTree::Leaf(v[2]));
        assert!(!tree.remove(v[2]), "the last window stays");
    }

    #[test]
    fn squeezed_windows_keep_their_minimums_and_refuse_to_resize() {
        let v = views(4);
        let mut tree = WindowTree::Leaf(v[0]);
        tree.split(v[0], v[1], Axis::Vertical, true, 0.5);
        tree.split(v[1], v[2], Axis::Vertical, true, 0.5);
        tree.split(v[2], v[3], Axis::Vertical, true, 0.5);
        let small = rect(0, 0, 80, 8);
        let rows_in =
            |tree: &WindowTree, area| -> Vec<u32> { tree.layout(area).iter().map(|(_, r)| r.rows).collect() };
        assert_eq!(
            rows_in(&tree, small),
            [4, 2, 1, 1],
            "the shares give 4 2 1 1; each window has its row"
        );
        let tiny = rect(0, 0, 80, 5);
        assert_eq!(
            rows_in(&tree, tiny),
            [2, 1, 1, 1],
            "the shares give 3 1 1 0; each window keeps its one row (`window-min-height` 1)"
        );
        assert!(
            !tree.resize(v[3], Axis::Vertical, 1, tiny),
            "no room to keep the minimums"
        );
        assert!(!tree.resize(v[2], Axis::Vertical, -1, tiny));
        if let WindowTree::Split { children, .. } = &mut tree {
            children[0].1 = f32::NAN;
        }
        assert!(
            !tree.resize(v[0], Axis::Vertical, 1, area()),
            "a share that is no number"
        );
    }

    #[test]
    fn cycling_reduces_huge_counts() {
        let v = views(3);
        let mut tree = WindowTree::Leaf(v[0]);
        tree.split(v[0], v[1], Axis::Vertical, true, 0.5);
        tree.split(v[1], v[2], Axis::Vertical, true, 0.5);
        assert_eq!(tree.cycle(v[2], i64::MAX), tree.cycle(v[2], i64::MAX % 3));
        assert_eq!(
            tree.cycle(v[0], i64::MIN),
            tree.cycle(v[0], i64::MIN.rem_euclid(3))
        );
    }

    /// Two columns, the right one stacked: `v0 | v1 / v2`, then `v2` split again side by side.
    fn columns_and_rows() -> (Vec<ViewId>, WindowTree) {
        let v = views(4);
        let mut tree = WindowTree::Leaf(v[0]);
        tree.split(v[0], v[1], Axis::Horizontal, true, 0.5);
        tree.split(v[1], v[2], Axis::Vertical, true, 0.5);
        tree.split(v[2], v[3], Axis::Horizontal, true, 0.5);
        (v, tree)
    }

    #[test]
    fn a_squeezed_split_has_no_outer_divider_and_a_finite_return_share() {
        let v = views(3);
        let leaf = |i: usize| WindowTree::Leaf(v[i]);
        let tree = WindowTree::Split {
            axis: Axis::Horizontal,
            children: vec![(leaf(0), 0.5), (leaf(1), 0.5)],
        };
        let tiny = rect(4, 1, 1, 10);
        assert_eq!(tree.boundary_at(tiny, Axis::Horizontal, 5, 2), None);
        let squeezed = WindowTree::Split {
            axis: Axis::Horizontal,
            children: vec![(leaf(0), 0.0), (leaf(1), 0.0), (leaf(2), 1.0)],
        };
        assert_eq!(squeezed.split_position(v[1]).expect("heir").3, 0.5);
    }

    #[test]
    fn a_dragged_boundary_stops_at_the_windows_minimums() {
        let (v, mut tree) = columns_and_rows();
        let rows_boundary = tree
            .boundary_at(area(), Axis::Vertical, 12, 50)
            .expect("a boundary");
        assert!(tree.move_boundary(rows_boundary, 0, area()));
        assert_eq!(tree.layout(area())[1].1.rows, MIN_ROWS);
        assert!(tree.move_boundary(rows_boundary, 100, area()));
        let cells = tree.layout(area());
        assert_eq!(cells[2].1.rows, MIN_ROWS, "{cells:?}");
        let column = tree
            .boundary_at(area(), Axis::Horizontal, 40, 3)
            .expect("a boundary");
        assert!(tree.move_boundary(column, 79, area()));
        // The two lower-right windows each need their own minimum width.
        assert_eq!(tree.layout(area())[0].1.cols, 80 - 2 * MIN_COLS);
        tree.remove(v[3]);
        let gone = Boundary {
            axis: Axis::Horizontal,
            before: v[2],
            after: v[3],
        };
        assert!(!tree.move_boundary(gone, 60, area()), "no such boundary any more");
    }
}
