// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use ned_core::registry::Feature;

/// Register dependencies before their dependents.
pub const FEATURES: &[&dyn Feature] = &[
    &ned_term::feature::TermFeature,
    &ned_compile::feature::CompileFeature,
    &ned_dir::feature::DirFeature,
    &ned_git_ui::feature::GitFeature,
    &ned_code::feature::CodeFeature,
    &ned_agents::feature::AgentsFeature,
];
