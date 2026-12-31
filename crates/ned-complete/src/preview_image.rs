// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Picker images and thumbnails. Views of the same cached buffer share a job.
//! If the thumbnail tool is unavailable, keep the text preview.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use ned_base::{BufferId, CancelToken, ErrorKind};
use ned_core::cx::{AsyncCx, Cx};
use ned_core::image::{self, Display, Format};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::task::TaskScope;
use ned_platform::dirs::Dirs;
use ned_platform::fs::{RemoveOpts, Stat, Vfs};
use ned_proc::{Capture, ChildContext, Collector, JobError, JobIo, JobSpec, KillPolicy, Owner, Session};
use rustc_hash::FxHashMap;

use crate::preview::Kind;

/// A pane rarely shows more pixels on its longest side.
const THUMBNAIL_SIDE: u32 = 1024;

/// At about 100 KB per thumbnail this keeps the cache near 50 MB.
const THUMBNAILS_KEPT: usize = 512;

const MAKING_MAX: usize = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tool {
    Video,
    Pdf,
}

impl Tool {
    fn of(path: &Path) -> Option<Tool> {
        Tool::from_kind(Kind::of(path, &Stat::default()))
    }

    fn from_kind(kind: Kind) -> Option<Tool> {
        match kind {
            Kind::Video => Some(Tool::Video),
            Kind::Pdf => Some(Tool::Pdf),
            _ => None,
        }
    }
}

/// Each cached buffer represents one version of a file, so key jobs by buffer.
#[derive(Default)]
struct Thumbnails {
    jobs: FxHashMap<BufferId, Job>,
    count: u64,
}

struct Job {
    path: PathBuf,
    /// The number of its last request: the newest waiting starts first.
    asked: u64,
    /// The start number distinguishes a cancelled job from its replacement.
    making: Option<(u64, CancelToken)>,
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    image::add_resolver(reg, Rc::new(resolve));
    reg.background("complete.preview-thumbnails", follow);
    Ok(())
}

fn resolve(cx: &mut Cx<'_>, buffer: BufferId) {
    let ed = cx.editor();
    let Some(path) = crate::preview::previewed(ed, buffer).map(Path::to_path_buf) else {
        return;
    };
    if Format::of_path(&path).is_some() {
        cx.spawn(TaskScope::Detached, "complete.preview-image", move |core| {
            Box::pin(async move {
                let vfs = Arc::clone(&core.services().vfs);
                // A change in length or modification time forces a fresh decode.
                let stamp = vfs
                    .stat(&path)
                    .await
                    .ok()
                    .and_then(|stat| Some((stat.mtime?, stat.len)));
                let _ = core.update(|cx| {
                    let ed = cx.editor();
                    if ed.buffers.get(buffer).is_some() {
                        image::show(
                            ed,
                            buffer,
                            Display {
                                stamp,
                                ..Display::fit(path)
                            },
                        );
                    }
                });
            })
        });
        return;
    }
    if Tool::of(&path).is_none() {
        return;
    }
    let thumbnails = ed.ext.get_or_default::<Thumbnails>();
    thumbnails.count += 1;
    let asked = thumbnails.count;
    thumbnails.jobs.entry(buffer).or_insert(Job {
        path,
        asked,
        making: None,
    });
    start_waiting(cx);
}

/// A resolver runs only once per buffer. Keep cancelled requests while their cached
/// buffers live so a returning view can start the work again.
fn follow(cx: &mut Cx<'_>) {
    if pause_unseen(cx.editor()) {
        start_waiting(cx);
    }
}

fn pause_unseen(ed: &mut ned_core::Editor) -> bool {
    let Some(thumbnails) = ed.ext.get_mut::<Thumbnails>().filter(|t| !t.jobs.is_empty()) else {
        return false;
    };
    let mut waiting = false;
    thumbnails.jobs.retain(|buffer, job| {
        if ed.views.values().any(|view| view.buffer == *buffer) {
            waiting |= job.making.is_none();
        } else if let Some((_, cancel)) = job.making.take() {
            cancel.cancel();
        }
        ed.buffers.get(*buffer).is_some()
    });
    waiting
}

fn start_waiting(cx: &mut Cx<'_>) {
    let ed = cx.editor();
    let Some(cache) = ed.ext.get::<Dirs>().map(|dirs| dirs.cache().join("thumbnails")) else {
        return;
    };
    let Some(thumbnails) = ed.ext.get_mut::<Thumbnails>() else {
        return;
    };
    let mut starts = Vec::new();
    let mut making = thumbnails
        .jobs
        .values()
        .filter(|job| job.making.is_some())
        .count();
    while making < MAKING_MAX {
        let Some((&buffer, job)) = thumbnails
            .jobs
            .iter_mut()
            .filter(|(buffer, job)| job.making.is_none() && ed.views.values().any(|v| v.buffer == **buffer))
            .max_by_key(|(_, job)| job.asked)
        else {
            break;
        };
        thumbnails.count += 1;
        let cancel = CancelToken::detached();
        job.making = Some((thumbnails.count, cancel.clone()));
        starts.push((buffer, job.path.clone(), thumbnails.count, cancel));
        making += 1;
    }
    for (buffer, path, start, cancel) in starts {
        let cache = cache.clone();
        cx.spawn(TaskScope::Detached, "complete.preview-thumbnail", move |core| {
            Box::pin(async move {
                let made = thumbnail(&core, &path, &cache, start, cancel).await;
                let _ = core.update(|cx| finished(cx, buffer, start, made));
            })
        });
    }
}

