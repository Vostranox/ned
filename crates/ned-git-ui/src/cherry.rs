// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `git cherry` lists commits oldest first.

use std::sync::Arc;

use ned_base::BufferId;
use ned_core::command::Args;
use ned_core::mode::ModeDef;
use ned_core::prompt::Asker;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::section::{SectionSpec, SectionWriter};
use ned_core::{AsyncCx, CmdError, CmdResult, Cx, Editor, Invocation, TaskScope};
use ned_git::{RepoHandle, RepoSnapshot, Scopes};
use parking_lot::Mutex;

use crate::branch::{local_upstream, ref_names};
use crate::menus::RefInput;
use crate::menus::{self, choose_ref, read_git, repository};
use crate::sections::{self, Faces, GIT_MODE, GitView, SectionData, What, mode_def};
use crate::status;
use crate::suffixes::register;

pub const CHERRY_MODE: &str = "git-cherry";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cherry {
    /// `-` means upstream has an equivalent change.
    pub sign: char,
    pub hash: String,
    pub subject: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct CherryRead {
    head: String,
    head_subject: String,
    upstream: String,
    upstream_subject: String,
    cherries: Vec<Cherry>,
}

pub fn parse_cherries(out: &str) -> Vec<Cherry> {
    out.lines()
        .filter_map(|line| {
            let mut words = line.splitn(3, ' ');
            let sign = words.next()?.chars().next().filter(|c| matches!(c, '+' | '-'))?;
            let hash = words.next()?.to_owned();
            let subject = words.next().unwrap_or_default().to_owned();
            Some(Cherry { sign, hash, subject })
        })
        .collect()
}

struct CherryBuffer(Arc<Mutex<Arc<CherryRead>>>);

pub(crate) fn is_cherry_buffer(ed: &Editor, b: BufferId) -> bool {
    ed.buffers
        .get(b)
        .is_some_and(|buffer| buffer.ext.get::<CherryBuffer>().is_some())
}

struct CherryView {
    faces: Faces,
    read: Arc<Mutex<Arc<CherryRead>>>,
}

impl CherryView {
    fn header(&self, w: &mut SectionWriter, label: &str, branch: &str, subject: &str) {
        w.insert(label, None);
        w.insert(branch, Some(self.faces.branch_local));
        w.insert(" ", None);
        w.line(subject, None);
    }
}

impl GitView for CherryView {
    fn mode(&self) -> &str {
        CHERRY_MODE
    }

    fn scopes(&self) -> Scopes {
        Scopes::empty()
    }

    fn build(
        &self,
        _repo: &RepoHandle,
        snapshot: &Arc<RepoSnapshot>,
        w: &mut SectionWriter,
    ) -> Result<(), CmdError> {
        let read = self.read.lock().clone();
        let faces = self.faces;
        w.section("headers", "", |w| {
            let branch = ned_git::parse::refs::short_name(&read.head);
            self.header(w, "Head:     ", branch, &read.head_subject);
            self.header(w, "Upstream: ", &read.upstream, &read.upstream_subject);
        });
        w.line("", None);
        w.section("cherries", "", |w| {
            sections::counted_heading(w, &faces, "Cherry commits", read.cherries.len());
            for cherry in &read.cherries {
                let rev: Arc<str> = Arc::from(cherry.hash.as_str());
                let spec = SectionSpec::new("commit", &cherry.hash)
                    .item(SectionData::item(snapshot, What::Commit(rev)));
                let sign_face = if cherry.sign == '+' {
                    faces.added
                } else {
                    faces.dimmed
                };
                w.section_with(spec, |w| {
                    w.insert(&cherry.sign.to_string(), Some(sign_face));
                    w.insert(" ", None);
                    w.insert(&cherry.hash, Some(faces.hash));
                    w.insert(" ", None);
                    status::write_subject(w, &cherry.subject, &faces);
                    w.heading("", None);
                });
            }
        });
        Ok(())
    }
}

async fn subject(repo: &RepoHandle, rev: &str) -> String {
    read_git(repo, &["log", "-1", "--format=%s", rev, "--"])
        .await
        .map(|s| s.trim().to_owned())
        .unwrap_or_default()
}

async fn compare(repo: &RepoHandle, head: String, upstream: String) -> Result<CherryRead, CmdError> {
    let out = read_git(repo, &["cherry", "-v", "--abbrev", &upstream, &head]).await?;
    Ok(CherryRead {
        head_subject: subject(repo, &head).await,
        upstream_subject: subject(repo, &upstream).await,
        head,
        upstream,
        cherries: parse_cherries(&out),
    })
}

pub(crate) fn refresh(cx: &mut Cx<'_>, b: BufferId, repo: RepoHandle) {
    let Some(buffer) = cx
        .editor()
        .buffers
        .get(b)
        .and_then(|b| b.ext.get::<CherryBuffer>())
    else {
        return;
    };
    let state = Arc::clone(&buffer.0);
    let before = state.lock().clone();
    cx.spawn(TaskScope::QuitScoped, "git-cherry", move |core| {
        Box::pin(async move {
            let result = compare(&repo, before.head.clone(), before.upstream.clone()).await;
            let _ = core.update(|cx| {
                let ed = cx.editor();
                if ed.buffers.get(b).is_none() || !Arc::ptr_eq(&state.lock(), &before) {
                    return;
                }
                match result {
                    Ok(read) => {
                        *state.lock() = Arc::new(read);
                        sections::request_render(ed, b);
                    }
                    Err(err) => ed.report_error("git", &err),
                }
            });
        })
    });
}

async fn cherry(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let names = ref_names(&repo).await?;
    let branch = choose_ref(
        &core,
        &inv,
        "Cherry head",
        &names.local,
        names.current.as_deref(),
        RefInput::AnyLocalBranch,
    )
    .await?;
    let head = format!("refs/heads/{branch}");
    let upstream_of = local_upstream(&repo, &branch).await.ok().flatten();
    let mut others = names.all();
    let point = crate::point::AtPoint::read(&core, &inv)?;
    // A pruned tracking ref can still be configured and share a name with a local branch.
    let default = upstream_of
        .filter(|name| *name != head && names.contains_ref(name))
        .map(|name| {
            let short = ned_git::parse::refs::short_name(&name);
            others.iter().find(|s| *s == short).cloned().unwrap_or(name)
        })
        .or_else(|| point.full_ref().filter(|name| others.contains(name)))
        .or_else(|| point.revision().map(str::to_owned))
        .filter(|rev| *rev != branch && *rev != head);
    others.retain(|rev| *rev != branch && *rev != head);
    let upstream = menus::choose_with_history(
        &core,
        Asker::of(&inv),
        "Cherry upstream",
        &others,
        default.as_deref(),
        false,
        Some(menus::REVISION_HISTORY),
    )
    .await?;
    menus::check_rev(&upstream)?;
    let read = compare(&repo, head, upstream).await?;
    core.update(|cx| {
        let ed = cx.editor();
        let shared = sections::find_view(ed, &repo, CHERRY_MODE)
            .and_then(|b| Some((b, Arc::clone(&ed.buffers.get(b)?.ext.get::<CherryBuffer>()?.0))));
        if let Some((b, state)) = shared {
            *state.lock() = Arc::new(read);
            sections::request_render(ed, b);
            return sections::show_other(cx, b, true).map(drop);
        }
        let faces = Faces::of(ed).ok_or_else(|| CmdError::user("git is not set up"))?;
        let state = Arc::new(Mutex::new(Arc::new(read)));
        let view = CherryView {
            faces,
            read: Arc::clone(&state),
        };
        let name = format!("cherry: {}", status::repo_name(&repo));
        let b = sections::open_view(cx, &repo, &name, Arc::new(view))?;
        if let Some(buffer) = cx.editor().buffers.get_mut(b) {
            buffer.ext.insert(CherryBuffer(state));
        }
        Ok(())
    })?
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let git = ned_core::mode::named(reg.editor(), GIT_MODE)
        .ok_or_else(|| RegisterError::Invalid(Arc::from("the git-page mode is not defined")))?;
    let owner = reg.unit();
    reg.mode(ModeDef {
        lighter: Some(Arc::from("Cherry")),
        ..mode_def(
            CHERRY_MODE,
            git,
            owner,
            "The commits of a branch that its upstream lacks.",
        )
    })?;
    register(
        reg,
        &[(
            "git.cherry",
            "Show the commits of a branch that its upstream lacks (git cherry). The revision defaults to the \
             ref or commit at point.",
            |c, i, a| Box::pin(cherry(c, i, a)),
        )],
    )
}
