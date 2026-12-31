// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Remote jobs share the file system's connection for the same sequence of hops.

pub mod container;
pub mod host;
pub mod names;
pub mod process;
pub mod relay;
pub mod sudo;
pub mod wsl;

#[cfg(test)]
mod tests;

use std::path::Path;
use std::sync::Arc;

use parking_lot::RwLock;

use crate::fs::ssh::{Connection, RemoteName, SshVfs};

pub(crate) const SENTINEL_PRINT: &str = "printf \"\\036ned\\036\"; ";

/// Only the outermost wrapper prints the sentinel. Readers consume it once.
pub(crate) fn inner_line(line: &str) -> String {
    line.replacen(SENTINEL_PRINT, "", 1)
}

static HOSTS: RwLock<Option<Arc<SshVfs>>> = RwLock::new(None);

pub fn provide(hosts: Arc<SshVfs>) {
    *HOSTS.write() = Some(hosts);
}

pub fn hosts() -> Option<Arc<SshVfs>> {
    HOSTS.read().clone()
}

/// Creating the connection here does not open it.
pub fn connection_of(dir: &Path) -> Option<(Arc<Connection>, RemoteName)> {
    let name = RemoteName::parse(dir)?;
    let hosts = hosts()?;
    Some((hosts.connection(&name), name))
}