fn finished(cx: &mut Cx<'_>, buffer: BufferId, start: u64, made: Option<PathBuf>) {
    let ed = cx.editor();
    let Some(thumbnails) = ed.ext.get_mut::<Thumbnails>() else {
        return;
    };
    let ours = thumbnails
        .jobs
        .get(&buffer)
        .is_some_and(|job| job.making.as_ref().is_some_and(|(n, _)| *n == start));
    if !ours {
        return;
    }
    thumbnails.jobs.remove(&buffer);
    if let Some(thumbnail) = made
        && ed.buffers.get(buffer).is_some()
    {
        image::show(ed, buffer, Display::fit(thumbnail));
    }
    start_waiting(cx);
}

/// Use FNV-1a so the cache key stays stable across runs and builds.
fn thumbnail_key(path: &Path, stat: &Stat) -> u64 {
    let mtime = stat
        .mtime
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    let bytes = path.as_os_str().as_encoded_bytes().iter();
    let rest = mtime.to_le_bytes().into_iter().chain(stat.len.to_le_bytes());
    bytes
        .copied()
        .chain(rest)
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        })
}

async fn thumbnail(
    core: &AsyncCx,
    path: &Path,
    cache: &Path,
    start: u64,
    cancel: CancelToken,
) -> Option<PathBuf> {
    let services = core.services();
    let (vfs, jobs) = (Arc::clone(&services.vfs), services.jobs.clone());
    let stat = vfs.stat(path).await.ok()?;
    let tool = Tool::from_kind(Kind::of(path, &stat))?;
    let key = thumbnail_key(path, &stat);
    let out = cache.join(format!("{key:016x}.png"));
    // The tools write with the umask's mode, and a thumbnail shows what a private file holds.
    vfs.create_dir_all(cache).await.ok()?;
    vfs.set_permissions(cache, 0o700).await.ok()?;
    if vfs.stat(&out).await.is_ok() {
        return Some(out);
    }
    // Publish by rename so readers never see a partial thumbnail.
    let part = cache.join(format!("{key:016x}.{}.{start}.part", std::process::id()));
    let written = part.with_extension("part.png");
    let side = OsString::from(THUMBNAIL_SIDE.to_string());
    let (program, args): (&str, Vec<OsString>) = match tool {
        Tool::Video => (
            "ffmpegthumbnailer",
            vec![
                "-i".into(),
                path.into(),
                "-o".into(),
                written.clone().into(),
                "-s".into(),
                side,
            ],
        ),
        Tool::Pdf => (
            "pdftoppm",
            vec![
                "-png".into(),
                "-f".into(),
                "1".into(),
                "-l".into(),
                "1".into(),
                "-singlefile".into(),
                "-scale-to".into(),
                side,
                path.into(),
                part.into(),
            ],
        ),
    };
    let io = JobIo::Pipes {
        stdin: false,
        stdout: Capture::Discard,
        stderr: Capture::Discard,
    };
    let sink = Collector::new(&io).sink();
    let spec = JobSpec {
        program: jobs.program(OsStr::new(program)),
        args,
        cwd: cache.to_path_buf(),
        context: ChildContext::Job,
        extra_env: Vec::new(),
        io,
        input: None,
        label: format!("thumbnail {}", path.display()),
        session: Session::Group,
        owner: Owner::Feature("preview"),
        kill: KillPolicy::immediate(),
        cancel,
        query_on_exit: false,
    };
    let handle = jobs.spawn(spec, sink);
    handle.close_stdin();
    let guard = handle.terminate_on_drop();
    match handle.started().await {
        Err(JobError::Spawn {
            kind: ErrorKind::NotFound,
            ..
        }) => {
            tracing::debug!(target: "ned_complete", "no thumbnail of {}: {program} is not installed", path.display());
            return None;
        }
        Err(err) => {
            tracing::debug!(target: "ned_complete", "no thumbnail of {}: {err}", path.display());
            return None;
        }
        Ok(_) => {}
    }
    let exit = handle.exited().await;
    guard.disarm();
    let renamed = exit.success() && vfs.rename(&written, &out).await.is_ok();
    if !renamed {
        let _ = vfs.remove(&written, RemoveOpts::default()).await;
        return None;
    }
    prune(vfs.as_ref(), cache).await;
    Some(out)
}

