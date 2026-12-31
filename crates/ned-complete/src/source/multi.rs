// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! One narrowing key can select several parts, including hidden ones.

use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use ned_core::registry::{RegisterError, Registrar};
use ned_core::{CmdError, Cx};

use super::relay::{self, PartTags};
use super::{CandidateSink, Category, Source, SourceRequest};
use crate::session;

pub struct MultiSource {
    name: String,
    parts: Vec<MultiPart>,
}

pub struct MultiPart {
    pub source: Rc<dyn Source>,
    pub hidden: bool,
}

impl MultiSource {
    pub fn new(name: impl Into<String>, parts: Vec<MultiPart>) -> MultiSource {
        MultiSource {
            name: name.into(),
            parts,
        }
    }

    fn active(&self, narrow: Option<char>) -> impl Iterator<Item = &MultiPart> {
        self.parts.iter().filter(move |part| match narrow {
            Some(key) => part.source.narrowing().iter().any(|(k, _)| *k == key),
            None => !part.hidden,
        })
    }
}

impl Source for MultiSource {
    fn name(&self) -> &str {
        &self.name
    }

    fn category(&self) -> Category {
        Category::Custom("multi".into())
    }

    fn is_async(&self) -> bool {
        self.parts.iter().any(|part| part.source.is_async())
    }

    fn debounce(&self) -> Duration {
        self.parts
            .iter()
            .filter(|part| part.source.is_async())
            .map(|part| part.source.debounce())
            .max()
            .unwrap_or(session::ASYNC_DEBOUNCE)
    }

    fn narrowing(&self) -> Vec<(char, Arc<str>)> {
        self.parts
            .iter()
            .flat_map(|part| part.source.narrowing())
            .collect()
    }

    fn start(&self, cx: &mut Cx<'_>, req: SourceRequest, sink: CandidateSink) -> Result<(), CmdError> {
        let narrow = session::starting_narrow(cx.editor());
        let parts: Vec<&MultiPart> = self.active(narrow).collect();
        let tags = parts
            .iter()
            .map(|part| PartTags {
                group: Some(Arc::from(part.source.name())),
                narrow: part.source.narrow_key(),
            })
            .collect();
        let sinks = relay::open(cx, sink, tags);
        for (part, sink) in parts.into_iter().zip(sinks) {
            let started = part.source.start(cx, req.clone(), sink.clone());
            if let Err(err) = started {
                // The merge goes on without the part: its stream ends here.
                sink.close();
                cx.editor().report_error(part.source.name(), &err);
            }
        }
        Ok(())
    }
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
