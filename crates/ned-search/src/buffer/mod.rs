// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! In-buffer search over the rope. isearch takes a bounded synchronous step per key
//! and continues on the CPU pool.

pub mod count;
pub mod fancy_lines;
pub mod find;
pub(crate) mod guard;

pub use count::{Count, count, highlight};
pub use find::{Direction, FailMemo, Hit, Match, Progress, Search, SearchError, Searcher, Step, StepLimit};
