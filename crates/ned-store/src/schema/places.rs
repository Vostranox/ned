// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Line and column survive edits on earlier lines better than byte offsets.
//! PDFs store the page as the line with column zero even when `files.restore_cursor` is off.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::document::DocSchema;
use crate::{StoreError, StoreService, unix_seconds};

pub const PLACES_LIMIT: usize = 400;

pub const DOCUMENT: &str = "places";

/// Zero-based line and byte column.
pub type LineCol = (u32, u32);

impl StoreService {
    /// Request a load before the first visit. Earlier reads return the default.
    pub fn load_places(&self) {
        drop(self.document::<Places>(DOCUMENT).get());
    }

    /// Stays false if the file is absent.
    pub fn places_read(&self) -> bool {
        self.document::<Places>(DOCUMENT).get().read
    }

    pub fn place(&self, path: &Path) -> Option<LineCol> {
        self.document::<Places>(DOCUMENT)
            .get()
            .get(path)
            .map(|p| (p.line, p.col))
    }

    pub fn keep_places(&self, places: &[(PathBuf, LineCol)], at: SystemTime) {
        if places.is_empty() {
            return;
        }
        self.document::<Places>(DOCUMENT).update(|doc| {
            for (path, place) in places {
                doc.set(path, *place, at);
            }
        });
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Place {
    pub line: u32,
    pub col: u32,
    pub t: u64,
}

/// The places, by the file's absolute path.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Places {
    #[serde(default)]
    pub places: BTreeMap<String, Place>,
    /// The editor waits for this flag to restore files visited during loading.
    #[serde(skip_serializing, default = "read_from_file")]
    pub read: bool,
}

fn read_from_file() -> bool {
    true
}

impl Places {
    pub fn get(&self, path: &Path) -> Option<&Place> {
        self.places.get(path.to_str()?)
    }

    /// JSON keys cannot represent non-UTF-8 paths.
    pub fn set(&mut self, path: &Path, (line, col): LineCol, at: SystemTime) {
        let Some(key) = path.to_str() else {
            return;
        };
        let t = unix_seconds(at);
        self.places.insert(key.to_owned(), Place { line, col, t });
        self.trim();
    }

    fn trim(&mut self) {
        let over = self.places.len().saturating_sub(PLACES_LIMIT);
        if over == 0 {
            return;
        }
        let mut times: Vec<u64> = self.places.values().map(|p| p.t).collect();
        let (_, cut, _) = times.select_nth_unstable(over - 1);
        let cut = *cut;
        // Path order breaks ties only among the places left at the cutoff.
        let mut ties = over - times.iter().filter(|&&t| t < cut).count();
        self.places.retain(|_, p| {
            if p.t == cut && ties > 0 {
                ties -= 1;
                return false;
            }
            p.t >= cut
        });
    }
}

impl DocSchema for Places {
    const FORMAT: &'static str = "ned.places";
    const VERSION: u32 = 1;

    fn merge(mut mine: Self, theirs: Self) -> Self {
        for (path, place) in theirs.places {
            super::newer_in(&mut mine.places, path, place, |a, b| a.t > b.t);
        }
        mine.read |= theirs.read;
        mine.trim();
        mine
    }

    fn migrate(v: serde_json::Value, from: u32) -> Result<Self, StoreError> {
        crate::migrate::from_value(v, from)
    }
}
