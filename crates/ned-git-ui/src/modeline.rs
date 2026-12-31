// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The branch segment uses the latest snapshot. The gutter looks up repositories for file buffers.

use ned_base::FaceId;
use ned_core::decor::icon::{BRANCH, WORKTREE};
use ned_core::face::ensure_face;
use ned_core::files::visit::abbreviate;
use ned_core::option::opt;
use ned_core::redisplay::modeline::{
    GIT_BRANCH, SegmentCx, Span, define_rust_segment, define_segment_about, icon_text,
};
use ned_core::registry::{RegisterError, Registrar};
use ned_git::RepoHandle;

use crate::sections::repo_of;

pub const SEGMENT: &str = "branch";

const SHORT_COMMIT: usize = 7;

#[derive(Clone, Copy, Debug)]
struct Branch(FaceId);

fn head(s: &SegmentCx<'_>) -> Option<(RepoHandle, String)> {
    if !opt(s.editor, GIT_BRANCH, s.buffer.id, s.view.id) {
        return None;
    }
    let repo = repo_of(s.editor, s.buffer.id)?;
    let head = repo.snapshot().head.clone();
    let name = match (&head.branch, &head.oid) {
        (Some(branch), _) => branch.clone(),
        (None, Some(oid)) => oid.chars().take(SHORT_COMMIT).collect(),
        (None, None) => return None,
    };
    Some((repo, name))
}

/// Linked worktrees have a private Git directory separate from the common directory.
fn linked(repo: &RepoHandle) -> bool {
    let paths = repo.paths();
    paths.git_dir != paths.common_dir
}

fn render(s: &SegmentCx<'_>) -> Vec<Span> {
    let (Some(Branch(face)), Some((repo, name))) = (s.editor.ext.get::<Branch>(), head(s)) else {
        return Vec::new();
    };
    let icon = if linked(&repo) { WORKTREE } else { BRANCH };
    let text = match icon_text(s.editor, icon) {
        Some(icon) => format!("{icon} {name}"),
        None => name,
    };
    vec![Span::new(text, &[*face])]
}

fn about(s: &SegmentCx<'_>) -> Option<String> {
    let (repo, name) = head(s)?;
    let said = if linked(&repo) {
        let paths = repo.paths();
        let main = paths.common_dir.parent().unwrap_or(&paths.common_dir);
        format!(
            "Worktree {} on {name}, of {}",
            abbreviate(&paths.worktree),
            abbreviate(main)
        )
    } else {
        format!("Branch {name}")
    };
    Some(format!("{said}; click to list the branches"))
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let face = ensure_face(reg.editor(), "modeline-branch");
    reg.extension(Branch(face));
    define_rust_segment(reg, SEGMENT, render);
    define_segment_about(reg, SEGMENT, about);
    Ok(())
}
