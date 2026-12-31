// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Visit picker choices from the prompt's origin window. Location jumps push
//! the old position on the global mark ring.

use std::path::{Path, PathBuf};

use ned_base::{BufferId, ViewId};
use ned_core::command::{ArgValue, Args, CmdResult, Invocation, InvokeOrigin};
use ned_core::files::visit;
use ned_core::list::index::{FileRef, LocPos, Target};
use ned_core::view::side;
use ned_core::{AsyncCx, CmdError, Editor};

use crate::source::Candidate;

const DIR_OPEN: &str = "dir.open";

pub(crate) fn path_of(candidate: &Candidate, dir: &Path) -> PathBuf {
    match &candidate.target {
        Some(Target::Location {
            file: FileRef::Path(path),
            ..
        })
        | Some(Target::Dir(path)) => visit::resolve_path(dir, path),
        _ => visit::resolve_path(dir, Path::new(&*candidate.text)),
    }
}

/// A location in the file name overrides the buffer's saved point.
pub(crate) async fn find_file(core: &AsyncCx, inv: &Invocation, path: &Path) -> CmdResult {
    visit::find_named(core, inv.view, path, &inv.cancel).await?;
    Ok(())
}

/// Treat the path literally, even if it ends in a location.
pub(crate) async fn find_at(
    core: &AsyncCx,
    inv: &Invocation,
    path: &Path,
    location: Option<ned_base::FileLocation>,
) -> CmdResult {
    visit::find_at(core, inv.view, path, location, &inv.cancel).await?;
    Ok(())
}

pub(crate) fn visitable(target: &Target) -> bool {
    matches!(
        target,
        Target::Location { .. } | Target::Buffer(_) | Target::Dir(_)
    )
}

pub(crate) async fn jump(core: &AsyncCx, inv: &Invocation, target: &Target) -> CmdResult {
    match target {
        Target::Location { file, at, .. } => {
            let view = begin_jump(core, inv)?;
            let buffer = match file {
                FileRef::Path(path) => visit::find(core, view, path, &inv.cancel).await?,
                FileRef::Buffer(b) => {
                    let b = *b;
                    return core.update(|cx| show_at(cx.editor(), view, b, *at))?;
                }
            };
            core.update(|cx| place(cx.editor(), view, buffer, *at))?;
            Ok(())
        }
        Target::Buffer(b) => {
            let b = *b;
            core.update(|cx| show(cx.editor(), inv.view, b).map(drop))?
        }
        Target::Dir(dir) => list_dir(core, inv, dir).await,
        _ => Err(CmdError::user("Nothing here visits that")),
    }
}

/// For redirected jumps, save the mark in the receiving window.
pub(super) fn begin_jump(core: &AsyncCx, inv: &Invocation) -> Result<ViewId, CmdError> {
    let view = core.update(|cx| main_of(cx.editor(), inv.view))?;
    core.update(|cx| ned_core::select::marks::push_jump(cx.editor(), view))??;
    Ok(view)
}

/// A saved location can still name a placeholder after it has been replaced.
fn show_at(ed: &mut Editor, view: ViewId, buffer: BufferId, at: LocPos) -> CmdResult {
    let receiving = show(ed, view, buffer)?;
    let live = ned_core::view::buffer_of(ed, receiving)?;
    place(ed, receiving, live, at);
    Ok(())
}

pub(crate) fn show(ed: &mut Editor, view: ViewId, b: BufferId) -> Result<ViewId, CmdError> {
    let b = ned_core::session::restore::live(ed, b).ok_or_else(|| CmdError::user("The buffer was killed"))?;
    if ed.views.get(view).is_some_and(|v| v.buffer != b) {
        ned_core::view::history::record(ed, view);
    }
    Ok(ed.show_buffer(view, b))
}

/// Redirect jumps from windows that keep their buffer to the main window.
pub(crate) fn main_of(ed: &mut Editor, view: ViewId) -> ViewId {
    let Some(main) = side::kept(ed, view) else {
        return view;
    };
    let _ = ned_core::view::ops::select(ed, main);
    main
}

pub(super) fn place(ed: &mut Editor, view: ViewId, buffer: BufferId, at: LocPos) {
    ed.flush(buffer);
    let Some(b) = ed.buffers.get(buffer) else {
        return;
    };
    let pos = ned_core::list::target::byte_of(b.text(), at);
    ned_core::files::location::place(ed, view, buffer, pos, None);
}

async fn list_dir(core: &AsyncCx, inv: &Invocation, dir: &Path) -> CmdResult {
    let command = core
        .read(|r| r.editor().reg.commands.id(DIR_OPEN))?
        .ok_or_else(|| {
            CmdError::user(format!(
                "{} is a directory, and the directory browser is not available",
                dir.display()
            ))
        })?;
    let args = Args(smallvec::smallvec![ArgValue::Path(dir.to_path_buf())]);
    ned_core::command::dispatch::run_nested(core, inv, command, InvokeOrigin::Key, Some(args)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_restored_location_moves_point_in_the_replacement_buffer() {
        use ned_core::buffer::{BufferKind, BufferSpec};
        use ned_core::session::{doc::BufferEntry, record, restore};

        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        let path = h.path("waiting.txt");
        let core = h.core().clone();
        let mut doc = record::finish(&core, core.read(|r| record::capture(r.editor())).expect("free"));
        doc.buffers.push(BufferEntry {
            name: "waiting.txt".into(),
            kind: "file".into(),
            data: serde_json::json!({ "path": path.to_string_lossy() }),
            props: None,
        });
        h.run("restore", move |core| async move {
            restore::restore(&core, &doc).await.expect("restored");
        })
        .expect("restore finished");
        h.update(|cx| {
            let ed = cx.editor();
            let view = ed.focused_view(ed.focused_frame().expect("frame")).expect("view");
            let old = ed.buffers.by_name("waiting.txt").expect("placeholder");
            let live = ed.create_buffer(BufferSpec::new("visited", BufferKind::Special));
            restore::supersede(ed, old, live);
            assert_eq!(restore::live(ed, old), Some(live));
            cx.edit(live).expect("edit").insert(0, "alpha").expect("text");
            show_at(cx.editor(), view, old, LocPos::Byte(2)).expect("jump");
            let v = &cx.editor().views[view];
            assert_eq!((v.buffer, v.sels.primary().head), (live, 2));
        });
    }
}
