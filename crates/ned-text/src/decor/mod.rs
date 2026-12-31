// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

pub mod graph;
pub mod kind;
pub mod store;

pub use self::graph::GraphCell;
pub use self::kind::{
    CursorRel, CursorRows, DecorKind, EolStyle, FoldPlaceholder, FringeBitmap, FringeItem, FringeSide,
    Placement, ProseStyle, Reveal, Side, StyledText, VRow, VcsKind,
};
pub use self::store::{
    DecorFilter, DecorIter, DecorLayer, DecorScope, DecorStore, Decoration, NamespaceRanks,
};
