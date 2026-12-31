// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use super::{merge_keyed, merge_removals};
use crate::document::DocSchema;
use crate::{StoreError, unix_seconds};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Project {
    pub root: PathBuf,
    pub name: String,
    pub last_visit: u64,
}

/// The known projects, most recently visited first.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Projects {
    #[serde(default)]
    pub projects: Vec<Project>,
    /// Removal times by root, so other instances drop forgotten projects on merge.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub forgotten: BTreeMap<String, u64>,
}

fn merge_key(project: &Project) -> String {
    project.root.to_string_lossy().into_owned()
}

impl Projects {
    pub fn visit(&mut self, root: &Path, name: &str, at: SystemTime) {
        self.projects.retain(|project| project.root != root);
        self.projects.insert(
            0,
            Project {
                root: root.to_path_buf(),
                name: name.to_owned(),
                last_visit: unix_seconds(at),
            },
        );
        self.forgotten.remove(root.to_string_lossy().as_ref());
    }

    pub fn forget(&mut self, root: &Path, at: SystemTime) {
        self.projects.retain(|project| project.root != root);
        self.forgotten
            .insert(root.to_string_lossy().into_owned(), unix_seconds(at));
    }
}

impl DocSchema for Projects {
    const FORMAT: &'static str = "ned.projects";
    const VERSION: u32 = 1;

    fn merge(mine: Self, theirs: Self) -> Self {
        let forgotten = merge_removals(mine.forgotten, theirs.forgotten, unix_seconds(SystemTime::now()));
        let mut projects = merge_keyed(
            mine.projects,
            theirs.projects,
            &forgotten,
            merge_key,
            |p| p.last_visit,
            |a, b| a.last_visit > b.last_visit,
        );
        projects.sort_by_key(|project| std::cmp::Reverse(project.last_visit));
        Self { projects, forgotten }
    }

    fn migrate(v: serde_json::Value, from: u32) -> Result<Self, StoreError> {
        crate::migrate::from_value(v, from)
    }
}
