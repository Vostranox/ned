// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Wait for initial replay. Missing files can be on a disconnected volume.

use std::collections::HashSet;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, Kinded};
use ned_core::command::{Args, CmdResult, Invocation, look_up};
use ned_core::list::index::{FileRef, LocPos, Target};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::task::TaskScope;
use ned_core::{AsyncCx, CmdError, Cx, Editor};
use ned_platform::fs::FileKind;
use ned_store::schema::recent::RecentFiles;

use super::{abbreviate, command, visit};
use crate::session::{
    self, Choice, EmptyInput, PathForm, PickerContext, PickerDef, SessionSpec, SortOrder, pick_named,
};
use crate::source::fixed::StaticSource;
use crate::source::{Candidate, Category};

pub const NAME: &str = "recent";

pub(crate) fn recent_files(cx: &mut Cx<'_>) -> Vec<PathBuf> {
    cx.services()
        .store
        .journal::<RecentFiles>()
        .read(|files| files.iter().map(|f| f.path.clone()).collect())
}

pub(super) fn exclude_visits(
    ed: &Editor,
    recent: Vec<PathBuf>,
    exclude: impl Fn(BufferId) -> bool,
) -> Vec<PathBuf> {
    let mut visited = HashSet::new();
    for (_, buffer) in ed.buffers.iter().filter(|(id, _)| exclude(*id)) {
        if let Some(file) = &buffer.file {
            visited.insert(file.path.as_path());
            visited.extend(file.canonical.as_deref());
        } else if let Some(path) = ned_core::session::restore::placeholder_file(buffer) {
            visited.insert(path);
        }
    }
    recent
        .into_iter()
        .filter(|p| !visited.contains(p.as_path()))
        .collect()
}

#[derive(Default)]
struct Checking {
    pending: HashSet<(PathBuf, u64)>,
    /// Only while rebuilding the open picker. The next visit checks these names again.
    omitted: HashSet<PathBuf>,
}

/// The visit number protects a later visit while the check is in flight.
async fn check_missing(core: &AsyncCx, local: Vec<(PathBuf, u64)>) {
    let vfs = &core.services().vfs;
    let stats = vfs
        .stat_many_checked(local.iter().map(|(p, _)| p.clone()).collect())
        .await;
    // An unmounted volume also reports NotFound. Check each missing file's parent once.
    let mut missing = Vec::new();
    let mut parents = HashSet::new();
    if let Ok(stats) = stats
        && stats.len() == local.len()
    {
        for ((path, visit), stat) in local.iter().zip(stats) {
            if matches!(ned_platform::fs::if_present(stat), Ok(None))
                && let Some(parent) = path.parent()
            {
                parents.insert(parent);
                missing.push((path, *visit, parent));
            }
        }
    }
    if !parents.is_empty() {
        let parents: Vec<_> = parents.into_iter().collect();
        let stats = vfs
            .stat_many(parents.iter().map(|p| p.to_path_buf()).collect())
            .await;
        let present: HashSet<_> = parents
            .into_iter()
            .zip(stats)
            .filter_map(|(p, stat)| (stat?.kind == FileKind::Dir).then_some(p))
            .collect();
        missing.retain(|(_, _, parent)| present.contains(parent));
    }
    let _ = core.update(|cx| {
        let recent = cx.services().store.journal::<RecentFiles>();
        let ed = cx.editor();
        let checking = ed.ext.get_or_default::<Checking>();
        for pair in &local {
            checking.pending.remove(pair);
        }
        // The mount point can still exist on a different volume. Visits store
        // no volume identity, so this lookup must never erase journal entries.
        recent.read(|files| {
            for (path, visit, _) in missing {
                if ed.buffers.visiting(path).is_none() && files.visit_number(path) == Some(visit) {
                    checking.omitted.insert(path.clone());
                }
            }
        });
        if !checking.omitted.is_empty() {
            session::rebuild(cx, NAME);
            cx.editor().ext.get_or_default::<Checking>().omitted.clear();
        }
    });
}

pub(crate) fn file_candidate(text: impl Into<Arc<str>>, path: PathBuf) -> Candidate {
    Candidate::new(text).with_target(Target::Location {
        file: FileRef::Path(path),
        at: LocPos::Byte(0),
        end: None,
    })
}

