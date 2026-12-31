// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::sync::Arc;
use std::time::Duration;

use ned_base::Prio;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::TaskScope;
use ned_core::{CmdError, Cx};

use super::{CandidateSink, Category, Source, SourceRequest};
use crate::session;

/// Runs on the CPU pool. Returning closes the sink.
pub type ProduceFn = Arc<dyn Fn(&SourceRequest, &CandidateSink) + Send + Sync>;

pub type OptionsFn = fn(&[Arc<str>]) -> bool;

pub struct InProcSource {
    name: String,
    category: Category,
    produce: ProduceFn,
    is_async: bool,
    choice_count: Option<usize>,
    debounce: Duration,
    options_enough: Option<OptionsFn>,
}

impl InProcSource {
    pub fn new(
        name: impl Into<String>,
        category: Category,
        produce: ProduceFn,
        is_async: bool,
    ) -> InProcSource {
        InProcSource {
            name: name.into(),
            category,
            produce,
            is_async,
            choice_count: None,
            debounce: session::ASYNC_DEBOUNCE,
            options_enough: None,
        }
    }

    /// A fixed menu whose rows are built on the CPU pool.
    pub fn choices(
        name: impl Into<String>,
        category: Category,
        count: usize,
        produce: ProduceFn,
    ) -> InProcSource {
        InProcSource {
            choice_count: Some(count),
            ..Self::new(name, category, produce, false)
        }
    }

    #[must_use]
    pub fn with_debounce(mut self, debounce: Duration) -> InProcSource {
        self.debounce = debounce;
        self
    }

    #[must_use]
    pub fn with_options_input(mut self, enough: OptionsFn) -> InProcSource {
        self.options_enough = Some(enough);
        self
    }
}

impl Source for InProcSource {
    fn name(&self) -> &str {
        &self.name
    }

    fn category(&self) -> Category {
        self.category.clone()
    }

    fn choice_count(&self) -> Option<usize> {
        self.choice_count
    }

    fn is_async(&self) -> bool {
        self.is_async
    }

    fn debounce(&self) -> Duration {
        self.debounce
    }

    fn runs_on_options(&self, options: &[Arc<str>]) -> bool {
        self.options_enough.is_some_and(|enough| enough(options))
    }

    /// The job owns the sink so cancellation before it starts still closes the stream.
    fn start(&self, cx: &mut Cx<'_>, req: SourceRequest, sink: CandidateSink) -> Result<(), CmdError> {
        let produce = Arc::clone(&self.produce);
        let cancel = req.cancel.clone();
        let job = cx.services().cpu.run(Prio::Interactive, cancel, move |_| {
            produce(&req, &sink);
            sink.close();
        });
        cx.spawn(TaskScope::Detached, "complete.inproc", move |_| {
            Box::pin(async move {
                // On cancellation the session has moved on. Awaiting the job also propagates panics.
                let _ = job.await;
            })
        });
        Ok(())
    }
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
