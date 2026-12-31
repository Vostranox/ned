// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Blocking repository reads with gix run on the CPU pool. `local_config_only` matches
//! the isolated Git configuration used by tests.

use std::collections::BTreeMap;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io;
use std::path::{Path, PathBuf};

use gix::bstr::{BStr, ByteSlice};
use gix::index::entry::{Flags, Mode, Stat, stat};
use gix::refs::FullNameRef;
use gix::remote::Direction;

use crate::error::GitError;
use crate::parse::quoted_path::RepoPath;
use crate::repo::RepoPaths;
use crate::repo::snapshot::{Head, Pathspecs};

const MEANINGFUL_FLAGS: Flags = Flags::INTENT_TO_ADD
    .union(Flags::SKIP_WORKTREE)
    .union(Flags::ASSUME_VALID);

/// Require `.git` outside a Git directory. A clone can contain a lookalike repository
/// with author-controlled config, but Git never checks out `.git`.
pub fn open(path: &Path, local_config_only: bool) -> Result<gix::Repository, GitError> {
    let start = match path.parent() {
        Some(dir) if path.is_file() => dir,
        _ => path,
    };
    // Git ignores ceilings that don't contain `start`.
    let in_git_dir = |dir: &Path| dir.components().any(|part| part.as_os_str() == ".git");
    let upwards = gix::discover::upwards::Options {
        match_ceiling_dir_or_error: false,
        dot_git_only: !in_git_dir(start),
        ..Default::default()
    }
    .apply_environment();
    let found = if local_config_only {
        gix::discover_opts(start, upwards, gix::open::Options::isolated())
    } else {
        gix::ThreadSafeRepository::discover_opts(start, upwards, Default::default()).map(Into::into)
    };
    found.map_err(|_| GitError::NotARepository(path.to_owned()))
}

pub fn discover(path: &Path, local_config_only: bool) -> Result<RepoPaths, GitError> {
    let repo = open(path, local_config_only)?;
    let worktree = repo.workdir().ok_or_else(|| {
        GitError::Repository(format!("{} is a bare repository", repo.git_dir().display()).into())
    })?;
    let paths = RepoPaths {
        worktree: canonical(worktree)?,
        git_dir: canonical(repo.git_dir())?,
        common_dir: canonical(repo.common_dir())?,
    };
    // Git rediscovers the repository from the worktree. A redirected `core.worktree`
    // could make it use a different configuration from the one checked here.
    let gits = paths.worktree.ancestors().find_map(git_dirs);
    let same = gits.is_some_and(|gits| {
        canonical(&gits.git_dir).is_ok_and(|dir| dir == paths.git_dir)
            && canonical(&gits.common_dir).is_ok_and(|dir| dir == paths.common_dir)
    });
    if same {
        Ok(paths)
    } else {
        Err(GitError::Repository(
            format!(
                "git finds another repository in {} than {}",
                paths.worktree.display(),
                paths.git_dir.display()
            )
            .into(),
        ))
    }
}

fn canonical(path: &Path) -> Result<PathBuf, GitError> {
    ned_platform::path::canonical(path).map_err(|err| GitError::io(path, &err))
}

pub fn head(repo: &gix::Repository) -> Result<Head, GitError> {
    let mut state = branch_state(repo)?;
    state.has_tags = repo
        .references()
        .is_ok_and(|refs| refs.tags().is_ok_and(|mut tags| tags.next().is_some()));
    state.has_remotes = repo
        .config_snapshot()
        .plumbing()
        .sections_by_name("remote")
        .into_iter()
        .flatten()
        .any(|section| section.header().subsection_name().is_some() && section.contains_value_name("url"));
    Ok(state)
}

