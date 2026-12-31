// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `dir.size` counts links at their own size without following them into possible cycles.

use std::path::PathBuf;
use std::time::SystemTime;

use futures_util::future::{LocalBoxFuture, join_all};
use ned_base::{CancelToken, Prio};
use ned_core::command::args::cancellable;
use ned_core::command::{Args, CmdResult, Invocation, StaticPlace};
use ned_core::files::visit::abbreviate_dir;
use ned_core::files::{SizeFlavor, human_readable};
use ned_core::redisplay::modeline::{Activity, set_activity};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::TaskScope;
use ned_core::{AsyncCx, CmdError, Cx, Editor};
use ned_platform::fs::{FileKind, Stat};
use ned_platform::time::{date_time_string, load_local};
use rustc_hash::FxHashSet;

use crate::look::counted;
use crate::{buffer, marks, ops};

const ACTIVITY: &str = "dir.size";

/// Keep VFS workers busy without delaying updates to the running total.
const BATCH: usize = 64;

#[derive(Default)]
struct Running {
    cancel: Option<CancelToken>,
    /// Counts started: a finished count reports only while it is the latest.
    started: u64,
}

#[derive(Default)]
struct SizeWalk {
    roots: FxHashSet<PathBuf>,
    /// Directories counted but not listed yet.
    pending: Vec<PathBuf>,
    bytes: u64,
    files: usize,
    dirs: usize,
    /// Included in `dirs` even though their contents could not be counted.
    unreadable: usize,
    newest: Option<SystemTime>,
}

impl SizeWalk {
    fn include(&mut self, path: PathBuf, stat: Stat) {
        self.newest = self.newest.max(stat.mtime);
        if stat.kind == FileKind::Dir {
            self.dirs += 1;
            self.pending.push(path);
        } else {
            self.files += 1;
            self.bytes = self.bytes.saturating_add(stat.len);
        }
    }

    fn report(&self, label: &str) -> String {
        let unit = if self.bytes == 1 { "byte" } else { "bytes" };
        let human = human_readable(self.bytes, SizeFlavor::Iec, " ");
        let files = counted(self.files, "file", "files");
        let dirs = counted(self.dirs, "directory", "directories");
        let newest = self
            .newest
            .map_or_else(|| "unknown".to_owned(), |t| date_time_string(load_local(), t));
        let unreadable = match self.unreadable {
            0 => String::new(),
            n => format!(", {} not readable", counted(n, "directory", "directories")),
        };
        format!(
            "{label}: {} {unit} ({human}), {files}, {dirs}{unreadable}, newest modification {newest}",
            self.bytes
        )
    }
}

async fn measure(
    core: &AsyncCx,
    paths: Vec<PathBuf>,
    label: String,
    cancel: &CancelToken,
) -> Result<String, CmdError> {
    let sv = core.services();
    let mut stats = sv.vfs.lstat_many(paths.clone()).await.into_iter();
    let mut walk = sv
        .cpu
        .run(Prio::Background, cancel.clone(), move |cancel| {
            let mut walk = SizeWalk::default();
            for path in paths {
                cancel.check()?;
                let entry = stats.next().flatten().ok_or_else(|| {
                    CmdError::user(format!(
                        "Cannot read metadata for {}",
                        ned_platform::path::shown(&path)
                    ))
                })?;
                if walk.roots.insert(path.clone()) {
                    walk.include(path, entry.stat);
                }
            }
            Ok::<_, CmdError>(walk)
        })
        .await??;
    while !walk.pending.is_empty() {
        let dirs: Vec<PathBuf> = walk.pending.split_off(walk.pending.len().saturating_sub(BATCH));
        let listed = join_all(dirs.iter().map(|dir| sv.vfs.list_dir(dir))).await;
        walk = sv
            .cpu
            .run(Prio::Background, cancel.clone(), move |cancel| {
                for (dir, listed) in dirs.into_iter().zip(listed) {
                    let Ok(entries) = listed else {
                        walk.unreadable += 1;
                        continue;
                    };
                    for entry in entries {
                        cancel.check()?;
                        let path = dir.join(entry.name);
                        // A chosen entry inside a chosen directory was counted with the roots.
                        if walk.roots.len() == 1 || !walk.roots.contains(&path) {
                            walk.include(path, entry.stat);
                        }
                    }
                }
                Ok::<_, CmdError>(walk)
            })
            .await??;
        let total = human_readable(walk.bytes, SizeFlavor::Iec, " ");
        core.update(|cx| {
            // Check on the core so a cancelled batch cannot restore the cleared total.
            if !cancel.is_cancelled() {
                show_total(cx.editor(), Some(format!("Size {total}")));
            }
        })?;
    }
    Ok(sv
        .cpu
        .run(Prio::Background, cancel.clone(), move |_| walk.report(&label))
        .await?)
}

