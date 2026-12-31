// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::io;
use std::path::Path;

use super::engine::{AddError, EventSource, RawEvent, Watcher};

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Unwatched;

impl Watcher for Unwatched {
    type Key = ();

    fn add(&self, _dir: &Path, _follow: bool) -> Result<(), AddError> {
        Err(AddError::Other(io::Error::new(
            io::ErrorKind::Unsupported,
            "no file watcher on this platform yet",
        )))
    }

    fn remove(&self, _key: ()) {}
}

impl EventSource for Unwatched {
    type Key = ();

    async fn next(&mut self, _out: &mut Vec<RawEvent<()>>) -> io::Result<()> {
        std::future::pending().await
    }
}
