// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Keep shell input across directory changes. Complete paths in the directory the command will use.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::{Asker, ask, directory_label};
use crate::command::args::{ArgSpec, ArgValue, Initial};
use crate::command::def::{CmdError, CmdResult};
use crate::cx::{AsyncCx, Cx};
use crate::editor::Editor;
use crate::project::root::find_root;
use std::cell::RefCell;
use std::rc::Rc;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Pivot {
    Read,
    To(PathBuf),
}

/// `git.run_shell` can start at the repository root even when the buffer is elsewhere.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Origin {
    /// The directory whose project root the prompt moves to.
    pub dir: PathBuf,
    /// Where it moves back to from the project root.
    pub back: PathBuf,
}

impl From<PathBuf> for Origin {
    fn from(dir: PathBuf) -> Origin {
        Origin {
            back: dir.clone(),
            dir,
        }
    }
}

#[derive(Clone, Debug)]
struct Asking {
    back: PathBuf,
    dir: PathBuf,
    /// Keep the original directory's project root even after a pivot.
    root: Option<PathBuf>,
    pivot: RefCell<Option<(Pivot, String)>>,
}

#[derive(Clone, Copy, Debug)]
pub struct DirPrompt<'a> {
    pub what: &'a str,
    pub history: &'a str,
    pub map: &'a str,
}

pub async fn read(
    core: &AsyncCx,
    asker: Asker,
    prompt: DirPrompt<'_>,
    origin: impl Into<Origin>,
    mut dir: PathBuf,
    seed: impl Fn(&Editor) -> String,
) -> Result<(Arc<str>, PathBuf), CmdError> {
    let Origin { dir: start, back } = origin.into();
    let root = find_root(core, &start).await?.map(|r| r.dir);
    let mut kept: Option<String> = None;
    loop {
        let (label, input) = core.update(|cx| {
            let ed = cx.editor();
            let _ = crate::view::flushed_buffer_of(ed, asker.origin);
            let label = format!("{} ({}): ", prompt.what, directory_label(ed, &dir));
            (label, kept.take().unwrap_or_else(|| seed(ed)))
        })?;
        let spec = ArgSpec::Text {
            prompt: Arc::from(label),
            history: Some(Arc::from(prompt.history)),
            initial: Initial::Text(Arc::from(input)),
        };
        let (id, replies) = super::open_in(core, &asker, &spec, None, Some(prompt.map), Some(&dir), None)?;
        let asked = Rc::new(Asking {
            back: back.clone(),
            dir: dir.clone(),
            root: root.clone(),
            pivot: RefCell::default(),
        });
        core.update(|cx| attach(cx.editor(), id, &asked))?;
        let answer = super::wait(core, &asker, id, replies).await;
        let pivot = asked.pivot.take();
        match (answer, pivot) {
            (Ok(ArgValue::Text(command)), _) => return Ok((command, dir)),
            (Err(CmdError::Quit), Some((pivot, input))) => {
                dir = match pivot {
                    Pivot::To(to) => to,
                    Pivot::Read => read_dir(core, asker.clone()).await?,
                };
                kept = Some(input);
            }
            (Ok(_), _) => return Err(CmdError::user("The prompt reads a command")),
            (Err(err), _) => return Err(err),
        }
    }
}

fn attach(ed: &mut Editor, id: ned_base::PromptId, asked: &Rc<Asking>) {
    if let Some(buffer) = ed.prompts.get(id).map(|p| p.buffer)
        && let Some(b) = ed.buffers.get_mut(buffer)
    {
        b.ext.insert(Rc::clone(asked));
    }
}

async fn read_dir(core: &AsyncCx, asker: Asker) -> Result<PathBuf, CmdError> {
    let spec = ArgSpec::File {
        prompt: Arc::from("Run in: "),
        must_exist: true,
        dir_only: true,
    };
    match ask(core, asker, &spec, None).await? {
        ArgValue::Path(path) => Ok(path),
        ArgValue::Text(text) => Ok(PathBuf::from(&*text)),
        _ => Err(CmdError::user("Not a directory")),
    }
}

pub fn pivot_dir(cx: &mut Cx<'_>) -> CmdResult {
    pivot(cx, |_| Ok(Pivot::Read))
}

pub fn pivot_root(cx: &mut Cx<'_>) -> CmdResult {
    pivot(cx, |asking| {
        let to = match &asking.root {
            Some(root) if !same_dir(root, &asking.dir) => root.clone(),
            _ => asking.back.clone(),
        };
        if same_dir(&to, &asking.dir) {
            return Err(CmdError::user(if asking.root.is_some() {
                "Already at the project root"
            } else {
                "Not in a project"
            }));
        }
        Ok(Pivot::To(to))
    })
}

/// Ignore trailing separators when deciding whether a pivot would move.
fn same_dir(a: &Path, b: &Path) -> bool {
    a.components().eq(b.components())
}

fn pivot(cx: &mut Cx<'_>, choose: impl FnOnce(&Asking) -> Result<Pivot, CmdError>) -> CmdResult {
    let ed = cx.editor();
    let frame = ed.focused_frame().ok_or_else(no_prompt)?;
    let id = super::buffer::innermost(ed, frame).ok_or_else(no_prompt)?;
    let input = super::buffer::input(ed, id).unwrap_or_default();
    let asking = ed
        .prompts
        .get(id)
        .and_then(|p| ed.buffers.get(p.buffer))
        .and_then(|b| b.ext.get::<Rc<Asking>>())
        .ok_or_else(no_prompt)?;
    let pivot = choose(asking)?;
    asking.pivot.replace(Some((pivot, input)));
    // The prompt closes as for `prompt.abort`. The command reading it sees the pivot and asks again.
    super::buffer::abort_innermost(cx);
    Ok(())
}

fn no_prompt() -> CmdError {
    CmdError::user("No directory pivot for this prompt")
}
