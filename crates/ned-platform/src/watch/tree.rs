// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Walk breadth first so shallow directories get watches first. Only the root may be a symlink.
//! Apply `.gitignore` only in repositories and `.ignore` everywhere.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use ignore::{IncrementalIgnore, WalkBuilder};

use super::sub::{Depth, IgnoreFiles, WatchSpec};
use crate::fs::local::{CreationId, directory_id};

const IGNORE_FILES: [&str; 2] = [".gitignore", ".ignore"];

impl WatchSpec {
    /// Match Git's rules for one batch, without the search walker's additional `.ignore` files.
    pub fn git_ignored(root: &Path, global: bool) -> impl FnMut(&Path) -> bool + '_ {
        let mut builder = WalkBuilder::new(root);
        builder
            .hidden(false)
            .parents(false)
            .ignore(false)
            .git_ignore(true)
            .git_global(global)
            .git_exclude(true)
            .follow_links(false);
        let mut matcher = builder.build_matchers().into_iter().next();
        let mut parents = HashMap::new();
        move |path: &Path| {
            let Some(rules) = matcher.as_mut() else {
                return false;
            };
            let Ok(relative) = path.strip_prefix(root) else {
                return false;
            };
            let Some(parent) = relative.parent() else {
                return false;
            };
            let skipped = parents.entry(parent.to_owned()).or_insert_with(|| {
                parent
                    .ancestors()
                    .take_while(|p| !p.as_os_str().is_empty())
                    .any(|p| rules.matched(p, true).is_ignore())
            });
            *skipped
                || rules
                    .matched(relative, path.symlink_metadata().is_ok_and(|m| m.is_dir()))
                    .is_ignore()
        }
    }

    /// Reads ignore files as needed. Run this on a worker.
    pub fn ignored_files<'a>(&self, paths: impl Iterator<Item = &'a Path>) -> impl Iterator<Item = &'a Path> {
        let mut rules = Rules::new(self);
        let mut parents = HashMap::new();
        let root = self.root.as_path();
        paths.filter(move |&path| {
            let Some(parent) = path.parent().filter(|dir| dir.starts_with(root)) else {
                return false;
            };
            let skipped = parents.entry(parent).or_insert_with(|| {
                parent
                    .ancestors()
                    .take_while(|dir| *dir != root)
                    .any(|dir| rules.ignores(root, dir, true))
            });
            *skipped || rules.ignores(root, path, false)
        })
    }
}

/// The matcher caches each directory's ignore files until `reload`, even for later arrivals.
pub(super) struct Rules {
    recursive: bool,
    subdirs: bool,
    skip_git: bool,
    files: IgnoreFiles,
    matcher: Option<IncrementalIgnore>,
    expired: bool,
}

impl Rules {
    pub(super) fn new(spec: &WatchSpec) -> Self {
        match spec.depth {
            Depth::Dir | Depth::Shallow | Depth::Listing => Self {
                recursive: false,
                subdirs: spec.depth == Depth::Listing,
                skip_git: false,
                files: IgnoreFiles::None,
                matcher: None,
                expired: false,
            },
            Depth::Tree {
                ignore,
                exclude_git_dir,
            } => Self {
                recursive: true,
                subdirs: true,
                skip_git: exclude_git_dir,
                files: ignore,
                matcher: matcher(&spec.root, ignore),
                expired: false,
            },
        }
    }

    pub(super) fn reads(&self, name: &OsStr) -> bool {
        self.uses_ignore_files()
            && (IGNORE_FILES.iter().any(|file| name == OsStr::new(file))
                || matches!(self.files, IgnoreFiles::StandardAnd(extra) if name == extra))
    }

    pub(super) fn uses_ignore_files(&self) -> bool {
        self.files != IgnoreFiles::None
    }

    pub(super) fn reload(&mut self, root: &Path) {
        self.expired = false;
        self.matcher = matcher(root, self.files);
    }

    /// A replacement directory may bring different ignore files without individual events.
    pub(super) fn expire(&mut self) {
        self.expired = true;
    }

