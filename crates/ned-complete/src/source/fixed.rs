// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use ned_core::registry::{RegisterError, Registrar};
use ned_core::{CmdError, Cx};

use super::{Candidate, CandidateBatch, CandidateSink, Category, Source, SourceRequest, deliver};

pub struct StaticSource {
    name: String,
    category: Category,
    candidates: Vec<Candidate>,
    choices: bool,
}

impl StaticSource {
    pub fn new(name: impl Into<String>, category: Category, candidates: Vec<Candidate>) -> StaticSource {
        StaticSource {
            name: name.into(),
            category,
            candidates,
            choices: false,
        }
    }

    /// A fixed set of answers. Other static sources can be snapshots of a search, history or processes.
    pub fn choices(name: impl Into<String>, category: Category, candidates: Vec<Candidate>) -> StaticSource {
        StaticSource {
            choices: true,
            ..Self::new(name, category, candidates)
        }
    }
}

impl Source for StaticSource {
    fn name(&self) -> &str {
        &self.name
    }

    fn category(&self) -> Category {
        self.category.clone()
    }

    fn choice_count(&self) -> Option<usize> {
        self.choices.then_some(self.candidates.len())
    }

    /// Keep the table in one batch so frecency sorting sees every candidate.
    fn start(&self, cx: &mut Cx<'_>, _req: SourceRequest, sink: CandidateSink) -> Result<(), CmdError> {
        deliver(cx, sink, CandidateBatch(self.candidates.clone()));
        Ok(())
    }
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
