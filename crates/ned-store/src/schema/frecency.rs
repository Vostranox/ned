// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! All prompts share keys. Replay picks over the last snapshot using the matcher's `prescient.el` model.

use std::collections::BTreeMap;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::journal::Record;
use crate::unix_seconds;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct FrecencySnapshot {
    /// The recent picks, most recent first.
    pub history: Vec<String>,
    pub freq: BTreeMap<String, f64>,
}

/// Each line holds either a pick or a compaction snapshot that replaces all earlier picks.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FrecencyRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pick: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<FrecencySnapshot>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub t: u64,
}

fn is_zero(t: &u64) -> bool {
    *t == 0
}

impl FrecencyRecord {
    pub fn pick(key: &str) -> Self {
        Self {
            pick: Some(key.to_owned()),
            snapshot: None,
            t: unix_seconds(SystemTime::now()),
        }
    }
}

impl Record for FrecencyRecord {
    const FORMAT: &'static str = "ned.frecency";
    const VERSION: u32 = 1;
}