/// Reads that won't publish HEAD need no scan for tags or remotes.
pub(crate) fn branch_state(repo: &gix::Repository) -> Result<Head, GitError> {
    let head = repo.head().map_err(GitError::repository)?;
    let full = head.referent_name().map(ToOwned::to_owned);
    let mut state = Head {
        branch: full
            .as_ref()
            .map(|name| name.shorten().to_str_lossy().into_owned()),
        oid: head.id().map(|id| id.to_string()),
        detached: head.is_detached(),
        unborn: head.is_unborn(),
        ..Head::default()
    };
    if let (Some(full), Some(branch)) = (&full, &state.branch) {
        let name: &FullNameRef = full.as_ref();
        let config = repo.config_snapshot();
        // A local tracking branch has no remote fetch refspec to translate.
        let local = config
            .string(format!("branch.{branch}.remote").as_str())
            .is_some_and(|remote| remote.as_slice() == b".");
        state.upstream = if local {
            repo.branch_remote_ref_name(name, Direction::Fetch)
                .and_then(Result::ok)
                .and_then(|name| full_name(name.as_bstr()))
        } else {
            tracking(repo, name, Direction::Fetch)
        };
        let push_configured = config
            .string(format!("branch.{branch}.pushRemote").as_str())
            .is_some()
            || config.string("remote.pushDefault").is_some();
        if push_configured {
            state.push = tracking(repo, name, Direction::Push).or_else(|| {
                // With push.default=simple, @{push} needs a matching upstream.
                // The Push menu can still push the current branch by name. Map
                // it through the remote's refspecs without changing the repo.
                let mut current = repo.clone();
                let mut config = current.config_snapshot_mut();
                config
                    .set_value(&gix::config::tree::Push::DEFAULT, "current")
                    .ok()?;
                tracking(config.commit().ok()?, name, Direction::Push)
            });
        }
        state.rebase = config
            .boolean(format!("branch.{branch}.rebase").as_str())
            .or_else(|| config.boolean("pull.rebase"))
            .unwrap_or(false);
    }
    Ok(state)
}

fn tracking(repo: &gix::Repository, name: &FullNameRef, direction: Direction) -> Option<String> {
    // A local upstream (remote ".") already names its tracking ref. There is no fetch spec to map.
    let local = direction == Direction::Fetch
        && repo
            .branch_remote_name(name.shorten(), direction)
            .is_some_and(|remote| remote.as_bstr() == ".");
    let tracking = if local {
        repo.branch_remote_ref_name(name, direction)
    } else {
        repo.branch_remote_tracking_ref_name(name, direction)
    }?;
    full_name(tracking.ok()?.as_bstr())
}

/// A configured branch target can look like an option. Accept only full ref names.
fn full_name(name: &BStr) -> Option<String> {
    name.starts_with(b"refs/")
        .then(|| name.to_str_lossy().into_owned())
}

pub fn untracked_files(repo: &gix::Repository) -> &'static str {
    match repo
        .config_snapshot()
        .string("status.showUntrackedFiles")
        .as_deref()
        .map(|v| v.to_str_lossy())
    {
        Some(value) => untracked_mode(&value),
        None => "normal",
    }
}

/// Interpret boolean settings before the named modes, as Git does.
pub(crate) fn untracked_mode(value: &str) -> &'static str {
    if gix::config::Boolean::try_from(value).is_ok_and(|v| !v.is_true()) {
        "no"
    } else if value == "all" {
        "all"
    } else {
        "normal"
    }
}

/// A trailing slash marks a nested repository for confirmation.
/// Deletion must leave ignored files and nested repositories on disk.
pub(crate) fn untracked_in(repo: &gix::Repository, dirs: &[RepoPath]) -> Result<Vec<RepoPath>, GitError> {
    let options = repo
        .dirwalk_options()
        .map_err(GitError::repository)?
        .for_deletion(Some(Default::default()))
        .classify_untracked_bare_repositories(true)
        .empty_patterns_match_prefix(true);
    untracked(repo, options, Some(dirs))
}

/// A status preview can walk the checkout without making it a child's working directory.
pub(crate) fn untracked_preview(repo: &gix::Repository, collapse: bool) -> Result<Vec<RepoPath>, GitError> {
    use gix::dir::walk::EmissionMode;
    let mode = if collapse {
        EmissionMode::CollapseDirectory
    } else {
        EmissionMode::Matching
    };
    let options = repo
        .dirwalk_options()
        .map_err(GitError::repository)?
        .emit_untracked(mode);
    untracked(repo, options, None)
}

fn untracked(
    repo: &gix::Repository,
    options: gix::dirwalk::Options,
    dirs: Option<&[RepoPath]>,
) -> Result<Vec<RepoPath>, GitError> {
    use gix::dir::entry::{Kind, Status};
    let patterns: Vec<_> = dirs
        .unwrap_or_default()
        .iter()
        .map(|p| {
            let mut literal = b":(top,literal)".to_vec();
            literal.extend_from_slice(p.as_bytes().strip_suffix(b"/").unwrap_or(p.as_bytes()));
            literal
        })
        .collect();
    let selected = dirs.map(Pathspecs::new);
    let index = repo.index_or_empty().map_err(GitError::repository)?;
    let mut found = gix::dir::walk::delegate::Collect::default();
    repo.dirwalk(
        &index,
        patterns.iter().map(|p| p.as_bstr()),
        &Default::default(),
        options,
        &mut found,
    )
    .map_err(GitError::repository)?;
    Ok(found
        .into_entries_by_path()
        .into_iter()
        .filter_map(|(entry, _)| {
            if entry.status != Status::Untracked {
                return None;
            }
            let mut path = entry.rela_path;
            match entry.disk_kind? {
                Kind::Repository => path.push(b'/'),
                Kind::Directory if selected.is_none() => path.push(b'/'),
                Kind::File | Kind::Symlink => {}
                _ => return None,
            }
            selected
                .as_ref()
                .is_none_or(|dirs| dirs.covers(&path))
                .then(|| RepoPath::from_bytes(&path))
        })
        .collect())
}

