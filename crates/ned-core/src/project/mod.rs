// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

pub mod ask;
pub mod config;
pub mod links;
pub mod remote;
pub mod root;
pub mod sha256;
pub mod tasks;
pub mod trust;
pub(crate) mod watch;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::registry::{RegisterError, Registrar};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ProjectRoot {
    pub dir: PathBuf,
    pub name: Arc<str>,
}

/// An unmarked directory inherits its parent's answer. Changing one entry therefore
/// invalidates every dependent lookup, stopping at any nearer marker.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Entry {
    Parent,
    Root(PathBuf),
    Ceiling,
}

/// The most recent completed observation, ordered by when its walk began.
/// Even a confirmation of the same answer supersedes a slower walk.
#[derive(Clone, Debug)]
struct CachedEntry {
    entry: Entry,
    order: u64,
}

#[derive(Clone, Debug, Default)]
pub struct ProjectCache {
    dirs: HashMap<PathBuf, CachedEntry>,
    next_order: u64,
    generation: u64,
    /// Each root and the number of direct references to it. Inherited answers need no update on rename.
    root_dirs: BTreeMap<PathBuf, (ProjectRoot, usize)>,
    roots_generation: u64,
}

impl ProjectCache {
    /// The cached answer for `dir`: `None` when unknown, `Some(None)` when it has no project.
    pub fn lookup(&self, dir: &Path) -> Option<Option<&ProjectRoot>> {
        let key = root::key(dir);
        for at in root::ancestors(&key) {
            match self.entry(at)? {
                Entry::Parent => {}
                Entry::Ceiling => return Some(None),
                Entry::Root(path) => return Some(Some(&self.root_dirs.get(path)?.0)),
            }
        }
        Some(None)
    }

    fn entry(&self, key: &Path) -> Option<&Entry> {
        Some(&self.dirs.get(key)?.entry)
    }

    fn begin_walk(&mut self) -> u64 {
        self.next_order += 1;
        self.next_order
    }

    /// Records a direct answer. A directory with an explicit negative answer ends the walk.
    pub fn insert(&mut self, dir: PathBuf, root: Option<ProjectRoot>) {
        let entry = root
            .as_ref()
            .map_or(Entry::Ceiling, |r| Entry::Root(r.dir.clone()));
        let order = self.begin_walk();
        let key = root::key(&dir).into_owned();
        if self.needs_update(&key, order, |old| *old == entry) {
            self.record(key, entry, root, order);
        }
    }

    fn needs_update(&mut self, key: &Path, order: u64, unchanged: impl FnOnce(&Entry) -> bool) -> bool {
        let Some(old) = self.dirs.get_mut(key) else {
            return true;
        };
        if old.order > order {
            return false;
        }
        old.order = order;
        !unchanged(&old.entry)
    }

    fn record(&mut self, key: PathBuf, entry: Entry, root: Option<ProjectRoot>, order: u64) {
        if let Some(root) = root {
            let item = self.root_dirs.entry(root.dir.clone()).or_insert_with(|| {
                self.roots_generation = self.roots_generation.wrapping_add(1);
                (root, 0)
            });
            item.1 += 1;
        }
        if let Some(CachedEntry {
            entry: Entry::Root(old),
            ..
        }) = self.dirs.insert(key, CachedEntry { entry, order })
        {
            self.uncount(&old);
        }
        self.generation = self.generation.wrapping_add(1);
    }

    fn uncount(&mut self, dir: &Path) {
        if let Some((_, n)) = self.root_dirs.get_mut(dir) {
            *n -= 1;
            if *n == 0 {
                self.root_dirs.remove(dir);
                self.roots_generation = self.roots_generation.wrapping_add(1);
            }
        }
    }

    pub fn roots(&self) -> impl Iterator<Item = &Path> {
        self.root_dirs.keys().map(PathBuf::as_path)
    }

    /// How many times [`roots`](Self::roots) changed: equal generations mean the same roots.
    pub fn roots_generation(&self) -> u64 {
        self.roots_generation
    }

    pub fn known(&self) -> Vec<&ProjectRoot> {
        self.root_dirs.values().map(|(root, _)| root).collect()
    }

    pub fn rename(&mut self, dir: &Path, name: &Arc<str>) {
        if let Some((root, _)) = self.root_dirs.get_mut(dir)
            && root.name != *name
        {
            root.name = Arc::clone(name);
            self.generation = self.generation.wrapping_add(1);
        }
    }

    pub fn clear(&mut self) {
        self.dirs.clear();
        if !self.root_dirs.is_empty() {
            self.root_dirs.clear();
            self.roots_generation = self.roots_generation.wrapping_add(1);
        }
        self.generation = self.generation.wrapping_add(1);
    }

    pub fn forget_under(&mut self, prefix: &str) {
        let under = |dir: &Path| dir.as_os_str().as_encoded_bytes().starts_with(prefix.as_bytes());
        let gone: Vec<PathBuf> = self.dirs.keys().filter(|dir| under(dir)).cloned().collect();
        if gone.is_empty() {
            return;
        }
        for dir in gone {
            if let Some(CachedEntry {
                entry: Entry::Root(root),
                ..
            }) = self.dirs.remove(&dir)
            {
                self.uncount(&root);
            }
        }
        self.generation = self.generation.wrapping_add(1);
    }

    /// How many times the cache changed: equal generations mean equal answers.
    pub fn generation(&self) -> u64 {
        self.generation
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    links::install(reg);
    ask::install(reg)?;
    tasks::install(reg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_marker_changes_only_descendants_that_inherit_through_it() {
        let mut cache = ProjectCache::default();
        let mark = |cache: &mut ProjectCache, dir: &str| {
            cache.insert(
                dir.into(),
                Some(ProjectRoot {
                    dir: dir.into(),
                    name: root::dir_name(Path::new(dir)),
                }),
            );
        };
        let inherit = |cache: &mut ProjectCache, dir: &str| {
            let order = cache.begin_walk();
            cache.record(dir.into(), Entry::Parent, None, order);
        };
        let name =
            |cache: &ProjectCache, dir: &str| cache.lookup(Path::new(dir)).flatten().map(|r| r.name.clone());
        mark(&mut cache, "/repo");
        mark(&mut cache, "/repo/sub/deep");
        for dir in [
            "/repo/sub",
            "/repo/sub/src",
            "/repo/sub/deep/src",
            "/repo/submarine",
        ] {
            inherit(&mut cache, dir);
        }
        cache.rename(Path::new("/repo"), &Arc::from("outer"));
        assert_eq!(name(&cache, "/repo/sub/src").as_deref(), Some("outer"));
        mark(&mut cache, "/repo/sub");
        assert_eq!(name(&cache, "/repo/sub/src").as_deref(), Some("sub"));
        assert_eq!(name(&cache, "/repo/submarine").as_deref(), Some("outer"));
        assert_eq!(name(&cache, "/repo/sub/deep/src").as_deref(), Some("deep"));
        let generation = cache.generation();
        mark(&mut cache, "/repo/sub");
        assert_eq!(cache.generation(), generation, "an unchanged rescan");
        inherit(&mut cache, "/repo/sub");
        assert_eq!(name(&cache, "/repo/sub/src").as_deref(), Some("outer"));
        assert_eq!(name(&cache, "/repo/sub/deep/src").as_deref(), Some("deep"));
        inherit(&mut cache, "/repo/sub/deep");
        assert_eq!(name(&cache, "/repo/sub/deep/src").as_deref(), Some("outer"));
        assert_eq!(cache.roots().collect::<Vec<_>>(), [Path::new("/repo")]);
    }
}
