// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! File prompts include extra candidates such as zoxide directories only in the starting directory.
//! An absolute completion restarts the path at `//`. Acceptance uses the joined row's target.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use ned_core::{CmdError, Cx};

use super::relay::{self, PartTags};
use super::{CandidateSink, Category, Source, SourceRequest};

pub(crate) struct Joined<S> {
    files: S,
    joined: Rc<dyn Source>,
    start: RefCell<Option<PathBuf>>,
}

impl<S: Source> Joined<S> {
    pub(crate) fn new(files: S, joined: Rc<dyn Source>) -> Joined<S> {
        Joined {
            files,
            joined,
            start: RefCell::new(None),
        }
    }
}

impl<S: Source> Source for Joined<S> {
    fn name(&self) -> &str {
        self.files.name()
    }

    fn reading(&self) -> Option<&'static str> {
        self.files.reading()
    }

    fn category(&self) -> Category {
        self.files.category()
    }

    fn start(&self, cx: &mut Cx<'_>, req: SourceRequest, sink: CandidateSink) -> Result<(), CmdError> {
        let at_start = self.start.borrow_mut().get_or_insert_with(|| req.dir.clone()) == &req.dir;
        if !at_start {
            return self.files.start(cx, req, sink);
        }
        let tags = vec![
            PartTags {
                group: None,
                narrow: None,
            },
            PartTags {
                group: Some(Arc::from(self.joined.name())),
                narrow: None,
            },
        ];
        let mut sinks = relay::open(cx, sink, tags).into_iter();
        let (Some(files), Some(joined)) = (sinks.next(), sinks.next()) else {
            return Ok(());
        };
        // The joined picker would treat the typed directory as a query.
        let joined_req = SourceRequest {
            input: Arc::from(""),
            ..req.clone()
        };
        self.files.start(cx, req, files)?;
        if let Err(err) = self.joined.start(cx, joined_req, joined.clone()) {
            joined.close();
            cx.editor().report_error(self.joined.name(), &err);
        }
        Ok(())
    }
}
