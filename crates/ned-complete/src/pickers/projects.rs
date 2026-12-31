// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Choosing a project counts as a visit even if the action prompt is cancelled.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_core::command::{Args, CmdResult, Invocation, look_up};
use ned_core::list::index::Target;
use ned_core::prompt::Asker;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{AsyncCx, CmdError};
use ned_store::schema::projects::Projects;

use super::{abbreviate_dir, buffer_dir, command, fd, rg, visit};
use crate::session::{self, Choice, EmptyInput, SessionSpec, SortOrder};
use crate::source::fixed::StaticSource;
use crate::source::{Candidate, Category};

const ACTIONS: [&str; 3] = ["Find file", "Find regexp", "Directory"];

fn roots(projects: &Projects, found: &[PathBuf]) -> Vec<Candidate> {
    let mut seen = std::collections::HashSet::new();
    projects
        .projects
        .iter()
        .map(|p| &p.root)
        .chain(found)
        .filter(|root| seen.insert(*root))
        .map(|root| Candidate::new(abbreviate_dir(root)).with_target(Target::Dir(root.clone())))
        .collect()
}

async fn read_root(core: &AsyncCx, inv: &Invocation) -> Result<(PathBuf, Asker), CmdError> {
    let store = core.services().store.clone();
    let doc = store.document::<Projects>("projects");
    let (saved, asker) = super::working(
        core,
        inv,
        ("project.switch", "Projects"),
        "Reading projects",
        look_up(core, inv, async {
            doc.read()
                .await
                .map_err(|why| CmdError::user(format!("Cannot read projects: {why}")))
        }),
    )
    .await?;
    let found: Vec<PathBuf> = core.read(|r| {
        r.editor()
            .projects
            .known()
            .into_iter()
            .map(|p| p.dir.clone())
            .collect()
    })?;
    let here = buffer_dir(core, inv)?;
    let mut candidates = roots(&saved, &found);
    let by_root: std::collections::HashMap<_, _> = candidates
        .iter()
        .filter_map(|c| match &c.target {
            Some(Target::Dir(root)) => Some((root.as_path(), c.text.clone())),
            _ => None,
        })
        .collect();
    let project = |dir: &Path| dir.ancestors().find_map(|root| by_root.get(root));
    let current = project(&here).cloned();
    let previous = core.read(|r| {
        ned_core::view::history::visited_directories(r.editor())
            .filter_map(project)
            .find(|name| Some(*name) != current.as_ref())
            .cloned()
    })?;
    candidates.sort_by_key(|c| {
        (
            Some(&c.text) == current.as_ref(),
            Some(&c.text) != previous.as_ref(),
        )
    });
    if candidates.is_empty() {
        return Err(CmdError::user("No known projects"));
    }
    let spec = SessionSpec {
        empty_input: EmptyInput::First,
        sort: SortOrder::Store,
        ..SessionSpec::new(
            "Switch to project: ",
            Rc::new(StaticSource::new("projects", Category::Directory, candidates)),
        )
    };
    match session::pick(core, asker, spec).await? {
        Choice::Candidate(Candidate {
            target: Some(Target::Dir(root)),
            ..
        }) => Ok((root, Asker::of(inv))),
        Choice::Candidate(candidate) => Ok((PathBuf::from(&*candidate.text), Asker::of(inv))),
        Choice::Input(text) if !text.is_empty() => {
            let here = buffer_dir(core, inv)?;
            let root = ned_core::files::visit::resolve_path(&here, Path::new(&*text));
            let check = async {
                let stat = core
                    .services()
                    .vfs
                    .stat(&root)
                    .await
                    .map_err(|err| CmdError::user(format!("{}: {err}", root.display())))?;
                if stat.kind != ned_platform::fs::FileKind::Dir {
                    return Err(CmdError::user(format!("Not a directory: {}", root.display())));
                }
                Ok(root)
            };
            super::working(
                core,
                inv,
                ("project.switch", "Projects"),
                "Checking directory",
                look_up(core, inv, check),
            )
            .await
        }
        Choice::Input(_) => Err(CmdError::user("No project given")),
    }
}

async fn read_action(core: &AsyncCx, asker: Asker, root: &Path) -> Result<Arc<str>, CmdError> {
    let candidates = ACTIONS.iter().map(|a| Candidate::new(*a)).collect();
    let source = StaticSource::choices("project-actions", Category::Text, candidates);
    let spec = SessionSpec {
        sort: SortOrder::Store,
        require_match: true,
        default: Some(Arc::from(ACTIONS[0])),
        ..SessionSpec::new(format!("In {}: ", abbreviate_dir(root)), Rc::new(source))
    };
    match session::pick(core, asker, spec).await? {
        Choice::Candidate(candidate) => Ok(candidate.text),
        Choice::Input(text) if !text.is_empty() => Ok(text),
        Choice::Input(_) => Ok(Arc::from(ACTIONS[0])),
    }
}

fn switch(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (root, asker) = read_root(&core, &inv).await?;
        let name = root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let visited = root.as_path();
        core.services()
            .store
            .document::<Projects>("projects")
            .update(move |projects| projects.visit(visited, &name, std::time::SystemTime::now()));
        match &*read_action(&core, asker, &root).await? {
            "Find regexp" => rg::grep_in(&core, &inv, Asker::of(&inv), root).await,
            "Directory" => visit::find_file(&core, &inv, &root).await,
            _ => fd::find_in(&core, &inv, Asker::of(&inv), root).await,
        }
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    command(
        reg,
        "project.switch",
        "Switch to a known project, then choose what to do there.\n\nOn empty input, \\<picker>\\[prompt.submit_input] selects the most recently visited other project.",
        switch,
    )
}
