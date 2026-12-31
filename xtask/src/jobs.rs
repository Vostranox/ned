// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Limit compiler jobs across xtask builds sharing a cache. File locks release the tokens
//! even if a build is killed.

use std::env;
use std::fs::File;
use std::path::PathBuf;
use std::thread;
use std::time::Duration;

use anyhow::{Result, ensure};

use crate::{cache, lock};

/// Nested builds reuse the parent's tokens. Waiting for more could deadlock
/// because the parent cannot release its tokens until the child exits.
pub const HELD_BY_PARENT: &str = "NED_JOB_TOKENS_HELD";

const POLL: Duration = Duration::from_millis(250);

#[derive(Debug)]
pub struct JobTokens {
    _held: Vec<File>,
    count: usize,
}

impl JobTokens {
    /// Takes up to `want` free tokens (at least one), polling while none are free.
    pub fn acquire(want: usize) -> Result<JobTokens> {
        acquire_from(&token_files(), want)
    }

    pub fn acquire_for_build() -> Result<JobTokens> {
        if let Some(count) = held_by_parent() {
            return Ok(JobTokens {
                _held: Vec::new(),
                count,
            });
        }
        let wanted = env::var("CARGO_BUILD_JOBS")
            .ok()
            .and_then(|jobs| jobs.parse::<usize>().ok())
            .unwrap_or_else(|| pool_size().div_ceil(2));
        Self::acquire(wanted)
    }

    pub fn count(&self) -> usize {
        self.count
    }

    pub fn in_use() -> Result<usize> {
        let mut busy = 0;
        for path in token_files() {
            if lock::try_acquire(&path)?.is_none() {
                busy += 1;
            }
        }
        Ok(busy)
    }
}

fn held_by_parent() -> Option<usize> {
    env::var(HELD_BY_PARENT).ok()?.parse().ok().filter(|n| *n > 0)
}

/// Start at different tokens by PID to spread builds over the pool.
fn acquire_from(tokens: &[PathBuf], want: usize) -> Result<JobTokens> {
    ensure!(!tokens.is_empty(), "the job-token pool is empty");
    let start = std::process::id() as usize % tokens.len();
    let mut announced = false;
    loop {
        let mut held = Vec::new();
        for path in tokens.iter().cycle().skip(start).take(tokens.len()) {
            if held.len() >= want.max(1) {
                break;
            }
            held.extend(lock::try_acquire(path)?);
        }
        if !held.is_empty() {
            return Ok(JobTokens {
                count: held.len(),
                _held: held,
            });
        }
        if !announced {
            println!(
                "xtask: all {} job tokens are taken; waiting for a build to finish",
                tokens.len()
            );
            announced = true;
        }
        thread::sleep(POLL);
    }
}

pub fn pool_size() -> usize {
    env::var("NED_JOB_TOKENS")
        .ok()
        .and_then(|n| n.parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or_else(|| thread::available_parallelism().map_or(4, |n| n.get()))
}

fn token_files() -> Vec<PathBuf> {
    let dir = cache::root().join("jobs");
    (0..pool_size())
        .map(|i| dir.join(format!("token-{i:02}")))
        .collect()
}
