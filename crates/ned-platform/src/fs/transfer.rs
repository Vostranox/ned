// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

use std::io;
use std::path::{Path, PathBuf};

use super::{CopyOpts, FileKind, Stat, Vfs, atomic, ssh};

/// The directory entry seen before asking whether to replace it.
#[derive(Debug)]
pub struct Destination {
    path: PathBuf,
    existing: Option<Approved>,
}

impl Destination {
    /// Inspects the final entry, including a dangling link.
    pub async fn inspect(fs: &dyn Vfs, path: PathBuf) -> io::Result<Self> {
        let stat = super::if_present(move_stat(fs, &path).await)?;
        let existing = approve(fs, &path, stat).await?;
        Ok(Self { path, existing })
    }

    /// Use a batched, non-following lookup, filling in missing identities as in `inspect`.
    pub async fn from_lookup(fs: &dyn Vfs, path: PathBuf, entry: Option<Stat>) -> io::Result<Self> {
        let stat = match entry {
            Some(entry) if entry.id.is_none() => Some(move_stat(fs, &path).await?),
            other => other,
        };
        let existing = approve(fs, &path, stat).await?;
        Ok(Self { path, existing })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn kind(&self) -> Option<FileKind> {
        self.existing.as_ref().map(|old| old.stat.kind)
    }

    pub fn linked_file(&self) -> Option<super::FileId> {
        let stat = &self.existing.as_ref()?.stat;
        stat.id.filter(|_| stat.kind == FileKind::File && stat.nlink > 1)
    }

    /// Claim all approved names of one inode before unlinking any of them.
    /// Each rename can change ctime on every name, but keeps the link count.
    pub async fn publish_replacements(fs: &dyn Vfs, moves: &[(&Self, PathBuf)]) -> io::Result<()> {
        let (first, _) = moves.first().ok_or(io::ErrorKind::InvalidInput)?;
        let initial = first.existing.as_ref().ok_or(io::ErrorKind::InvalidInput)?;
        if moves.len() > 1 && first.linked_file().is_none() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut claims = Vec::new();
        let mut installed = 0;
        let mut last = initial.stat.clone();
        let mut result: io::Result<()> = async {
            for (dest, from) in moves {
                if dest.linked_file() != first.linked_file() || !ssh::same_host(first.path(), dest.path()) {
                    return Err(io::ErrorKind::InvalidInput.into());
                }
                let old = dest.existing.as_ref().ok_or(io::ErrorKind::InvalidInput)?;
                if old.stat.kind == FileKind::Dir {
                    return Err(io::ErrorKind::IsADirectory.into());
                }
                if old.stat.entry_time != initial.stat.entry_time {
                    return Err(io::Error::other("destination changed during move"));
                }
                if move_stat(fs, from).await?.kind == FileKind::Dir {
                    return Err(io::ErrorKind::NotADirectory.into());
                }
                let (claim, entry) = old.claim(fs, dest.path(), last.entry_time).await?;
                last = entry;
                claims.push(claim);
            }
            for (dest, from) in moves {
                fs.publish_staged(from, dest.path()).await?;
                installed += 1;
            }
            Ok(())
        }
        .await;
        // Check the old names together. Restoring or removing the first hard
        // link would change the status time on all the others.
        let mut cleanup = installed;
        for claim in &claims[..installed] {
            if let Err(left) = initial.check_claim(fs, claim, &last).await {
                cleanup = 0;
                result = Err(match result {
                    Err(err) => super::ops::left_behind(&err, claim, &left),
                    Ok(()) => io::Error::other(format!("Kept {}: {left}", claim.display())),
                });
                break;
            }
        }
        if let Err(mut err) = result {
            // Only restore vacant names. An installed file or a concurrent
            // arrival must never be removed to make room for a rollback.
            for (claim, (dest, _)) in claims.iter().zip(moves).skip(installed) {
                err = restore_move(fs, claim, dest.path(), err).await;
            }
            result = Err(err);
        }
        for claim in &claims[..cleanup] {
            if let Err(left) = fs.remove_file(claim).await {
                result = Err(match result {
                    Err(err) => super::ops::left_behind(&err, claim, &left),
                    Ok(()) => io::Error::other(format!("Could not remove {}: {left}", claim.display())),
                });
            }
        }
        result
    }

    /// Let the move finish even if the caller stops waiting.
    pub async fn move_from(&self, fs: &dyn Vfs, from: &Path) -> io::Result<()> {
        let Some(old) = &self.existing else {
            return fs.move_new(from, &self.path).await;
        };
        let source = move_stat(fs, from).await?;
        if from == self.path
            || (source.id.is_some() && source.id == old.stat.id && ssh::same_host(from, &self.path))
        {
            return Ok(());
        }
        match (source.kind, old.stat.kind) {
            (FileKind::Dir, FileKind::Dir) => {}
            (FileKind::Dir, _) => return Err(io::ErrorKind::NotADirectory.into()),
            (_, FileKind::Dir) => return Err(io::ErrorKind::IsADirectory.into()),
            _ => {}
        }
        old.replace(fs, from, &self.path).await
    }

    /// Let the copy finish even if the caller stops waiting.
    pub async fn copy_from(&self, fs: &dyn Vfs, from: &Path) -> io::Result<()> {
        let same_host = ssh::same_host(from, &self.path);
        if let Some(old) = &self.existing {
            if old.stat.kind == FileKind::Dir {
                return Err(io::ErrorKind::IsADirectory.into());
            }
            if from == self.path
                || (old.stat.id.is_some() && same_host && fs.stat(from).await?.id == old.stat.id)
            {
                return Err(io::ErrorKind::InvalidInput.into());
            }
        } else if same_host {
            return fs.copy(from, &self.path, CopyOpts::default()).await.map(drop);
        }
        // Copy before moving the old entry. A cross-host copy uses a save that follows links,
        // so give it a private name even when the destination looked free.
        let staged = atomic::temp_path(&atomic::parent_of(&self.path)?, Path::new("incoming"))?;
        fs.copy(from, &staged, CopyOpts::default()).await?;
        let result = match &self.existing {
            Some(old) => old.replace(fs, &staged, &self.path).await,
            None => fs.move_new(&staged, &self.path).await,
        };
        if result.is_err() {
            let _ = fs.remove_file(&staged).await;
        }
        result
    }
}

fn ids_follow_entries(path: &Path) -> bool {
    !ssh::is_remote(path) && super::ops::ids_follow_entries(path)
}

/// Only a regular file can supply a missing identity through a following lookup.
pub(super) async fn move_stat(fs: &dyn Vfs, path: &Path) -> io::Result<Stat> {
    let mut entry = fs.lstat(path).await?;
    if entry.kind == FileKind::File && !entry.is_link() && entry.id.is_none() {
        entry = fs.stat(path).await?;
        entry.id.ok_or(io::ErrorKind::Unsupported)?;
        let now = fs.lstat(path).await?;
        if now.kind != FileKind::File || now.is_link() {
            return Err(io::Error::other("file changed during move"));
        }
    }
    if entry.id.is_none() && !ssh::is_remote(path) {
        return Err(io::ErrorKind::Unsupported.into());
    }
    Ok(entry)
}

/// A rename can change Windows execute bits (derived from the extension)
/// and FAT or exFAT file IDs (derived from the directory entry location).
pub(super) fn claimed_unchanged(original: &Stat, claimed: &Stat, claim: &Path) -> bool {
    let kept = |stat: &Stat| Stat {
        mode: if cfg!(windows) && stat.kind == FileKind::File {
            stat.mode & !0o111
        } else {
            stat.mode
        },
        id: None,
        ..stat.clone()
    };
    kept(original) == kept(claimed) && (claimed.id == original.id || ids_follow_entries(claim))
}

/// Restore only to a free name. Another writer may have reclaimed it.
pub(super) async fn restore_move(fs: &dyn Vfs, claim: &Path, path: &Path, err: io::Error) -> io::Error {
    match fs.move_new(claim, path).await {
        Ok(()) => err,
        Err(restore) => io::Error::new(
            err.kind(),
            format!(
                "{err}. The original is at {} because restoring it failed: {restore}",
                claim.display()
            ),
        ),
    }
}

/// Where renaming changes the file ID, the hash distinguishes files of equal size and mtime.
/// A replacement between stat and hashing by name can still pass both checks.
#[derive(Debug)]
pub(super) struct Approved {
    pub(super) stat: Stat,
    hash: Option<u128>,
}

pub(super) async fn approve(fs: &dyn Vfs, path: &Path, stat: Option<Stat>) -> io::Result<Option<Approved>> {
    let Some(stat) = stat else {
        return Ok(None);
    };
    let hash = if stat.kind == FileKind::File && ids_follow_entries(path) {
        Some(content_hash(fs, path).await?)
    } else {
        None
    };
    Ok(Some(Approved { stat, hash }))
}

pub(super) async fn content_hash(fs: &dyn Vfs, path: &Path) -> io::Result<u128> {
    hash_up_to(fs, path, u64::MAX).await
}

pub(super) async fn hash_up_to(fs: &dyn Vfs, path: &Path, limit: u64) -> io::Result<u128> {
    let reader = io::Read::take(fs.open_reader(path).await?, limit);
    tokio::task::spawn_blocking(move || super::ops::content_hash(reader))
        .await
        .map_err(|err| io::Error::other(format!("the hash stopped: {err}")))?
}

impl Approved {
    /// Recheck after moving the old entry aside to catch replacements during the rename.
    async fn claim(
        &self,
        fs: &dyn Vfs,
        to: &Path,
        expected_time: Option<std::time::SystemTime>,
    ) -> io::Result<(PathBuf, Stat)> {
        // A claim changes ctime, so check the original timestamp before the rename.
        let now = move_stat(fs, to).await?;
        if now != self.stat || now.entry_time != expected_time {
            return Err(io::Error::other("destination changed during move"));
        }
        let claim = atomic::temp_path(&atomic::parent_of(to)?, Path::new("previous"))?;
        fs.move_new(to, &claim).await?;
        let checked = async {
            let entry = move_stat(fs, &claim).await?;
            if !claimed_unchanged(&self.stat, &entry, &claim)
                || (self.hash.is_some() && Some(content_hash(fs, &claim).await?) != self.hash)
            {
                return Err(io::Error::other("destination changed during move"));
            }
            if entry.kind == FileKind::Dir && fs.entry_count(&claim, 1).await? != 0 {
                return Err(io::ErrorKind::DirectoryNotEmpty.into());
            }
            Ok(entry)
        }
        .await;
        match checked {
            Ok(entry) => Ok((claim, entry)),
            Err(err) => Err(restore_move(fs, &claim, to, err).await),
        }
    }

