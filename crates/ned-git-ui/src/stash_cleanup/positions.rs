// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The later diff supplies only positions for PatchBuilder. Keep file and hunk
//! headers and the sign of each body line, even when one line exceeds the
//! capture limit. No working-file text from this diff goes into the patch.

use std::ffi::OsString;

use ned_base::{BatchLimits, CancelToken, batch_reader};
use ned_core::{AsyncCx, CmdError};
use ned_git::cli::Invocation;
use ned_git::ops::{DiffQuery, path_batches};
use ned_git::parse::diff::{self, DiffSet, LineKind};
use ned_git::repo::{StreamDecoder, StreamQuery};
use ned_git::{GitError, PatchError, RepoHandle};

use crate::{sections, stash, suffixes, wip};

/// Reading the tree into a fresh index removes stat data, assume-unchanged
/// and skip-worktree bits. Compare only the paths the reverse patch touches.
pub(super) async fn later(
    core: &AsyncCx,
    repo: &RepoHandle,
    index: &str,
    staged: &DiffSet,
) -> Result<DiffSet, CmdError> {
    let names: Vec<_> = staged.files.iter().map(|file| file.path.to_os_string()).collect();
    let cancel = core.work_cancel().unwrap_or_else(CancelToken::detached);
    wip::on_temp_index(core, repo, async |temp| {
        let read = ["read-tree", "--reset", "-i", "--no-sparse-checkout", index];
        stash::plumb(repo, Some(temp), &read, None).await?;
        let path = suffixes::git_path(&repo.paths().worktree, temp)?;
        let mut later = DiffSet::default();
        for batch in path_batches(&names) {
            let args = [
                "diff",
                "--no-renames",
                "--unified=0",
                "--inter-hunk-context=0",
                "--",
            ]
            .map(OsString::from)
            .into_iter()
            .chain(batch.iter().cloned());
            let inv = DiffQuery::new(args)
                .invocation()
                .env("GIT_INDEX_FILE", Some(path.clone()));
            let (sink, mut batches) = batch_reader::<DiffSet>(BatchLimits::BYTES);
            let handle = repo.stream(Positions(inv), sink, cancel.clone());
            while let Some(batch) = batches.recv().await {
                later.files.extend(batch.files);
            }
            handle.finished().await.map_err(sections::git_error)?;
        }
        Ok(later)
    })
    .await
}

struct Positions(Invocation);

impl StreamQuery for Positions {
    type Batch = DiffSet;

    fn invocation(&self) -> Invocation {
        self.0.clone()
    }

    fn decoder(&self) -> Box<dyn StreamDecoder<DiffSet>> {
        Box::new(Lines::default())
    }
}

#[derive(Default)]
struct Lines {
    patch: Vec<u8>,
    in_hunk: bool,
    body: bool,
    continued: bool,
}

impl StreamDecoder<DiffSet> for Lines {
    fn push(&mut self, chunk: &[u8]) -> Result<Option<DiffSet>, GitError> {
        for part in chunk.split_inclusive(|&b| b == b'\n') {
            if !self.continued {
                // A new "diff --git" ends the previous hunk. Inside a hunk
                // even lines starting with "---" and "+++" are body lines.
                match part[0] {
                    b'd' => self.in_hunk = false,
                    b'@' => self.in_hunk = true,
                    _ => {}
                }
                self.body = self.in_hunk && part[0] != b'@';
                if self.body {
                    self.patch.extend([part[0], b'\n']);
                }
            }
            if !self.body {
                self.patch.extend_from_slice(part);
            }
            self.continued = !part.ends_with(b"\n");
        }
        Ok(None)
    }

    fn finish(self: Box<Self>) -> Result<Option<DiffSet>, GitError> {
        if self.continued {
            return Err(PatchError::Truncated.into());
        }
        let diff = diff::parse(&self.patch.into());
        for file in &diff.files {
            if file.minus_line().is_some() && file.hunks.is_empty() {
                return Err(PatchError::Truncated.into());
            }
            for hunk in &file.hunks {
                let mut counts = (0, 0);
                for line in file.hunk_lines(hunk) {
                    match line.kind {
                        LineKind::Added => counts.1 += 1,
                        LineKind::Removed => counts.0 += 1,
                        LineKind::Context => {
                            counts.0 += 1;
                            counts.1 += 1;
                        }
                        LineKind::NoNewline => {}
                    }
                }
                if counts == (0, 0) || counts != (hunk.old.1, hunk.new.1) {
                    return Err(PatchError::Truncated.into());
                }
            }
        }
        Ok(Some(diff))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ned_git::PatchBuilder;
    use tokio_util::bytes::Bytes;

    #[test]
    fn large_append_keeps_positions_on_both_sides_of_a_file_boundary() {
        let mut lines = Box::<Lines>::default();
        let header = b"diff --git a a\n--- a\n+++ a\n@@ -20,0 +21 @@\n+";
        for part in header.chunks(3) {
            lines.push(part).unwrap();
        }
        let chunk = vec![b'x'; 64 * 1024];
        for _ in 0..1025 {
            lines.push(&chunk).unwrap();
        }
        assert!(lines.patch.len() <= header.len() + 1);
        lines
            .push(b"\ndiff --git b b\n--- b\n+++ b\n@@ -1,0 +2 @@\n+++ inserted\n")
            .unwrap();
        let later = lines.finish().unwrap().unwrap();
        let staged = diff::parse(&Bytes::from_static(
            b"diff --git a a\n--- a\n+++ a\n@@ -5,3 +5,3 @@\n x\n-old\n+new\n y\n\
              diff --git b b\n--- b\n+++ b\n@@ -5,3 +5,3 @@\n x\n-old\n+new\n y\n",
        ));
        let patches = PatchBuilder::new(&staged).undoing_below(&later);
        let work = diff::parse(&patches.files(&[0, 1]).unwrap());
        assert_eq!(work.files[0].hunks[0].new, (5, 3));
        assert_eq!(work.files[1].hunks[0].new, (6, 3));
    }

    #[test]
    fn a_short_hunk_cannot_supply_a_shift() {
        for end in [b"+one".as_slice(), b"+one\n"] {
            let mut lines = Box::<Lines>::default();
            lines
                .push(b"diff --git a a\n--- a\n+++ a\n@@ -1,0 +2,2 @@\n")
                .unwrap();
            lines.push(end).unwrap();
            assert_eq!(lines.finish(), Err(GitError::Patch(PatchError::Truncated)));
        }
    }
}