async fn prune(vfs: &dyn Vfs, cache: &Path) {
    let Ok(entries) = vfs.list_dir(cache).await else {
        return;
    };
    let mut thumbnails: Vec<_> = entries
        .into_iter()
        .filter(|entry| entry.name.to_str().is_some_and(is_thumbnail_name))
        .collect();
    if thumbnails.len() <= THUMBNAILS_KEPT {
        return;
    }
    thumbnails.sort_unstable_by_key(|entry| std::cmp::Reverse(entry.stat.mtime));
    for entry in &thumbnails[THUMBNAILS_KEPT..] {
        if let Err(err) = vfs.remove(&cache.join(&entry.name), RemoveOpts::default()).await {
            tracing::debug!(target: "ned_complete", "thumbnail {:?} stays: {err}", entry.name);
        }
    }
}

/// Include `.part.png` files left by tools stopped at exit.
fn is_thumbnail_name(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".png") else {
        return false;
    };
    let key = if let Some(part) = stem.strip_suffix(".part") {
        let mut fields = part.split('.');
        let key = fields.next().unwrap_or_default();
        for _ in 0..2 {
            if fields
                .next()
                .is_none_or(|s| s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()))
            {
                return false;
            }
        }
        if fields.next().is_some() {
            return false;
        }
        key
    } else {
        stem
    };
    key.len() == 16 && key.bytes().all(|b| b.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unseen_preview_stops_and_a_returning_buffer_can_restart() {
        use ned_core::buffer::{BufferKind, BufferSpec};
        let mut ed = ned_core::Editor::new(ned_display::RouteEpoch::new());
        let old = ed.create_buffer(BufferSpec::new("old", BufferKind::Special));
        let new = ed.create_buffer(BufferSpec::new("new", BufferKind::Special));
        let view = ed.create_view(new, Default::default(), 0);
        let old_cancel = CancelToken::detached();
        let new_cancel = CancelToken::detached();
        let jobs = &mut ed.ext.get_or_default::<Thumbnails>().jobs;
        for (buffer, cancel, start) in [(old, old_cancel.clone(), 1), (new, new_cancel.clone(), 2)] {
            jobs.insert(
                buffer,
                Job {
                    path: PathBuf::from("/same.pdf"),
                    asked: start,
                    making: Some((start, cancel)),
                },
            );
        }
        assert!(!pause_unseen(&mut ed));
        assert!(old_cancel.is_cancelled());
        assert!(!new_cancel.is_cancelled());
        ed.show_buffer(view, old);
        assert!(pause_unseen(&mut ed));
        assert!(new_cancel.is_cancelled());
        assert!(ed.ext.get_or_default::<Thumbnails>().jobs[&old].making.is_none());
    }

    #[test]
    fn the_folder_of_thumbnails_is_the_users_alone() {
        use ned_app::headless::{Harness, HarnessOpts};
        use ned_platform::fs::{Bytes, ops};
        use ned_platform::test_tools::{mode, set_mode};
        let mut h = Harness::new(HarnessOpts::default()).expect("editor");
        let pdf = h.path("private.pdf");
        let cache = h.isolation().dirs().cache().join("thumbnails");
        // A cache hit must also tighten the directory permissions.
        ops::create_dir_all(&cache).expect("the folder");
        set_mode(&cache, 0o755).expect("its mode");
        let dir = cache.clone();
        let shown = h.run("thumbnail", move |core| async move {
            let vfs = Arc::clone(&core.services().vfs);
            let write = async |path: &Path| vfs.write_new(path, Bytes::from_static(b"x"), 0o600).await;
            write(&pdf).await.expect("the PDF");
            let stat = vfs.stat(&pdf).await.expect("its attributes");
            let name = format!("{:016x}.png", thumbnail_key(&pdf, &stat));
            write(&dir.join(name)).await.expect("its thumbnail");
            thumbnail(&core, &pdf, &dir, 1, CancelToken::detached()).await
        });
        assert!(shown.flatten().is_some(), "the thumbnail made before");
        let mode = mode(&cache).expect("its mode");
        assert!(mode.is_none_or(|mode| mode == 0o700), "{mode:?}");
    }

    #[test]
    fn only_thumbnails_are_pruned() {
        assert!(is_thumbnail_name("0123456789abcdef.png"));
        assert!(!is_thumbnail_name("0123456789abcdef.jpg"));
        assert!(!is_thumbnail_name("notes.png"));
        assert!(!is_thumbnail_name("0123456789abcdeg.png"));
        assert!(
            is_thumbnail_name("0123456789abcdef.4242.12.part.png"),
            "a tool's leftover"
        );
        assert!(!is_thumbnail_name("0123456789abcdef.x.12.part.png"));
        assert!(!is_thumbnail_name("0123456789abcdef.4242.x.part.png"));
    }
}