    pub(super) fn reload_expired(&mut self, root: &Path) {
        if self.expired {
            self.reload(root);
        }
    }

    pub(super) fn takes_dir(&mut self, root: &Path, dir: &Path) -> bool {
        if !self.recursive {
            return self.subdirs && dir.parent() == Some(root);
        }
        !self.ignores(root, dir, true)
    }

    fn lists(&self, root: &Path, dir: &Path) -> bool {
        self.recursive || (self.subdirs && dir == root)
    }

    pub(super) fn ignores(&mut self, root: &Path, path: &Path, is_dir: bool) -> bool {
        if self.skip_git && is_dir && path != root && path.file_name() == Some(OsStr::new(".git")) {
            return true;
        }
        let Some(matcher) = self.matcher.as_mut() else {
            return false;
        };
        match path.strip_prefix(root) {
            Ok(relative) if !relative.as_os_str().is_empty() => matcher.matched(relative, is_dir).is_ignore(),
            _ => false,
        }
    }
}

pub(super) fn missing(err: &io::Error) -> bool {
    matches!(err.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory)
}

fn matcher(root: &Path, files: IgnoreFiles) -> Option<IncrementalIgnore> {
    if files == IgnoreFiles::None {
        return None;
    }
    let mut builder = WalkBuilder::new(root);
    if let IgnoreFiles::StandardAnd(name) = files {
        builder.add_custom_ignore_filename(name);
    }
    builder
        .hidden(false)
        .parents(true)
        .ignore(true)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .follow_links(false);
    builder.build_matchers().into_iter().next()
}

#[derive(Default)]
pub(super) struct Walk {
    pub dirs: Vec<PathBuf>,
    /// Keep any watches below these paths until a later walk can check them.
    pub unreadable: BTreeSet<PathBuf>,
}