    /// An open handle can still write to the old destination while the new one is installed.
    async fn check_claim(&self, fs: &dyn Vfs, claim: &Path, claimed: &Stat) -> io::Result<()> {
        let now = move_stat(fs, claim).await?;
        if now != *claimed
            || now.entry_time != claimed.entry_time
            || (self.hash.is_some() && Some(content_hash(fs, claim).await?) != self.hash)
        {
            return Err(io::Error::other("destination changed during move"));
        }
        Ok(())
    }

    async fn remove_claim(&self, fs: &dyn Vfs, claim: &Path, claimed: &Stat) -> io::Result<()> {
        self.check_claim(fs, claim, claimed).await?;
        if claimed.kind == FileKind::Dir {
            fs.remove_empty_dir(claim).await
        } else {
            fs.remove_file(claim).await
        }
    }

    pub(super) async fn replace(&self, fs: &dyn Vfs, from: &Path, to: &Path) -> io::Result<()> {
        let (claim, claimed) = self.claim(fs, to, self.stat.entry_time).await?;
        if let Err(err) = fs.move_new(from, to).await {
            return Err(restore_move(fs, &claim, to, err).await);
        }
        // The new file is in place. A leftover of the old one must not fail the move.
        if let Err(err) = self.remove_claim(fs, &claim, &claimed).await {
            tracing::warn!(target: "ned_platform", "could not remove the replaced {}: {err}", claim.display());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::test_tools::Scratch;

    #[tokio::test]
    async fn replacing_both_names_of_a_linked_file_cleans_up_both_claims() {
        let vfs = super::super::LocalVfs::new(ned_base::CpuPool::new(ned_base::PoolConfig {
            cpu_permits: 1,
            io_workers: 1,
        }));
        let dir = Scratch::new("transfer-linked").unwrap();
        let [a, b, x, y] = ["a", "b", "x", "y"].map(|name| dir.join(name));
        fs::write(&a, "old").unwrap();
        fs::hard_link(&a, &b).unwrap();
        fs::write(&x, "first").unwrap();
        fs::write(&y, "second").unwrap();
        let first = Destination::inspect(&vfs, a.clone()).await.unwrap();
        let second = Destination::inspect(&vfs, b.clone()).await.unwrap();
        Destination::publish_replacements(&vfs, &[(&first, x), (&second, y)])
            .await
            .unwrap();
        assert_eq!(fs::read(a).unwrap(), b"first");
        assert_eq!(fs::read(b).unwrap(), b"second");
        assert_eq!(fs::read_dir(&*dir).unwrap().count(), 2);
    }

    #[tokio::test]
    async fn cleanup_keeps_a_replaced_file_edited_through_an_open_handle() {
        use std::io::Write as _;
        let vfs = super::super::LocalVfs::new(ned_base::CpuPool::new(ned_base::PoolConfig {
            cpu_permits: 1,
            io_workers: 1,
        }));
        let dir = Scratch::new("transfer-edited").unwrap();
        let to = dir.join("target");
        fs::write(&to, b"old").unwrap();
        let mut writer = fs::OpenOptions::new().append(true).open(&to).unwrap();
        let old = Destination::inspect(&vfs, to.clone())
            .await
            .unwrap()
            .existing
            .unwrap();
        let (claim, claimed) = old.claim(&vfs, &to, old.stat.entry_time).await.unwrap();
        fs::write(&to, b"new").unwrap();
        writer.write_all(b" and edited").unwrap();
        drop(writer);
        old.remove_claim(&vfs, &claim, &claimed).await.unwrap_err();
        assert_eq!(fs::read(claim).unwrap(), b"old and edited");
        assert_eq!(fs::read(to).unwrap(), b"new");
    }

    #[tokio::test]
    async fn neither_copy_nor_move_replaces_a_late_arrival_or_a_changed_entry() {
        let vfs = super::super::LocalVfs::new(ned_base::CpuPool::new(ned_base::PoolConfig {
            cpu_permits: 1,
            io_workers: 1,
        }));
        let dir = Scratch::new("transfer").unwrap();
        let from = dir.join("source");
        let to = dir.join("target");
        fs::write(&from, "mine").unwrap();
        let vacant = Destination::inspect(&vfs, to.clone()).await.unwrap();
        assert_eq!(vacant.kind(), None);
        fs::write(&to, "first").unwrap();
        let approved = Destination::inspect(&vfs, to.clone()).await.unwrap();
        assert_eq!(approved.kind(), Some(FileKind::File));
        fs::rename(&to, dir.join("original")).unwrap();
        fs::write(&to, "someone else's").unwrap();
        for destination in [vacant, approved] {
            assert!(destination.copy_from(&vfs, &from).await.is_err());
            assert_eq!(fs::read(&to).unwrap(), b"someone else's");
            assert!(destination.move_from(&vfs, &from).await.is_err());
            assert_eq!(fs::read(&to).unwrap(), b"someone else's");
            assert_eq!(fs::read(&from).unwrap(), b"mine");
        }
        let current = Destination::inspect(&vfs, to.clone()).await.unwrap();
        current.move_from(&vfs, &from).await.unwrap();
        assert_eq!(fs::read(&to).unwrap(), b"mine");
        assert!(!from.exists());
    }
}
