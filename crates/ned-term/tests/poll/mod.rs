// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::time::{Duration, Instant};

use ned_app::headless::Harness;

use crate::common::LIMIT;

pub(crate) fn wait(h: &mut Harness, done: impl FnMut(&mut Harness) -> bool) -> bool {
    wait_within(h, LIMIT, done)
}

pub(crate) fn wait_within(
    h: &mut Harness,
    limit: Duration,
    mut done: impl FnMut(&mut Harness) -> bool,
) -> bool {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if done(h) {
            return true;
        }
        h.settle();
        std::thread::sleep(Duration::from_millis(10));
    }
    done(h)
}
