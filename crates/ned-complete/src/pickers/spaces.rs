// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The picker accepts new names because switching or moving can create a space.

use std::pin::pin;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::{join_all, select};
use ned_base::{FrameId, Generation};
use ned_core::decor::icon::Icon;
use ned_core::redisplay::modeline;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::TaskScope;
use ned_core::space;
use ned_core::view::ops;
use ned_core::{CmdError, Cx, Editor};
use ned_git::{GitService, RepoHandle, RepoSnapshot, Scopes};
use rustc_hash::FxHashMap;

use crate::session::{self, EmptyInput, PickerContext, PickerDef, SessionSpec, SortOrder};
use crate::source::{Candidate, CandidateBatch, CandidateSink, Category, Source, SourceRequest, deliver};

const OWN: Icon = Icon::new("space", "◆", "");

const OTHER: Icon = Icon::new("space", "◇", "");

fn build_names(cx: &mut Cx<'_>, ctx: &PickerContext) -> Result<SessionSpec, CmdError> {
    let ed = cx.editor();
    let frame = ops::locate(ed, ctx.view)
        .map(|at| at.frame)
        .or_else(|| ed.focused_frame())
        .ok_or_else(|| CmdError::user("No frame to show a space in"))?;
    let own = space::space_of(ed, frame);
    let candidates: Vec<Candidate> = space::by_recency(ed, frame)
        .into_iter()
        .filter_map(|id| {
            let name = space::name(ed, id)?;
            let held = space::buffers(ed, id).len();
            let plural = if held == 1 { "" } else { "s" };
            let row = Candidate::new(name)
                .with_annotation(format!("{held} buffer{plural}"))
                .with_icon(if id == own { OWN } else { OTHER });
            let face = (id != own)
                .then(|| modeline::space_state(ed, frame, id))
                .flatten()
                .and_then(|state| state.face);
            Some(match face {
                Some(face) => row.with_icon_face(face),
                None => row,
            })
        })
        .collect();
    Ok(SessionSpec {
        // Keep the source's recency order. Frecency sorting can put short names first.
        sort: SortOrder::Store,
        icons: true,
        empty_input: EmptyInput::First,
        ..SessionSpec::new(
            "Space: ",
            Rc::new(SpaceRows::new(candidates, shown_repos(ed, frame))),
        )
    })
}

const SHORT_COMMIT: usize = 7;

/// Omit stale repository data if the refresh takes longer than this.
const FRESH_WAIT: Duration = Duration::from_millis(250);

const READ: Scopes = Scopes::HEAD.union(Scopes::STATUS);

#[derive(Clone)]
struct SpaceRows {
    candidates: Vec<Candidate>,
    repos: FxHashMap<Arc<str>, RepoHandle>,
}

impl Source for SpaceRows {
    fn name(&self) -> &str {
        "spaces"
    }

    fn category(&self) -> Category {
        Category::Text
    }

    fn start(&self, cx: &mut Cx<'_>, _req: SourceRequest, sink: CandidateSink) -> Result<(), CmdError> {
        let mut old: Vec<RepoHandle> = Vec::new();
        for repo in self.repos.values() {
            if !unread(&repo.snapshot()).is_empty() && !old.iter().any(|seen| seen.same(repo)) {
                old.push(repo.clone());
            }
        }
        if old.is_empty() {
            deliver(cx, sink, self.rows());
            return Ok(());
        }
        let source = self.clone();
        cx.spawn(TaskScope::Detached, "complete.space_rows", move |core| {
            Box::pin(async move {
                let due = core.services().clock.now() + FRESH_WAIT;
                let reads = join_all(old.iter().map(|repo| repo.refreshed(READ)));
                select(pin!(reads), pin!(core.sleep_until(due))).await;
                let _ = sink.push(source.rows()).await;
                sink.close();
            })
        });
        Ok(())
    }
}

impl SpaceRows {
    fn new(candidates: Vec<Candidate>, repos: FxHashMap<Arc<str>, RepoHandle>) -> SpaceRows {
        SpaceRows { candidates, repos }
    }

    fn rows(&self) -> CandidateBatch {
        let rows = self.candidates.iter().map(|row| {
            let Some((branch, dirty)) = self
                .repos
                .get(&row.text)
                .and_then(|repo| branch_of(&repo.snapshot()))
            else {
                return row.clone();
            };
            let mut text = row.annotation.as_deref().unwrap_or_default().to_owned();
            text.push_str("  ⎇ ");
            text.push_str(&branch);
            if dirty {
                text.push_str("  ●");
            }
            row.clone().with_annotation(text)
        });
        CandidateBatch(rows.collect())
    }
}

fn shown_repos(ed: &Editor, frame: FrameId) -> FxHashMap<Arc<str>, RepoHandle> {
    space::by_recency(ed, frame)
        .into_iter()
        .filter_map(|id| Some((space::name(ed, id)?, shown_repo(ed, id)?)))
        .collect()
}

/// The innermost open repository for the space's selected window.
pub fn shown_repo(ed: &Editor, id: space::SpaceId) -> Option<RepoHandle> {
    let buffer = ed.buffers.get(space::shown_buffer(ed, id)?)?;
    let path = buffer
        .file
        .as_ref()
        .map_or(buffer.dir.as_path(), |f| f.path.as_path());
    ed.ext
        .get::<GitService>()?
        .repos()
        .into_iter()
        .filter(|repo| path.starts_with(&repo.paths().worktree))
        .max_by_key(|repo| repo.paths().worktree.as_os_str().len())
}

/// A cached snapshot may be stale if the repository changed while out of view.
fn unread(snapshot: &RepoSnapshot) -> Scopes {
    READ.iter()
        .filter(|&part| snapshot.stale.contains(part) || snapshot.refreshed(part) == Generation::ZERO)
        .fold(Scopes::empty(), |all, part| all | part)
}

fn branch_of(snapshot: &RepoSnapshot) -> Option<(String, bool)> {
    let old = unread(snapshot);
    if old.contains(Scopes::HEAD) {
        return None;
    }
    let branch = match (&snapshot.head.branch, &snapshot.head.oid) {
        (Some(branch), _) => branch.clone(),
        (None, Some(oid)) => oid.chars().take(SHORT_COMMIT).collect(),
        (None, None) => return None,
    };
    let dirty = !old.contains(Scopes::STATUS) && !snapshot.status.entries.is_empty();
    Some((branch, dirty))
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    session::define_picker(
        reg,
        PickerDef {
            name: Arc::from(space::PICKER),
            build: Rc::new(build_names),
        },
    )
}
