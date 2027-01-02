// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Directory searches use the CPU pool locally and `fd` on remote hosts.
//! Both include hidden and ignored files but exclude `.git`.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use futures_util::future::LocalBoxFuture;
use ned_base::{BatchSink, BufferId, CancelToken, CpuBudget, Prio};
use ned_core::buffer::provider::Refresh;
use ned_core::command::{ArgSpec, ArgValue, Args, CmdResult, Initial, Invocation, StaticPlace};
use ned_core::list::{self, Visit};
use ned_core::prompt::{Asker, ask};
use ned_core::redisplay::modeline::WorkNotice;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{AsyncCx, CmdError, Cx};
use ned_search::walk::{EntryKind, FdQuery, IgnoreMode, KindFilter, WalkError, fd};

use crate::buffer::{
    self, FILES_KIND, FileSet, Search, SearchProgress, Source, Spot, here, place_after_render, place_later,
    state,
};
use crate::marks::{self, MARKED};

// Show the first hits immediately, then take everything collected during each redraw.
// Walkers share I/O workers with listing reads, so they must never wait for a redraw.
const PATH_BATCHES: ned_base::BatchLimits = ned_base::BatchLimits {
    max_weight: usize::MAX,
    ..ned_base::BatchLimits::ITEMS
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FdInput {
    /// The regexps, every one of which must match the full path.
    pub patterns: Vec<String>,
    /// Match any requested extension, or all files if empty.
    pub extensions: Vec<String>,
    pub kinds: KindFilter,
}

pub fn parse_input(input: &str) -> Result<FdInput, CmdError> {
    let input = input.trim();
    let (patterns, options) = match input.find(" -") {
        _ if input.starts_with('-') => ("", input),
        Some(at) => (&input[..at], &input[at..]),
        None => (input, ""),
    };
    let mut parsed = FdInput {
        patterns: patterns
            .split(',')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(str::to_owned)
            .collect(),
        extensions: Vec::new(),
        kinds: KindFilter::ALL,
    };
    let mut typed_kinds = None::<KindFilter>;
    let mut words = options.split_whitespace();
    while let Some(word) = words.next() {
        let (flag, glued) = split_flag(word);
        let mut value = || {
            glued
                .map(str::to_owned)
                .or_else(|| words.next().map(str::to_owned))
                .ok_or_else(|| CmdError::user(format!("fd option {flag} needs a value")))
        };
        match flag {
            "-e" | "--extension" => parsed
                .extensions
                .push(value()?.trim_start_matches('.').to_owned()),
            "-t" | "--type" => {
                let kinds = typed_kinds.get_or_insert(KindFilter {
                    files: false,
                    dirs: false,
                    symlinks: false,
                    others: false,
                });
                match value()?.as_str() {
                    "f" | "file" => kinds.files = true,
                    "d" | "dir" | "directory" => kinds.dirs = true,
                    "l" | "symlink" => kinds.symlinks = true,
                    other => return Err(CmdError::user(format!("Unsupported fd type: {other}"))),
                }
            }
            other => return Err(CmdError::user(format!("Unsupported fd option: {other}"))),
        }
    }
    if let Some(kinds) = typed_kinds {
        parsed.kinds = kinds;
    }
    Ok(parsed)
}

/// A flag and the value glued to it (`-ers`, `--type=f`).
fn split_flag(word: &str) -> (&str, Option<&str>) {
    if let Some(long) = word.strip_prefix("--") {
        return match long.split_once('=') {
            Some((name, value)) => (&word[..name.len() + 2], Some(value)),
            None => (word, None),
        };
    }
    if word.starts_with('-')
        && let Some((at, _)) = word.char_indices().nth(2)
    {
        return (&word[..at], Some(&word[at..]));
    }
    (word, None)
}

/// An empty root keeps paths absolute across volumes or hosts.
pub fn common_root(dirs: &[PathBuf]) -> PathBuf {
    let mut root = dirs.first().cloned().unwrap_or_default();
    for dir in dirs.iter().skip(1) {
        if ned_platform::fs::ssh::is_remote(dir) != ned_platform::fs::ssh::is_remote(&root) {
            return PathBuf::new();
        }
        while !dir.starts_with(&root) {
            if !root.pop()
                || (ned_platform::fs::ssh::is_remote(dir) && !ned_platform::fs::ssh::is_remote(&root))
            {
                return PathBuf::new();
            }
        }
    }
    root
}

/// Unordered paths relative to [`common_root`].
/// Unreadable roots are an error only if nothing matched.
pub fn search(
    dirs: &[PathBuf],
    input: &FdInput,
    budget: &CpuBudget,
    cancel: &CancelToken,
) -> Result<Vec<String>, WalkError> {
    let found = Mutex::new(Vec::new());
    let collect = |batch: Vec<String>| {
        found
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend(batch);
    };
    let (failures, _) = search_batches(dirs, &common_root(dirs), input, Some(budget), cancel, &collect)?;
    let hits = found.into_inner().unwrap_or_default();
    if hits.is_empty() && !failures.is_empty() {
        return Err(WalkError::Root(failures.join(", ")));
    }
    Ok(hits)
}

/// Keep root failures separate from folders skipped within readable roots.
fn search_batches(
    dirs: &[PathBuf],
    root: &Path,
    input: &FdInput,
    budget: Option<&CpuBudget>,
    cancel: &CancelToken,
    publish: &(dyn Fn(Vec<String>) + Sync),
) -> Result<(Vec<String>, fd::Skipped), WalkError> {
    let words: Vec<&str> = input.patterns.iter().map(String::as_str).collect();
    let query = FdQuery::new(&words, input.kinds, false)?;
    let mut failures = Vec::new();
    let mut skipped = fd::Skipped::default();
    for dir in dirs {
        let prefix = ned_platform::path::relative(root, dir);
        let collect = |hits: Vec<fd::FdHit>| {
            let kept: Vec<String> = hits
                .into_iter()
                .map(|h| {
                    if prefix.is_empty() {
                        h.path
                    } else {
                        format!("{}/{}", prefix.trim_end_matches('/'), h.path)
                    }
                })
                .collect();
            if !kept.is_empty() {
                publish(kept);
            }
        };
        match fd::search_by(
            dir,
            IgnoreMode::None,
            budget,
            cancel,
            false,
            &|path, kind| {
                let path = ned_platform::path::shown(path);
                Ok(query.matches(path.as_bytes(), kind)? && extension_matches(input, &path))
            },
            &collect,
        ) {
            Ok(part) => {
                skipped.count += part.count;
                if skipped.first.is_none() {
                    skipped.first = part.first;
                }
            }
            Err(WalkError::Root(message)) => failures.push(message),
            Err(err) => return Err(err),
        }
    }
    Ok((failures, skipped))
}

/// Let remote `fd` filter kinds, then apply the same regexps and extensions as local searches.
async fn host_matches(
    core: &AsyncCx,
    dir: &Path,
    root: &Path,
    input: &FdInput,
    cancel: &CancelToken,
    sink: &BatchSink<Vec<String>>,
) -> Result<(), CmdError> {
    let mut args: Vec<std::ffi::OsString> = [
        "--hidden",
        "--no-ignore",
        "--exclude",
        ".git",
        "--print0",
        "--color=never",
    ]
    .into_iter()
    .map(Into::into)
    .collect();
    if input.kinds != KindFilter::ALL {
        for (flag, on) in [
            ("f", input.kinds.files),
            ("d", input.kinds.dirs),
            ("l", input.kinds.symlinks),
        ] {
            if on {
                args.extend(["--type".into(), flag.into()]);
            }
        }
    }
    let words: Vec<&str> = input.patterns.iter().map(String::as_str).collect();
    let query =
        FdQuery::new(&words, KindFilter::ALL, false).map_err(|err| CmdError::user(err.to_string()))?;
    let shown_dir = ned_platform::path::shown(dir);
    crate::host_search::run(
        core,
        dir,
        crate::host_search::Tool::Fd,
        args,
        cancel,
        async |bytes| {
            let mut found = Vec::new();
            for path in bytes.split(|b| *b == 0).filter(|p| !p.is_empty()) {
                let path = ned_platform::remote::names::host_path_of_bytes(path);
                let rel = path.strip_prefix(".").unwrap_or(&path);
                let rel_text = rel.to_string_lossy();
                let full = format!("{shown_dir}/{rel_text}");
                if query
                    .matches(full.as_bytes(), EntryKind::File)
                    .map_err(|e| CmdError::user(e.to_string()))?
                    && extension_matches(input, &rel_text)
                {
                    found.push(ned_platform::path::relative(root, &dir.join(rel)));
                }
            }
            if !found.is_empty() {
                sink.push(found).await.map_err(|_| CmdError::Cancelled)?;
            }
            Ok(())
        },
    )
    .await
}

fn extension_matches(input: &FdInput, rel: &str) -> bool {
    input.extensions.is_empty()
        || input.extensions.iter().any(|ext| {
            rel.rsplit_once('.')
                .is_some_and(|(_, e)| e.eq_ignore_ascii_case(ext))
        })
}

async fn read_search(
    core: &AsyncCx,
    inv: &Invocation,
    root: &Path,
    dirs: Vec<PathBuf>,
    ask_dirs: bool,
    query: &str,
) -> Result<Search, CmdError> {
    let dirs = if ask_dirs {
        read_dirs(core, inv, root, &dirs).await?
    } else {
        dirs
    };
    let spec = ArgSpec::Text {
        prompt: Arc::from("Fd: "),
        history: Some(Arc::from("dired-fd")),
        initial: if query.is_empty() {
            Initial::Empty
        } else {
            Initial::Text(Arc::from(query))
        },
    };
    let query = match ask(core, Asker::of(inv), &spec, None).await? {
        ArgValue::Text(t) => t,
        _ => return Err(CmdError::user("No query given")),
    };
    Ok(Search { dirs, query })
}

async fn read_dirs(
    core: &AsyncCx,
    inv: &Invocation,
    root: &Path,
    dirs: &[PathBuf],
) -> Result<Vec<PathBuf>, CmdError> {
    let listed = dirs
        .iter()
        .map(|d| ned_platform::path::shown(d).into_owned())
        .collect::<Vec<_>>()
        .join(",");
    let spec = ArgSpec::Text {
        prompt: Arc::from("Fd in: "),
        history: Some(Arc::from("dired-fd-dirs")),
        initial: Initial::Text(Arc::from(listed.as_str())),
    };
    let typed = match ask(core, Asker::of(inv), &spec, None).await? {
        ArgValue::Text(t) => t,
        _ => return Err(CmdError::user("No directory given")),
    };
    if !dirs.is_empty() && *typed == listed {
        return Ok(dirs.to_vec());
    }
    if typed.contains(',') {
        let whole = buffer::expand(root, &typed);
        let stat =
            ned_core::command::args::cancellable(&inv.cancel, core.services().vfs.stat(&whole)).await?;
        if stat.is_ok_and(|s| s.kind == ned_platform::fs::FileKind::Dir) {
            return Ok(vec![whole]);
        }
    }
    let dirs: Vec<PathBuf> = typed
        .split(',')
        .map(str::trim)
        .filter(|d| !d.is_empty())
        .map(|d| buffer::expand(root, d))
        .collect();
    if dirs.is_empty() {
        return Err(CmdError::user("No directory given"));
    }
    Ok(dirs)
}

async fn run(core: &AsyncCx, search: Search, into: Option<BufferId>) -> CmdResult {
    let input = parse_input(&search.query)?;
    let cpu = core.services().cpu.clone();
    let dirs = search.dirs.clone();
    let (buf, _notice) = core.update(|cx| show(cx, search, into))??;
    list::provider::run(core, buf, |generation| async move {
        let cancel = core
            .read(|r| list::provider::token(r.editor(), buf, generation))?
            .ok_or(CmdError::Cancelled)?;
        let reading = core.update(|cx| {
            let pending = cancel.clone();
            list::provider::Reading::start(cx, buf, generation, "fd", move |cx| {
                pending.cancel();
                buffer::add_search_files(cx, buf, SearchProgress::Stopped);
            })
            .stopped_by_interrupt(cx)
        })?;
        let (sink, mut batches) = ned_base::batch_reader(PATH_BATCHES);
        let root = common_root(&dirs);
        let (hosts, local): (Vec<_>, Vec<_>) = dirs
            .into_iter()
            .partition(|p| ned_platform::fs::ssh::is_remote(p));
        let host_sink = sink.clone();
        let host_search = async {
            let result = crate::host_search::run_all(
                hosts
                    .iter()
                    .map(|dir| host_matches(core, dir, &root, &input, &cancel, &host_sink)),
            )
            .await;
            drop(host_sink);
            result
        };
        let local_search = async {
            let root = root.clone();
            let input = input.clone();
            cpu.run(Prio::Io, cancel.clone(), move |tok| {
                search_batches(&local, &root, &input, None, tok, &|paths| {
                    let _ = sink.push_blocking(paths);
                })
            })
            .await?
            .map_err(|err| match err {
                WalkError::Cancelled => CmdError::Cancelled,
                other => CmdError::user(other.to_string()),
            })
        };
        let display = async {
            let mut seen = rustc_hash::FxHashSet::default();
            while let Some(mut paths) = batches.recv().await {
                paths.retain(|p| seen.insert(p.clone()));
                if !paths.is_empty()
                    && let Some(wait) = core.update(|cx| {
                        buffer::add_search_files(cx, buf, SearchProgress::Searching(paths, cancel.clone()))
                    })?
                {
                    wait.await.map_err(|_| CmdError::Cancelled)?;
                }
            }
            Ok(seen.is_empty())
        };
        let (mut failures, (local_failures, skipped), empty) =
            tokio::try_join!(host_search, local_search, display)?;
        failures.extend(local_failures);
        if let Some(wait) = core.update(|cx| buffer::add_search_files(cx, buf, SearchProgress::Finished))? {
            let _ = wait.await;
        }
        reading.finish();
        crate::find::report_failures(core, &failures, empty)?;
        if empty {
            let first = skipped.first.as_deref().map(ned_platform::path::shown);
            let message = match (skipped.count, first) {
                (0, _) => "No files found".to_owned(),
                (1, Some(path)) => format!("No files found. Could not read one folder ({path})"),
                (1, None) => "No files found. Could not read one folder".to_owned(),
                (n, Some(path)) => format!("No files found. Could not read {n} folders, including {path}"),
                (n, None) => format!("No files found. Could not read {n} folders"),
            };
            core.update(|cx| cx.editor().message_literal(message))?;
        }
        Ok(())
    })
    .await
}

fn show(cx: &mut Cx<'_>, search: Search, into: Option<BufferId>) -> Result<(BufferId, WorkNotice), CmdError> {
    let root = common_root(&search.dirs);
    let title: Arc<str> = Arc::from(format!("Fd: {}", search.query));
    let source = Source::Files {
        title: Arc::clone(&title),
        files: FileSet::Paths(Arc::default()),
        search: Some(search),
        header: Some(Arc::from("Searching files…")),
    };
    let existing = into
        .or_else(|| cx.editor().buffers.find(FILES_KIND, &title))
        .filter(|b| state(cx.editor(), *b).is_some());
    let buf = match existing {
        Some(buf) => {
            let view = list::target::show(cx, buf, Visit::Here)?;
            place_after_render(cx.editor(), view, buf, Spot::FirstFile);
            buffer::retarget(cx, buf, root, source);
            buf
        }
        None => {
            let buf = buffer::create(cx, root, source)?;
            let view = list::target::show(cx, buf, Visit::Here)?;
            place_later(cx, view, buf, Spot::FirstFile);
            buf
        }
    };
    let ed = cx.editor();
    let msg = ned_core::keymap::describe::substitute_keys(
        ed,
        buf,
        "Searching files…  \\[keyboard.quit_dwim] to stop",
    )
    .into_owned();
    Ok((buf, WorkNotice::say_literal(cx, msg)))
}

fn fd_search(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (root, dirs, ask_dirs) = core.update(|cx| {
            let (buf, _) = here(cx, &inv)?;
            let ed = cx.editor();
            let root = state(ed, buf).map(|d| d.root.clone()).unwrap_or_default();
            let marked: Vec<PathBuf> = marks::marked_in(ed, buf, MARKED)
                .into_iter()
                .filter(|e| e.is_dir)
                .map(|e| e.path.clone())
                .collect();
            let ask_dirs = marked.is_empty();
            let dirs = if ask_dirs { vec![root.clone()] } else { marked };
            Ok::<_, CmdError>((root, dirs, ask_dirs))
        })??;
        let search = read_search(&core, &inv, &root, dirs, ask_dirs, "").await?;
        run(&core, search, None).await
    })
}