/// Call `take` before listing so the watch catches changes made during the listing.
pub(super) fn walk(
    root: &Path,
    start: &Path,
    rules: &mut Rules,
    dropped: &AtomicBool,
    mut found: Option<&mut dyn FnMut(PathBuf)>,
    mut take: impl FnMut(&Path, io::Result<Option<CreationId>>),
) -> io::Result<Walk> {
    let mut walk = Walk::default();
    let mut queue = VecDeque::from([start.to_owned()]);
    while let Some(dir) = queue.pop_front() {
        if dropped.load(Ordering::SeqCst) {
            break;
        }
        match directory_id(&dir, dir == root) {
            Ok(identity) => take(&dir, Ok(identity)),
            Err(err) if !missing(&err) => {
                take(&dir, Err(err));
                walk.unreadable.insert(dir.clone());
                walk.dirs.push(dir);
                continue;
            }
            Err(err) if dir == start => return Err(err),
            Err(_) => continue,
        }
        if dropped.load(Ordering::SeqCst) || !rules.lists(root, &dir) {
            walk.dirs.push(dir);
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            walk.unreadable.insert(dir.clone());
            walk.dirs.push(dir);
            continue;
        };
        let mut incomplete = false;
        for entry in entries {
            if dropped.load(Ordering::SeqCst) {
                break;
            }
            let Ok(entry) = entry else {
                incomplete = true;
                continue;
            };
            let Ok(kind) = entry.file_type() else {
                incomplete = true;
                continue;
            };
            let is_dir = kind.is_dir();
            if !is_dir && found.is_none() {
                continue;
            }
            let path = entry.path();
            let taken = if is_dir {
                rules.takes_dir(root, &path)
            } else {
                !rules.ignores(root, &path, false)
            };
            if !taken {
                continue;
            }
            if is_dir {
                if let Some(found) = &mut found {
                    found(path.clone());
                }
                queue.push_back(path);
            } else if let Some(found) = &mut found {
                found(path);
            }
        }
        if incomplete {
            walk.unreadable.insert(dir.clone());
        }
        walk.dirs.push(dir);
    }
    Ok(walk)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ned-tree-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn spec(root: &Path, depth: Depth) -> WatchSpec {
        WatchSpec {
            root: root.to_path_buf(),
            depth,
            filter: None,
            debounce: Duration::ZERO,
            max_latency: Duration::ZERO,
        }
    }

    fn relative(root: &Path, dirs: &[PathBuf]) -> Vec<String> {
        let mut names: Vec<_> = dirs.iter().map(|d| crate::path::relative(root, d)).collect();
        names.sort();
        names
    }

    #[test]
    fn trees_skip_ignored_directories_and_git() {
        let root = scratch("ignored");
        let dropped = AtomicBool::default();
        for dir in [
            "src/deep",
            "target/debug",
            ".git/objects",
            ".github",
            "node_modules/x",
        ] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        fs::write(root.join(".gitignore"), "target/\n/node_modules\n*.log\n").unwrap();
        let tree = Depth::Tree {
            ignore: IgnoreFiles::Standard,
            exclude_git_dir: true,
        };
        let mut rules = Rules::new(&spec(&root, tree));
        let found = std::cell::Cell::new(false);
        let mut report = |path: PathBuf| found.set(found.get() || path.ends_with(".gitignore"));
        let dirs = walk(&root, &root, &mut rules, &dropped, Some(&mut report), |dir, _| {
            if dir != root {
                assert!(
                    found.get(),
                    "files are reported before the next directory is listed"
                );
            }
        })
        .unwrap()
        .dirs;
        assert_eq!(dirs[0], root, "the root comes first");
        assert_eq!(relative(&root, &dirs), ["", ".github", "src", "src/deep"]);
        assert!(rules.ignores(&root, &root.join("src/out.log"), false));
        assert!(!rules.ignores(&root, &root.join("src/lib.rs"), false));
        assert!(!rules.takes_dir(&root, &root.join("target")));
        assert!(rules.takes_dir(&root, &root.join("src/new")));

        let paths = [
            "src/lib.rs",
            "src/out.log",
            "target/debug/api.rs",
            ".git/objects/x",
        ]
        .map(|name| root.join(name));
        let tree_spec = spec(&root, tree);
        let ignored: Vec<_> = tree_spec
            .ignored_files(paths.iter().map(PathBuf::as_path).chain(root.parent()))
            .map(Path::to_owned)
            .collect();
        assert_eq!(ignored, paths[1..]);

        let everything = Depth::Tree {
            ignore: IgnoreFiles::None,
            exclude_git_dir: false,
        };
        let mut all = Rules::new(&spec(&root, everything));
        let dirs = walk(&root, &root, &mut all, &dropped, None, |_, _| {})
            .unwrap()
            .dirs;
        assert_eq!(dirs.len(), 10, "{:?}", relative(&root, &dirs));

        let mut flat = Rules::new(&spec(&root, Depth::Dir));
        assert_eq!(
            walk(&root, &root, &mut flat, &dropped, None, |_, _| {})
                .unwrap()
                .dirs,
            std::slice::from_ref(&root)
        );
        for name in [".gitignore", "missing"] {
            assert!(walk(&root, &root.join(name), &mut flat, &dropped, None, |_, _| {}).is_err());
        }

        let mut listing = Rules::new(&spec(&root, Depth::Listing));
        let dirs = walk(&root, &root, &mut listing, &dropped, None, |_, _| {})
            .unwrap()
            .dirs;
        assert_eq!(dirs[0], root, "the root comes first");
        assert_eq!(
            relative(&root, &dirs),
            ["", ".git", ".github", "node_modules", "src", "target"]
        );
        assert!(listing.takes_dir(&root, &root.join("new")));
        assert!(!listing.takes_dir(&root, &root.join("src/new")));
        assert_eq!(
            walk(&root, &root.join("src"), &mut listing, &dropped, None, |_, _| {})
                .unwrap()
                .dirs,
            [root.join("src")],
            "a subdirectory that appears is taken alone"
        );
        fs::remove_dir_all(&root).unwrap();
    }
}
