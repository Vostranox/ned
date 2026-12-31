// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Compilation buffers, terminal links, checkers and grep exports share the locus error rules.

pub mod builtin;
pub mod columns;
pub mod dirstack;
pub mod engine;
pub mod rule;

pub use dirstack::DirChange;
pub use engine::{EndColumn, Locus, LocusParser, LocusSpans, Settled};
pub use rule::{ColumnSource, LocusFace, Origin, Rule, RuleError, RuleId, RuleSet, RuleSpec, Severity};
