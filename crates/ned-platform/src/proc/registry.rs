// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The orphan reaper skips a PID until its last claim drops. Count claims because the
//! kernel can reuse a PID before the previous owner releases it. Register on the spawner
//! thread so the reaper cannot see an unregistered job.

use std::collections::BTreeMap;

use parking_lot::Mutex;

use super::Pid;

static REGISTRY: Mutex<BTreeMap<Pid, u32>> = Mutex::new(BTreeMap::new());

#[derive(Debug)]
pub(crate) struct Registered {
    pid: Pid,
}

impl Registered {
    pub(crate) fn insert(pid: Pid) -> Registered {
        *REGISTRY.lock().entry(pid).or_insert(0) += 1;
        Registered { pid }
    }
}

impl Drop for Registered {
    fn drop(&mut self) {
        let mut registry = REGISTRY.lock();
        if let Some(owners) = registry.get_mut(&self.pid) {
            *owners -= 1;
            if *owners == 0 {
                registry.remove(&self.pid);
            }
        }
    }
}

pub fn is_registered(pid: Pid) -> bool {
    REGISTRY.lock().contains_key(&pid)
}
