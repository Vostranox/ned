// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Pure layout for redisplay on the core thread or CPU pool.
//! [`Doc`] supplies what moves row breaks. [`Paint`] supplies colours and cursors
//! without changing the breaks.

pub mod align;
pub mod block;
pub mod breaks;
pub mod build;
pub mod cache;
mod conv;
pub mod elements;
pub mod fast;
pub mod fold;
pub mod hit;
pub mod motion;
pub mod params;
pub mod rowindex;
pub mod rows;
pub mod screen_text;
pub mod scroll;
pub mod view;

pub use align::{Chunk, Fillers, align, chunks_from_hunks};
pub use block::{BlockInfo, BlockRow};
pub use build::eol::{TagWidth, tag_width};
pub use build::gutter::{GutterStyles, LineNumbers, NumberMode};
pub use build::marks::{Blank, Whitespace, WhitespaceStyles, line_blanks};
pub use build::virt::virtual_rows;
pub use build::{Margins, Paint, PaintStyles, StyleMerge, StyleSpan, TopWins, ViewRows};
pub use cache::LayoutStore;
pub use fold::FoldSpan;
pub use motion::VisualMove;
pub use params::{LayoutParams, SizeTable, WrapMarks, WrapMode};
pub use rows::{CursorRow, RowMove, RowPaint, RowSpot, Spot};
pub use screen_text::screen_text;
pub use scroll::{CONTEXT_ROWS, PageScroll, RecenterAt, ScrollPolicy};
pub use view::{DecorSource, DecorVisit, Doc, StoreDecor, Top, ViewLayout};