pub fn head_branch(path: &Path) -> Option<String> {
    let repo = open(path, false).ok()?;
    branch_state(&repo).ok()?.branch
}

/// Index reads here skip checksum verification.
fn read_index(index: &Path) -> Option<gix::index::File> {
    let options = gix::index::decode::Options {
        thread_limit: Some(1),
        ..Default::default()
    };
    gix::index::File::at(index, gix::hash::Kind::Sha1, true, options).ok()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexEntry {
    /// Zero for a merged entry, one to three for the sides of a conflict.
    pub stage: u32,
    pub mode: u32,
    pub oid: String,
}

/// Include all conflict stages and omit missing paths.
pub type IndexEntries = BTreeMap<RepoPath, Vec<IndexEntry>>;

/// `None` requests the streaming Git fallback.
pub fn gitlinks(index: &Path) -> Option<Vec<String>> {
    let file = read_index(index)?;
    if file.is_sparse() {
        // Let ls-files expand directory entries outside the sparse checkout.
        return None;
    }
    let mut links: Vec<_> = file
        .entries()
        .iter()
        .filter(|entry| entry.mode == Mode::COMMIT)
        .map(|entry| entry.path(&file).to_str_lossy().into_owned())
        .collect();
    links.dedup();
    Some(links)
}

pub(crate) fn submodule_paths(index: &Path) -> Result<Vec<RepoPath>, GitError> {
    // Skip decoding when neither a gitlink mode nor the shared-index extension is present.
    const GITLINK: [u8; 4] = Mode::COMMIT.bits().to_be_bytes();
    let bytes = match fs::read(index) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(GitError::io(index, &err)),
    };
    let holds = |what: &[u8]| memchr::memmem::find(&bytes, what).is_some();
    if !holds(&GITLINK) && !holds(b"link") {
        return Ok(Vec::new());
    }
    let file = read_index(index)
        .ok_or_else(|| GitError::repository(format!("the index {} is damaged", index.display())))?;
    Ok(file
        .entries()
        .iter()
        .filter(|entry| entry.mode == Mode::COMMIT)
        .map(|entry| RepoPath::from_bytes(entry.path(&file)))
        .collect())
}

pub(crate) fn git_dirs(worktree: &Path) -> Option<RepoPaths> {
    // Git strips only line endings. Trailing spaces belong to the path.
    let named = |text: &[u8]| -> Option<PathBuf> {
        let text = text.split(|&b| b == 0).next()?;
        gix::path::from_byte_slice(text.trim_end_with(|c| matches!(c, '\n' | '\r')))
            .ok()
            .map(Path::to_path_buf)
    };
    let dot_git = worktree.join(".git");
    let git_dir = if fs::metadata(&dot_git).ok()?.is_dir() {
        dot_git
    } else {
        worktree.join(named(fs::read(&dot_git).ok()?.strip_prefix(b"gitdir: ")?)?)
    };
    let common_dir = fs::read(git_dir.join("commondir"))
        .ok()
        .and_then(|text| named(&text))
        .map_or_else(|| git_dir.clone(), |dir| git_dir.join(dir));
    Some(RepoPaths {
        worktree: worktree.to_owned(),
        git_dir,
        common_dir,
    })
}

/// The fetch URL written into this checkout's own configuration. Do not discover a parent
/// repository or apply the user's URL rewrites when comparing a clone with its source.
pub fn checkout_origin(worktree: &Path) -> Option<String> {
    let dirs = git_dirs(worktree)?;
    let text = fs::read(dirs.common_dir.join("config")).ok()?;
    let config = gix::config::File::try_from(text.as_bstr()).ok()?;
    config
        .sections_by_name("remote")
        .into_iter()
        .flatten()
        .filter(|s| s.header().subsection_name() == Some(BStr::new("origin")))
        .find_map(|s| s.values("url").first().map(|url| url.to_str_lossy().into_owned()))
}

