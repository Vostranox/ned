// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use ned_app::headless::{ClockMode, Harness, HarnessOpts, ext};

/// Runs real Git processes and delivers only the filesystem events the test injects.
pub(crate) fn harness_with_manual_watch(clock: ClockMode) -> Harness {
    let mut services = ext::services("git");
    services.watch = None;
    Harness::new(HarnessOpts {
        clock,
        services,
        ..HarnessOpts::default()
    })
    .expect("a harness")
}