fn build(cx: &mut Cx<'_>, ctx: &PickerContext) -> Result<SessionSpec, CmdError> {
    let mut files = recent_files(cx);
    let ed = cx.editor();
    if let Some(held) = super::buffers::frame_of(ed, ctx.view).and_then(|f| ned_core::space::filter(ed, f)) {
        files = exclude_visits(ed, files, |id| !held.contains(&id));
    }
    if let Some(file) = ed.buffers.get(ctx.buffer).and_then(|b| b.file.as_ref()) {
        files.sort_by_key(|p| *p == file.path || Some(p) == file.canonical.as_ref());
    }
    let recent = cx.services().store.journal::<RecentFiles>();
    let checking = cx.editor().ext.get_or_default::<Checking>();
    if checking.omitted.is_empty() {
        if files.is_empty() {
            return Err(CmdError::user("No recent files"));
        }
        let paths = recent.read(|recent| {
            files
                .iter()
                .filter(|p| !ned_platform::fs::ssh::is_remote(p))
                .filter_map(|p| Some((p.clone(), recent.visit_number(p)?)))
                .filter(|pair| checking.pending.insert(pair.clone()))
                .collect::<Vec<_>>()
        });
        if !paths.is_empty() {
            cx.spawn(TaskScope::Detached, "complete.recent-check", move |core| {
                Box::pin(async move { check_missing(&core, paths).await })
            });
        }
    } else {
        files.retain(|p| !checking.omitted.contains(p));
    }
    let candidates = files
        .into_iter()
        .map(|path| file_candidate(abbreviate(&path), path))
        .collect();
    let source = StaticSource::new(NAME, Category::File, candidates);
    Ok(SessionSpec {
        file_locations: true,
        sort: SortOrder::Store,
        require_match: true,
        empty_input: EmptyInput::First,
        history: Some(Arc::from(ned_core::prompt::history::FILES)),
        paths: Some(PathForm::Abbreviated),
        ..SessionSpec::new("Open file: ", Rc::new(source))
    })
}

fn open_recent(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let recent = core.services().store.journal::<RecentFiles>();
        let ((), asker) = look_up(&core, &inv, async {
            let _offer = core.keep_interruptible(&inv.cancel);
            recent
                .load()
                .await
                .map_err(|err| CmdError::failed(err.kind(), &err))
        })
        .await?;
        match pick_named(&core, asker, NAME).await? {
            Choice::Candidate(candidate) => {
                let Some(Target::Location {
                    file: FileRef::Path(path),
                    ..
                }) = candidate.target
                else {
                    return Err(CmdError::user("No recent file selected"));
                };
                if candidate.location.is_none()
                    && core.read(|r| r.editor().buffers.visiting(&path).is_none())?
                {
                    let stat =
                        ned_core::command::args::cancellable(&inv.cancel, core.services().vfs.stat(&path))
                            .await?;
                    ned_platform::fs::if_present(stat)
                        .map_err(|err| CmdError::user(format!("{}: {err}", path.display())))?
                        .ok_or_else(|| CmdError::user(format!("{} no longer exists", path.display())))?;
                }
                visit::find_at(&core, &inv, &path, candidate.location).await
            }
            Choice::Input(_) => Ok(()),
        }
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    session::define_picker(
        reg,
        PickerDef {
            name: Arc::from(NAME),
            build: Rc::new(build),
        },
    )?;
    command(
        reg,
        "file.recent",
        "Visit a recently visited file.\nUse `PATH:N` for line N, `PATH:N:C` for column C, or `PATH:N-M` to select whole lines.\n\nOn empty input, \\<picker>\\[prompt.submit_input] opens the most recent other file.",
        open_recent,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use ned_store::schema::recent::RecentRecord;

    #[test]
    fn a_pending_check_covers_only_the_visits_it_saw() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        let one = h.path("one");
        let two = h.path("two");
        h.update(|cx| {
            let ed = cx.editor();
            let view = ed.focused_view(ed.focused_frame().expect("frame")).expect("view");
            let ctx = PickerContext {
                view,
                buffer: ed.views[view].buffer,
                default: None,
                dir: PathBuf::new(),
                seed: None,
            };
            let journal = cx.services().store.journal::<RecentFiles>();
            let at = std::time::SystemTime::now();
            journal.append(RecentRecord::visit(&one, at));
            assert!(build(cx, &ctx).is_ok());
            journal.append(RecentRecord::visit(&two, at));
            assert!(build(cx, &ctx).is_ok());
            assert_eq!(cx.editor().ext.get_or_default::<Checking>().pending.len(), 2);
            journal.append(RecentRecord::forget(&one));
            journal.append(RecentRecord::forget(&two));
            assert!(build(cx, &ctx).is_err());
        });
    }
}
