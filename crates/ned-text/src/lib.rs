// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The text data model is independent of Lua, Tokio and I/O.
//! Its structures are `Send + Sync` when their payloads are.

pub mod anchor;
pub mod change;
pub mod changelog;
pub mod decor;
pub mod diff;
pub mod interval;
pub mod meta;
pub mod naive;
pub mod select;
pub mod span;
pub mod text;
pub mod txmap;
pub mod undo;

pub use anchor::{Anchor, AnchorTree, Gravity, ReleaseQueue};
pub use change::{Assoc, ChangeSet, ChangeSetBuilder, Edit, PreparedChange};
pub use changelog::ChangeLog;
pub use decor::{
    CursorRel, CursorRows, DecorFilter, DecorIter, DecorKind, DecorLayer, DecorScope, DecorStore, Decoration,
    EolStyle, FoldPlaceholder, FringeBitmap, FringeItem, FringeSide, GraphCell, NamespaceRanks, Placement,
    ProseStyle, Reveal, Side, StyledText, VRow, VcsKind,
};
pub use diff::{MAX_DIFF_LINES, line_diff, line_diff_within};
pub use interval::{IKey, IntervalTree, Keep};
pub use meta::{Eol, TextMeta};
pub use select::{Goal, RegionState, SelSnapshot, Selection, SelectionSet};
pub use span::{Inherit, LiteralColors, Rgba, SpanKeys, SpanOp, SpanPatch, SpanProps, SpanTree, Sticky};
pub use text::{Chunks, Text, TextSlice, bytes_read, cluster_cells, note_read};
pub use txmap::{Point, TxEdit, TxMap};
pub use undo::{
    Committed, HistoryFull, HistoryPolicy, MergeKey, NodeIx, NothingToRedo, Plan, RegionUndoError,
    StateChange, UndoLimits, UndoTree,
};

fn to_u32(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

const _: () = {
    const fn both<T: Send + Sync>() {}
    both::<Text>();
    both::<ChangeSet>();
    both::<ChangeLog>();
    both::<TxMap>();
    both::<AnchorTree>();
    both::<Anchor>();
    both::<ReleaseQueue>();
    both::<IntervalTree<u64>>();
    both::<SpanTree>();
    both::<DecorStore>();
    both::<SelectionSet>();
    both::<UndoTree>();
    both::<Plan>();
};

#[cfg(test)]
mod tests {
    use std::ops::Range;

    use ned_base::Pos;

    use super::*;

    pub(super) fn change(len: usize, edits: &[(Range<Pos>, &str)]) -> ChangeSet {
        let mut b = ChangeSet::builder(len);
        for (at, text) in edits {
            b.replace(at.clone(), text);
        }
        b.build()
    }
}
