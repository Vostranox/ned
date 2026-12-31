// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Partial file-name completion. If a directory does not exist as typed, each segment expands
//! as a prefix of the directories at that level. For example, `sr/li/` can list `src/lib/`.
//! An exact directory takes precedence. Read ambiguous prefixes in batches of [`MAX_DIRS`].
//! Word delimiters can skip intervening text within a name: `c-m` matches `copy-mode`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures_util::future::join_all;
use ned_base::CancelToken;
use ned_core::runtime::TaskScope;
use ned_core::{CmdError, Cx};
use ned_platform::fs::{FileKind, Vfs};
use ned_platform::path::Style;

use super::builtin::{self, Listing, Made};
use super::{CandidateSink, Category, Source, SourceRequest};
use crate::history;

pub const MAX_DIRS: usize = 64;
const DELIMITERS: &str = "-_.:| ";

pub struct PartialSource {
    typed: String,
    dir_only: bool,
}

impl PartialSource {
    pub fn new(typed: &str, dir_only: bool) -> PartialSource {
        PartialSource {
            typed: typed.to_owned(),
            dir_only,
        }
    }
}

impl Source for PartialSource {
    fn name(&self) -> &str {
        "files"
    }

    fn category(&self) -> Category {
        Category::File
    }

    fn start(&self, cx: &mut Cx<'_>, req: SourceRequest, sink: CandidateSink) -> Result<(), CmdError> {
        let vfs = Arc::clone(&cx.services().vfs);
        let cpu = cx.services().cpu.clone();
        let ranks = Arc::new(history::frecency_ranks(&cx.services().store));
        let dir_only = self.dir_only;
        let (root, segments) = root_of(&self.typed, &req.dir);
        cx.spawn(TaskScope::Detached, "complete.partial", move |_| {
            Box::pin(async move {
                let dirs = expand(&*vfs, root, &segments, &req.cancel).await;
                for batch in dirs.chunks(MAX_DIRS) {
                    if req.cancel.is_cancelled() || sink.is_closed() {
                        return;
                    }
                    let reads = batch
                        .iter()
                        .map(|(_, dir)| builtin::list(&*vfs, dir, &req.cancel));
                    let listings = batch
                        .iter()
                        .zip(join_all(reads).await)
                        .filter_map(|((shown, dir), listed)| {
                            Some(Listing {
                                shown: shown.clone(),
                                dir: dir.clone(),
                                listed: listed?,
                            })
                        })
                        .collect();
                    let made = Made {
                        dir_only,
                        ranks: Arc::clone(&ranks),
                        extra: Vec::new(),
                    };
                    builtin::deliver_listings(&cpu, listings, made, &req.cancel, sink.clone()).await;
                }
            })
        });
        Ok(())
    }
}

/// Keep the displayed root separate from the resolved directory, especially for `~/`.
fn root_of(typed: &str, base: &Path) -> ((String, PathBuf), Vec<String>) {
    let active = &typed[ned_platform::path::restart_in(typed, Style::HOST)..];
    let typed = ned_platform::path::prompt_path_in(active, Style::HOST);
    let typed = typed.as_ref();
    let home = || ned_platform::dirs::home().unwrap_or_default();
    let (root, rest) = if typed == "~" {
        (("~/".to_owned(), home()), "")
    } else if let Some(rest) = typed.strip_prefix("~/") {
        (("~/".to_owned(), home()), rest)
    } else if let Some(root) = absolute_root(typed) {
        // `/`, and on Windows a drive's root (`C:/`) or a share (`//server/share/`).
        let (prefix, rest) = typed.split_at(root);
        let mut shown = ned_platform::path::prompt_path_in(prefix, Style::HOST).into_owned();
        if !shown.ends_with(|c| Style::HOST.is_separator(c)) {
            shown.push('/');
        }
        ((shown, PathBuf::from(prefix)), rest)
    } else {
        ((String::new(), base.to_path_buf()), typed)
    };
    let segments = rest
        .split(|c| Style::HOST.is_separator(c))
        .filter(|segment| !segment.is_empty())
        .map(str::to_owned)
        .collect();
    (root, segments)
}

fn absolute_root(typed: &str) -> Option<usize> {
    let root = ned_platform::path::root_len_in(typed, Style::HOST);
    let absolute = typed.starts_with('/') || ned_platform::path::is_absolute_in(typed, Style::HOST);
    (root > 0 && absolute).then_some(root)
}

async fn expand(
    vfs: &dyn Vfs,
    root: (String, PathBuf),
    segments: &[String],
    cancel: &CancelToken,
) -> Vec<(String, PathBuf)> {
    let mut dirs = vec![root];
    for segment in segments {
        let mut next = Vec::new();
        let parts = words(segment);
        for (shown, dir) in &dirs {
            if cancel.is_cancelled() {
                return Vec::new();
            }
            let literal = dir.join(segment);
            let Ok(stat) = ned_core::command::cancellable(cancel, vfs.stat(&literal)).await else {
                return Vec::new();
            };
            if stat.is_ok_and(|stat| stat.kind == FileKind::Dir) {
                next.push((format!("{shown}{segment}/"), literal));
                continue;
            }
            let Some(listed) = builtin::list(vfs, dir, cancel).await else {
                continue;
            };
            for child in listed.iter().filter(|entry| entry.is_dir()) {
                if cancel.is_cancelled() {
                    return Vec::new();
                }
                let name = child.os_name().to_string_lossy();
                if begins(&parts, &name) {
                    next.push((format!("{shown}{name}/"), dir.join(child.os_name())));
                }
            }
        }
        dirs = next;
        if dirs.is_empty() {
            break;
        }
    }
    dirs
}

fn begins(words: &[&str], name: &str) -> bool {
    let Some((first, later)) = words.split_first() else {
        return true;
    };
    let Some(mut rest) = name.strip_prefix(first) else {
        return false;
    };
    for word in later {
        match rest.find(word) {
            Some(at) => rest = &rest[at + word.len()..],
            None => return false,
        }
    }
    true
}

/// Split `typed` before each delimiter after the first character (`src-l` becomes `src`, `-l`).
fn words(typed: &str) -> Vec<&str> {
    let mut words = Vec::new();
    let mut start = 0;
    for (at, c) in typed.char_indices().skip(1) {
        if DELIMITERS.contains(c) {
            words.push(&typed[start..at]);
            start = at;
        }
    }
    words.push(&typed[start..]);
    words
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_parts_start_at_home_the_root_or_the_directory() {
        let base = Path::new("/work");
        let home = ned_platform::dirs::home().unwrap_or_default();
        assert_eq!(
            root_of("~/.e/l/", base),
            (("~/".to_owned(), home), vec![".e".to_owned(), "l".to_owned()])
        );
        assert_eq!(
            root_of("/u/sh/", base),
            (
                ("/".to_owned(), PathBuf::from("/")),
                vec!["u".to_owned(), "sh".to_owned()]
            )
        );
        assert_eq!(
            root_of("sr/", base),
            ((String::new(), PathBuf::from("/work")), vec!["sr".to_owned()])
        );
        assert_eq!(
            root_of("/x//u/", base).1,
            vec!["u".to_owned()],
            "`//` starts again"
        );
    }
}
