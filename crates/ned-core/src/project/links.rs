// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Navigation links external buffers to every project of the source until the buffer dies.
//! `\[file.find]` creates no link. Only open buffers count under `external_roots`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use ned_base::{BufferId, ModeId};

use crate::cx::Cx;
use crate::editor::Editor;
use crate::event::{EventKind, Scope, Subscription};
use crate::project::root::{absolute, cached_root};
use crate::registry::Registrar;
use crate::value::{Callback, Handle, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Member {
    Own,
    Linked,
    External,
}

#[derive(Default)]
struct Links(HashMap<BufferId, Vec<PathBuf>>);

pub fn linked(ed: &Editor, buffer: BufferId) -> &[PathBuf] {
    ed.ext
        .get::<Links>()
        .and_then(|links| links.0.get(&buffer))
        .map_or(&[], Vec::as_slice)
}

pub fn link(ed: &mut Editor, reached: BufferId, from: BufferId) {
    let (Some(target), Some(origin)) = (ed.buffers.get(reached), ed.buffers.get(from)) else {
        return;
    };
    if reached == from || target.file.is_none() {
        return;
    }
    let dir = absolute(ed, &target.dir);
    let own = cached_root(ed, &origin.dir).flatten().map(|root| root.dir);
    let roots: Vec<PathBuf> = own
        .into_iter()
        .chain(linked(ed, from).iter().cloned())
        .filter(|root| !super::root::belongs_to(ed, &dir, root))
        .collect();
    if roots.is_empty() {
        return;
    }
    let links = ed.ext.get_or_default::<Links>().0.entry(reached).or_default();
    for root in roots {
        if !links.contains(&root) {
            links.push(root);
        }
    }
}

pub struct Members<'a> {
    ed: &'a Editor,
    root: &'a Path,
    external: Vec<PathBuf>,
}

impl<'a> Members<'a> {
    pub fn of(ed: &'a Editor, root: &'a Path) -> Members<'a> {
        let external = super::config::external_roots(ed, root);
        Members { ed, root, external }
    }

    /// Use the same lexical path as [`link`] so `app/../inc` falls outside `app`.
    pub fn member(&self, buffer: BufferId) -> Option<Member> {
        let dir = absolute(self.ed, &self.ed.buffers.get(buffer)?.dir);
        if super::root::belongs_to(self.ed, &dir, self.root) {
            Some(Member::Own)
        } else if self
            .external
            .iter()
            .any(|root| ned_platform::path::below(&dir, root).is_some())
        {
            Some(Member::External)
        } else {
            let linked = linked(self.ed, buffer).iter().any(|root| root == self.root);
            linked.then_some(Member::Linked)
        }
    }

    pub fn joined(&self, major: ModeId) -> Vec<(BufferId, Member)> {
        self.ed
            .buffers
            .iter()
            .filter(|(_, b)| b.major == major && b.file.is_some())
            .filter_map(|(id, _)| Some((id, self.member(id)?)))
            .filter(|(_, member)| *member != Member::Own)
            .collect()
    }
}

fn on_killed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, crate::CmdError> {
    if let Some(Value::Handle(Handle::Buffer(buffer))) = args.first()
        && let Some(links) = cx.editor().ext.get_mut::<Links>()
    {
        links.0.remove(buffer);
    }
    Ok(Value::Nil)
}

pub(crate) fn install(reg: &mut Registrar<'_>) {
    reg.on(Subscription {
        id: Default::default(),
        kind: EventKind::BufferKilled,
        priority: 0,
        scope: Scope::Global,
        once: false,
        is_async: false,
        callback: Callback::Rust(Rc::new(on_killed)),
        owner: reg.unit(),
    });
}

#[cfg(test)]
mod tests {
    use ned_display::RouteEpoch;

    use super::*;
    use crate::buffer::{BufferKind, BufferSpec};

    #[test]
    fn external_members_use_the_platforms_path_comparison() {
        let mut ed = Editor::new(RouteEpoch::new());
        let b = ed
            .create_buffer(BufferSpec::new("a.c", BufferKind::File).in_dir(PathBuf::from("/p/External/lib")));
        let members = Members {
            ed: &ed,
            root: Path::new("/p/app"),
            external: vec![PathBuf::from("/p/external")],
        };
        assert_eq!(
            members.member(b) == Some(Member::External),
            ned_platform::RUNNING_ON_WINDOWS
        );
    }
}
