// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Windows can pass all inheritable handles to a child. Hold the lock until job pipe ends
//! are no longer inheritable, or an unrelated child could delay EOF. Also hold it while
//! silent breakaway is enabled for the editor job. Dependencies that bypass this lock
//! can still inherit handles while a job is spawning.
//! Windows `Command::spawn` leaves the list of inherited handles unrestricted.

use std::io;
use std::process::{Child, Command};

use parking_lot::{Mutex, MutexGuard};

static INHERIT: Mutex<()> = Mutex::new(());

/// Hold this through silent breakaway or an unrelated child could escape the editor job.
pub fn inherit_lock() -> MutexGuard<'static, ()> {
    INHERIT.lock()
}

/// Route all non-test `std::process` spawns here. On Unix, only these spawns take
/// the lock because ned's own descriptors are close-on-exec.
/// For `output` or `status`, spawn here and wait after releasing the lock.
pub fn spawn(cmd: &mut Command) -> io::Result<Child> {
    let _inherit = inherit_lock();
    cmd.spawn()
}
