// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Keep the tail of combined stdout and stderr for crash reports.

use std::sync::Arc;

use ned_proc::{ExitInfo, OutputBatch, OutputSink};
use parking_lot::Mutex;

const KEPT: usize = 4096;

#[derive(Clone, Default)]
pub(crate) struct Tail(Arc<Mutex<Vec<u8>>>);

impl Tail {
    pub(crate) fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock()).into_owned()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.lock().is_empty()
    }

    pub(crate) fn last_line(&self) -> Option<String> {
        let text = self.text();
        text.lines()
            .rev()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .map(str::to_owned)
    }
}

impl OutputSink for Tail {
    fn batch(&mut self, batch: OutputBatch) {
        let mut kept = self.0.lock();
        kept.extend_from_slice(&batch.bytes);
        if kept.len() > KEPT {
            let excess = kept.len() - KEPT;
            kept.drain(..excess);
        }
    }

    fn exited(&mut self, _info: &ExitInfo) {}
}