pub(crate) fn named_worktree(text: &[u8], git_dir: &Path) -> Result<Option<PathBuf>, GitError> {
    // Git does not follow includes for this setting.
    let config = gix::config::File::try_from(text.as_bstr()).map_err(GitError::repository)?;
    let Ok(dir) = config.raw_value("core.worktree") else {
        return Ok(None);
    };
    let dir = gix::path::from_byte_slice(&dir).map_err(GitError::repository)?;
    Ok(Some(git_dir.join(dir)))
}

/// A submodule's checkout, tags or upstream can move independently of the parent gitlink.
pub fn module_digest(path: &Path) -> Option<u64> {
    let repo = open(path, true).ok()?;
    let head = branch_state(&repo).ok()?;
    let mut digest = DefaultHasher::new();
    head.oid.hash(&mut digest);
    head.branch.hash(&mut digest);
    head.upstream.hash(&mut digest);
    if let Some(boundary) = repo.shallow_commits().ok()? {
        for commit in boundary.iter() {
            commit.hash(&mut digest);
        }
    }
    if let Some(upstream) = head.upstream
        && let Some(mut tracking) = repo.try_find_reference(upstream.as_str()).ok()?
    {
        tracking.follow_to_object().ok()?.hash(&mut digest);
    }
    for tag in repo.references().ok()?.tags().ok()? {
        let tag = tag.ok()?;
        tag.name().hash(&mut digest);
        tag.target().hash(&mut digest);
    }
    Some(digest.finish())
}

pub fn gitmodules_paths(text: &str) -> Vec<String> {
    gitmodules(text, |_, path| path)
}

pub(crate) fn gitmodules<T>(text: &str, mut row: impl FnMut(&str, String) -> T) -> Vec<T> {
    let Ok(config) = gix::config::File::try_from(text) else {
        return Vec::new();
    };
    config
        .sections_by_name("submodule")
        .into_iter()
        .flatten()
        .filter_map(|section| {
            let path = section.value("path")?.to_str_lossy().into_owned();
            if path.is_empty()
                || !Path::new(&path)
                    .components()
                    .all(|c| matches!(c, std::path::Component::Normal(_)))
            {
                return None;
            }
            let name = section.header().subsection_name()?.to_str_lossy();
            Some(row(&name, path))
        })
        .collect()
}

/// Ignore a worktree event only when neither a tracked path below it nor a containing
/// submodule can have changed. Sparse indexes and read errors need a full refresh.
pub(crate) fn untracked_paths(root: &Path, local: bool, mut paths: Vec<RepoPath>) -> Option<bool> {
    let repo = open(root, local).ok()?;
    let index = repo.index_or_empty().ok()?;
    if index.is_sparse() {
        return None;
    }
    let fold = repo.config_snapshot().boolean("core.ignorecase").unwrap_or(false);
    if !fold {
        // Index paths sort by byte. A directory prefix needs its own search because
        // a sibling like "build.log" can sort between "build" and "build/".
        let first = |key: &[u8]| -> Option<&[u8]> {
            let i = index.entries().partition_point(|entry| {
                let name: &[u8] = entry.path(&index);
                name < key
            });
            Some(index.entries().get(i)?.path(&index))
        };
        let tracked = |key: &[u8]| first(key).is_some_and(|name| name == key);
        return Some(paths.iter().all(|path| {
            let name = path.as_bytes();
            let dir = [name, b"/"].concat();
            !tracked(name)
                && !first(&dir).is_some_and(|entry| entry.starts_with(&dir))
                && !memchr::memchr_iter(b'/', name).any(|i| tracked(&name[..i]))
        }));
    }

    // Case-folded paths no longer have index order.
    for path in &mut paths {
        if !path.as_bytes().is_ascii() {
            return None;
        }
        *path = RepoPath::from_bytes(&path.as_bytes().to_ascii_lowercase());
    }
    let selected = Pathspecs::new(&paths);
    let mut name = Vec::new();
    for entry in index.entries() {
        name.clear();
        name.extend_from_slice(entry.path(&index));
        name.make_ascii_lowercase();
        if selected.covers(&name)
            || entry.mode == Mode::COMMIT
                && paths.iter().any(|path| {
                    path.as_bytes()
                        .strip_prefix(name.as_slice())
                        .is_some_and(|rest| rest.starts_with(b"/"))
                })
        {
            return Some(false);
        }
    }
    Some(true)
}