fn fd_search_again(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (buf, previous) = core.update(|cx| {
            let (buf, _) = here(cx, &inv)?;
            let previous = state(cx.editor(), buf).and_then(|d| match &d.source {
                Source::Files { search: Some(s), .. } => Some((d.root.clone(), s.clone())),
                _ => None,
            });
            Ok::<_, CmdError>((buf, previous))
        })??;
        let Some((root, previous)) = previous else {
            return list::provider::refresh(&core, buf, Refresh::User).await;
        };
        let search = read_search(&core, &inv, &root, previous.dirs, true, &previous.query).await?;
        run(&core, search, Some(buf)).await
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    buffer::define(
        reg,
        StaticPlace::Modes(&["dir"]),
        &[
            (
                "dir.find_files",
                "List matches below the marked directories. If none are marked, choose where to search. \
                 At the Fd prompt, enter a pattern or filters such as `-t f -e rs` for Rust files. \
                 Local search is built in. Remote searches run `fd` on the host.",
                fd_search,
            ),
            (
                "dir.find_files_again",
                "Refresh a directory listing. In results from `dir.find_files`, edit the search directories \
                 and query and run the search again.",
                fd_search_again,
            ),
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn walkers_can_finish_while_the_first_batch_is_being_drawn() {
        use futures_util::FutureExt;

        let (sink, mut batches) = ned_base::batch_reader(PATH_BATCHES);
        sink.try_push(vec![0]).unwrap();
        assert_eq!(batches.recv().now_or_never(), Some(Some(vec![0])));
        for i in 1..=40 {
            sink.try_push(vec![i; 256]).unwrap();
        }
        assert_eq!(batches.recv().now_or_never().flatten().unwrap().len(), 40 * 256);
    }

    #[test]
    fn unrelated_roots_keep_their_drive_or_host() {
        for (a, b) in [
            ("C:/work", "D:/other"),
            ("C:/work", "/ssh:box:/other"),
            ("C:/work", "/wsl:Debian:/other"),
            ("/local", "/ssh:box:/other"),
            ("/ssh:box:/work", "/ssh:elsewhere:/other"),
        ] {
            for dirs in [[a.into(), b.into()], [b.into(), a.into()]] {
                let root = common_root(&dirs);
                assert_eq!(root, PathBuf::new(), "{dirs:?}");
                for dir in dirs {
                    let full = dir.join("same.txt");
                    let shown = ned_platform::path::relative(&root, &full);
                    assert_eq!(root.join(shown), full);
                }
            }
        }
    }
}
