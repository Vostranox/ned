// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Per-caller queues for background commands. A cancelled waiter leaves a ticket
//! to skip when its turn comes, so later calls cannot overtake the running call.

use std::sync::Arc;

use ned_base::CallerId;
use ned_core::registry::{RegisterError, Registrar};
use parking_lot::Mutex;
use rustc_hash::{FxHashMap, FxHashSet};
use tokio::sync::watch;

#[derive(Clone, Debug, Default)]
pub struct Fifos(Arc<Mutex<FxHashMap<CallerId, Arc<Mutex<Line>>>>>);

#[derive(Debug)]
struct Line {
    next: u64,
    serving: u64,
    left: FxHashSet<u64>,
    served: watch::Sender<u64>,
}

impl Line {
    fn new() -> Line {
        Line {
            next: 0,
            serving: 0,
            left: FxHashSet::default(),
            served: watch::Sender::new(0),
        }
    }

    fn leave(&mut self, ticket: u64) {
        if ticket != self.serving {
            self.left.insert(ticket);
            return;
        }
        let mut next = ticket + 1;
        while self.left.remove(&next) {
            next += 1;
        }
        self.serving = next;
        self.served.send_replace(next);
    }
}

/// Keep the turn until the command ends. Dropping it early lets the next command start.
#[derive(Debug)]
pub struct Turn {
    line: Arc<Mutex<Line>>,
    ticket: u64,
    served: watch::Receiver<u64>,
}

impl Fifos {
    pub fn enter(&self, caller: CallerId) -> Turn {
        let line = Arc::clone(
            self.0
                .lock()
                .entry(caller)
                .or_insert_with(|| Arc::new(Mutex::new(Line::new()))),
        );
        let (ticket, served) = {
            let mut line = line.lock();
            let ticket = line.next;
            line.next += 1;
            (ticket, line.served.subscribe())
        };
        Turn { line, ticket, served }
    }

    /// Forgets `caller`'s line (its connection ended); the turns it handed out keep their order.
    pub fn forget(&self, caller: CallerId) {
        self.0.lock().remove(&caller);
    }
}

impl Turn {
    pub async fn wait(&mut self) {
        let ticket = self.ticket;
        // This turn keeps the line and its sender alive until the wait ends.
        let _ = self.served.wait_for(|serving| *serving == ticket).await;
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        self.line.lock().leave(self.ticket);
    }
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