/// An empty path selects the root. `None` defers to Git for sparse or unreadable indexes.
pub(crate) fn index_entries(index: &Path, paths: &[RepoPath]) -> Option<IndexEntries> {
    if let Err(err) = fs::symlink_metadata(index) {
        return (err.kind() == io::ErrorKind::NotFound).then(IndexEntries::new);
    }
    let file = read_index(index)?;
    if file.is_sparse() {
        return None;
    }
    let all = paths.iter().any(|p| p.as_bytes().is_empty());
    let selected = Pathspecs::new(paths);
    let mut entries = IndexEntries::new();
    for entry in file.entries() {
        let path = entry.path(&file);
        if all || selected.covers(path) {
            entries
                .entry(RepoPath::from_bytes(path))
                .or_default()
                .push(IndexEntry {
                    stage: entry.stage_raw(),
                    mode: entry.mode.bits(),
                    oid: entry.id.to_string(),
                });
        }
    }
    Some(entries)
}

/// Ignore stat data and excluded paths to detect unrelated index changes.
/// A missing index is empty. `None` means the index could not be read.
pub(crate) fn index_digest(index: &Path, excluded: &Pathspecs<'_>) -> Option<u64> {
    let mut digest = DefaultHasher::new();
    if let Err(err) = fs::symlink_metadata(index) {
        return (err.kind() == io::ErrorKind::NotFound).then(|| digest.finish());
    }
    let file = read_index(index)?;
    for entry in file.entries() {
        let path = entry.path(&file);
        if excluded.covers(path) {
            continue;
        }
        digest.write(path);
        digest.write_u8(0);
        digest.write(entry.id.as_slice());
        digest.write_u32(entry.mode.bits());
        digest.write_u32(entry.stage_raw());
        digest.write_u32((entry.flags & MEANINGFUL_FLAGS).bits());
    }
    Some(digest.finish())
}

/// Stale stat data and entries written in the index's own second can force `git status`
/// to rehash unchanged files. Paths already reported as changed do not count.
pub(crate) fn index_needs_refresh(worktree: &Path, index: &Path, changed: &Pathspecs<'_>) -> Option<bool> {
    let file = read_index(index)?;
    let options = stat::Options::default();
    let timestamp = file.timestamp();
    Some(file.entries().iter().any(|entry| {
        let checked = entry.stage_raw() == 0
            && !entry.flags.intersects(MEANINGFUL_FLAGS)
            && matches!(entry.mode, Mode::FILE | Mode::FILE_EXECUTABLE | Mode::SYMLINK);
        let path = entry.path(&file);
        if !checked || changed.covers(path) {
            return false;
        }
        let on_disk = gix::path::from_bstr(path)
            .ok()
            .and_then(|path| gix::index::fs::Metadata::from_path_no_follow(&worktree.join(path)).ok())
            .and_then(|meta| Stat::from_fs(&meta).ok());
        // A file that cannot be read is a change git reports, not stale stat data.
        on_disk.is_some_and(|on_disk| {
            !entry.stat.matches(&on_disk, options) || entry.stat.is_racy(timestamp, options)
        })
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn untracked_previews_honor_ignores_and_directory_mode() {
        let root = ned_platform::test_tools::Scratch::new("untracked-preview").unwrap();
        let repo = gix::init(&root).unwrap();
        fs::create_dir(root.join("notes")).unwrap();
        fs::write(root.join("notes/draft"), "soup").unwrap();
        fs::write(root.join("notes/private"), "hidden").unwrap();
        fs::write(root.join(".git/info/exclude"), "private\n").unwrap();
        assert_eq!(
            untracked_preview(&repo, true).unwrap(),
            [RepoPath::from("notes/")]
        );
        assert_eq!(
            untracked_preview(&repo, false).unwrap(),
            [RepoPath::from("notes/draft")]
        );
        assert_eq!(
            untracked_in(&repo, &[RepoPath::from("notes/")]).unwrap(),
            [RepoPath::from("notes/draft")]
        );
    }

    #[test]
    fn a_checkouts_origin_is_its_first_fetch_url() {
        let root = ned_platform::test_tools::Scratch::new("checkout-origin").unwrap();
        fs::create_dir(root.join(".git")).unwrap();
        fs::write(
            root.join(".git/config"),
            "[remote \"other\"]\nurl = other\n[remote \"origin\"]\nurl = \"first url\"\nurl = second\n",
        )
        .unwrap();
        assert_eq!(checkout_origin(&root).as_deref(), Some("first url"));
        let nested = root.join("nested");
        fs::create_dir(&nested).unwrap();
        assert_eq!(checkout_origin(&nested), None);
    }
}