fn show_total(ed: &mut Editor, text: Option<String>) {
    let activity = text.map(|text| Activity {
        text,
        failed: false,
        running: true,
        command: Some("dir.size_cancel"),
    });
    set_activity(ed, ACTIVITY, activity);
}

fn stop(ed: &mut Editor) -> bool {
    let cancel = ed.ext.get_or_default::<Running>().cancel.take();
    show_total(ed, None);
    cancel.inspect(CancelToken::cancel).is_some()
}

fn measured(cx: &mut Cx<'_>, inv: &Invocation) -> Result<(Vec<PathBuf>, String), CmdError> {
    let (buf, at) = buffer::here(cx, inv)?;
    let ed = cx.editor();
    let listed = marks::marked_in(ed, buf, marks::MARKED).is_empty()
        && match buffer::entry_at(ed, buf, at) {
            Some((_, tag)) => tag.entry.depth == 0 && &*tag.entry.key == ".",
            None => ed.buffers.get(buf).is_some_and(|b| {
                b.items
                    .iter()
                    .find(|(_, _, item)| item.payload.as_ref().is_some_and(|p| p.is::<buffer::Tag>()))
                    .is_none_or(|(_, range, _)| at < range.start)
            }),
        };
    if listed {
        let root = buffer::state(ed, buf)
            .ok_or_else(buffer::not_listing)?
            .root
            .clone();
        let label = abbreviate_dir(&root);
        return Ok((vec![root], label));
    }
    let (_, files) = marks::chosen(cx, inv)?;
    let label = ops::describe(&files);
    Ok((files.iter().map(|f| f.path.clone()).collect(), label))
}

fn size(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        core.update(|cx| {
            let (paths, label) = measured(cx, &inv)?;
            let ed = cx.editor();
            stop(ed);
            let cancel = CancelToken::detached();
            let running = ed.ext.get_or_default::<Running>();
            running.cancel = Some(cancel.clone());
            running.started += 1;
            let this = running.started;
            // Show progress immediately because the first remote batch can be slow.
            show_total(ed, Some("Size …".to_owned()));
            ed.message(format!(
                "Measuring {label}: \\[dir.size_cancel] or a click on Size in the mode line stops it"
            ));
            cx.spawn(TaskScope::Detached, ACTIVITY, move |core| {
                Box::pin(async move {
                    let result = cancellable(&cancel, measure(&core, paths, label, &cancel)).await;
                    let _ = core.update(|cx| {
                        let ed = cx.editor();
                        let running = ed.ext.get_or_default::<Running>();
                        if running.started != this || running.cancel.is_none() {
                            return;
                        }
                        running.cancel = None;
                        show_total(ed, None);
                        match result.and_then(|r| r) {
                            Ok(report) => ed.message(report),
                            Err(err) => ed.report_error("dir.size", &err),
                        }
                    });
                })
            });
            Ok::<_, CmdError>(())
        })??;
        Ok(())
    })
}

fn size_cancel(core: AsyncCx, _inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        core.update(|cx| {
            let ed = cx.editor();
            let text = if stop(ed) {
                "Stopped the size count"
            } else {
                "No size count runs"
            };
            ed.message(text);
        })?;
        Ok(())
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    buffer::define(
        reg,
        StaticPlace::Modes(&["dir"]),
        &[(
            "dir.size",
            "In a directory listing (`dir.open`): report the size of the file or directory at point, or the \
             total of the marked entries, or on the header line or `.` that of the listed directory, with \
             their contents. Counts in the background (`Size` and the total so far show in the mode line \
             with a spinner from the start), then reports bytes, files, directories and the newest \
             modification. Links count with their own size and are not followed.",
            size,
        )],
    )?;
    buffer::define(
        reg,
        StaticPlace::Anywhere,
        &[(
            "dir.size_cancel",
            "Stop the running `dir.size` count (also a press on its total in the mode line).",
            size_cancel,
        )],
    )
}
