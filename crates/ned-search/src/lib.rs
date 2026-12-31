// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Editor-independent buffer and file search and compiler message parsing.
//! Parallel searches and budgeted walks share [`ned_base::CpuBudget`].

pub mod buffer;
pub mod grep;
pub mod locus;
pub mod regex;
pub mod walk;
