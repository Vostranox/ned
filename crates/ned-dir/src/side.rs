// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Each tab has its own project tree window. `KeepsWindow` sends file visits to the main window.
//! Visiting a directory folds or expands it in place.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, KeymapId, ModeId, UnitId, ViewId};
use ned_core::command::args::cancellable;
use ned_core::command::dispatch::{CommandEnd, PostInvocationHook};
use ned_core::command::{ArgSpec, ArgValue, Args, CmdResult, Invocation, StaticPlace};
use ned_core::event::hooks::HookErrors;
use ned_core::list::{self, Visit};
use ned_core::mode::{Detect, ModeDef, ModeKind, activate};
use ned_core::option::opt;
use ned_core::project::root::{find_root, normalize};
use ned_core::prompt::{self, Asker};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::Value;
use ned_core::view::display_rule::{self, DisplayAction, DisplayParams, Fit};
use ned_core::view::{ops, side};
use ned_core::{AsyncCx, CmdError, Cx, Editor};
use smallvec::SmallVec;

use crate::buffer::{self, Source, Spot, entry_at, kept_open, place_after_render, place_later, state};
use crate::{listing, preview, subtree};

pub const MODE: &str = "project-tree";

ned_core::declare_options! {
    /// Whether the project tree reveals the file of the window you switch to: its directories expanded and
    /// the tree's point on it, the focus staying in your window.
    pub FOLLOW: bool = "dir.side_follow", default true, scopes GLOBAL, flags PERSIST, example false;
}

pub fn shown_tree(ed: &Editor) -> Option<(ViewId, BufferId)> {
    let frame = ed.focused_frame()?;
    let f = ed.frames.get(frame)?;
    side::windows(ed, frame, f.current).iter().find_map(|s| {
        let buf = ed.views.get(s.view)?.buffer;
        state(ed, buf).filter(|d| d.side).map(|_| (s.view, buf))
    })
}

pub(crate) fn tree_of(cx: &mut Cx<'_>, root: PathBuf) -> Result<BufferId, CmdError> {
    if let Some(buf) = buffer::find_listing(cx.editor(), &root, true) {
        return Ok(buf);
    }
    let buf = buffer::create_with(cx, root, Source::Dir, true)?;
    if let Some(mode) = ned_core::mode::named(cx.editor(), MODE) {
        activate::set_minor(cx, buf, mode, true, HookErrors::Report)
            .map_err(|e| CmdError::user(e.to_string()))?;
    }
    Ok(buf)
}

fn show(cx: &mut Cx<'_>, buf: BufferId) -> Result<ViewId, CmdError> {
    let (position, cols) = side::placement(cx.editor());
    let action = DisplayAction::Side {
        side: position.into(),
        slot: 0,
        size: Some(Fit::MaxRows(cols)),
    };
    let params = DisplayParams {
        dedicated: true,
        ..DisplayParams::PLAIN
    };
    let view = display_rule::display_buffer(cx, buf, action, params)
        .ok_or_else(|| CmdError::user("No room for the tree"))?;
    crate::look::side_font(cx.editor(), buf);
    buffer::hold_frame(cx, buf);
    Ok(view)
}

/// Shows the tree in the current tab without selecting it.
pub fn show_tree(cx: &mut Cx<'_>, root: PathBuf) -> Result<(ViewId, BufferId), CmdError> {
    let buf = tree_of(cx, root)?;
    Ok((show(cx, buf)?, buf))
}

/// Tree commands invoked from the tree itself use the main window's buffer.
fn dir_and_file(core: &AsyncCx, inv: &Invocation) -> Result<(PathBuf, Option<PathBuf>), CmdError> {
    let (dir, file) = core.read(|r| {
        let ed = r.editor();
        let from = side::kept(ed, inv.view)
            .and_then(|v| ed.views.get(v))
            .map_or(inv.buffer, |v| v.buffer);
        let b = ed.buffers.get(from);
        (
            b.map(|b| b.dir.clone()).unwrap_or_default(),
            b.and_then(|b| b.file.as_ref()).map(file_on_disk),
        )
    })?;
    if dir.as_os_str().is_empty() {
        return Err(CmdError::user("This buffer has no directory"));
    }
    Ok((dir, file))
}

async fn open(core: &AsyncCx, inv: &Invocation, select: bool) -> Result<(ViewId, BufferId), CmdError> {
    let (dir, file) = dir_and_file(core, inv)?;
    let root = find_root(core, &dir)
        .await?
        .map_or_else(|| normalize(&dir), |p| p.dir);
    let root = cancellable(&inv.cancel, on_disk(core, root)).await?;
    inv.cancel.check()?;
    core.update(|cx| {
        let (view, buf) = show_tree(cx, root)?;
        if select {
            ops::select(cx.editor(), view).map_err(|e| CmdError::user(e.to_string()))?;
        }
        if let Some(file) = file.filter(|_| opt(cx.editor(), FOLLOW, buf, view)) {
            reveal(cx, view, buf, &file);
        }
        Ok((view, buf))
    })?
}

/// Use the listing's spelling so moving up from `src` on a case-insensitive disk
/// keeps folders open under `Src`.
async fn on_disk(core: &AsyncCx, path: PathBuf) -> PathBuf {
    let vfs = core.services().vfs.clone();
    match vfs.canonicalize(&path).await {
        Ok(real) => ned_platform::path::on_disk(&path, &real),
        Err(_) => path,
    }
}

fn file_on_disk(file: &ned_core::files::FileBinding) -> PathBuf {
    file.canonical.as_deref().map_or_else(
        || file.path.clone(),
        |real| ned_platform::path::on_disk(&file.path, real),
    )
}

fn reveal(cx: &mut Cx<'_>, view: ViewId, buf: BufferId, file: &Path) {
    let Some(d) = state(cx.editor(), buf) else {
        return;
    };
    let Some(rel) = ned_platform::path::below(file, &d.root).filter(|rel| !rel.as_os_str().is_empty()) else {
        return;
    };
    let key: Arc<str> = Arc::from(listing::key_of_rel(&rel));
    let parents: Vec<&Path> = file.parent().into_iter().collect();
    let new: Vec<(Arc<str>, PathBuf)> = kept_open(&d.root, &parents)
        .into_iter()
        .filter(|(key, _)| !d.has_subtree(key))
        .collect();
    if new.is_empty() {
        let spot = Spot::Entry(key);
        let ed = cx.editor();
        if !buffer::place(ed, view, buf, &spot) {
            place_after_render(ed, view, buf, spot);
            buffer::relist(ed, buf);
            buffer::kick(cx, buf);
        }
        return;
    }
    place_after_render(cx.editor(), view, buf, Spot::Entry(key));
    if let Some(d) = buffer::state_mut(cx.editor(), buf) {
        d.subtrees.extend(new.iter().cloned());
    }
    buffer::rewatch(cx, buf);
    buffer::list_subtrees(cx, buf, new);
}

fn toggle(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let hidden = core.update(|cx| {
            let ed = cx.editor();
            let Some((view, _)) = shown_tree(ed) else {
                return Ok(false);
            };
            // The focus in either panel goes back to the main window, never to the other panel.
            if side::panel_selected(ed, view) {
                let main = side::main_window(ed, view).ok_or_else(|| CmdError::user("No main window"))?;
                ops::select(ed, main).map_err(|e| CmdError::user(e.to_string()))?;
            }
            ops::delete(ed, view).map_err(|e| CmdError::user(e.to_string()))?;
            Ok::<_, CmdError>(true)
        })??;
        if !hidden {
            open(&core, &inv, true).await?;
        }
        Ok(())
    })
}

fn focus(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let done = core.update(|cx| {
            let ed = cx.editor();
            let Some((tree, _)) = shown_tree(ed) else {
                return Ok(false);
            };
            let to = if list::target::selected_window(ed) == Some(tree) {
                side::main_window(ed, tree).ok_or_else(|| CmdError::user("No main window"))?
            } else {
                tree
            };
            ops::select(ed, to).map_err(|e| CmdError::user(e.to_string()))?;
            Ok::<_, CmdError>(true)
        })??;
        if !done {
            open(&core, &inv, true).await?;
        }
        Ok(())
    })
}

fn root(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let shown = core.read(|r| shown_tree(r.editor()))?;
        let (view, buf) = match shown {
            Some(tree) => tree,
            None => open(&core, &inv, true).await?,
        };
        let start = core
            .read(|r| state(r.editor(), buf).map(|d| d.root.clone()))?
            .ok_or_else(buffer::not_listing)?;
        let spec = ArgSpec::File {
            prompt: Arc::from("Tree root: "),
            must_exist: true,
            dir_only: true,
        };
        let picker = ned_complete::pickers::zoxide::PICKER;
        let dir = match prompt::ask_file_joining(&core, Asker::of(&inv), &spec, &start, picker).await? {
            ArgValue::Path(p) => p,
            ArgValue::Text(t) => PathBuf::from(&*t),
            _ => return Err(CmdError::user("No directory given")),
        };
        let dir = normalize(&ned_core::files::visit::resolve_path(&start, &dir));
        let dir = cancellable(&inv.cancel, on_disk(&core, dir)).await?;
        inv.cancel.check()?;
        core.update(|cx| move_to(cx, view, buf, dir, Destination::Place(Spot::FirstFile)))?
    })
}

/// On Windows, `c:\proj` and `C:\Proj` name the same directory.
fn same_dir(a: &Path, b: &Path) -> bool {
    ned_platform::path::below(a, b).is_some_and(|rest| rest.as_os_str().is_empty())
}

fn next_root<'a>(at: Option<&Path>, project: &'a Path, folder: &'a Path) -> &'a Path {
    if at.is_some_and(|at| same_dir(at, project)) && !same_dir(project, folder) {
        folder
    } else {
        project
    }
}

/// Tree roots store absolute paths even for a remote host's home directory.
fn resolved(ed: &Editor, path: &Path) -> PathBuf {
    buffer::absolute_on_host(ed, path).unwrap_or_else(|| path.to_path_buf())
}

fn side_here(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (dir, file) = dir_and_file(&core, &inv)?;
        let found = find_root(&core, &dir).await?.map(|p| p.dir);
        let in_project = found.is_some();
        let folder = normalize(&dir);
        let project = found.unwrap_or_else(|| folder.clone());
        let (project, folder, file) = core.read(|r| {
            let ed = r.editor();
            (
                resolved(ed, &project),
                resolved(ed, &folder),
                file.map(|f| resolved(ed, &f)),
            )
        })?;
        let project = cancellable(&inv.cancel, on_disk(&core, project)).await?;
        let folder = cancellable(&inv.cancel, on_disk(&core, folder)).await?;
        inv.cancel.check()?;
        core.update(|cx| {
            let ed = cx.editor();
            let what = if file.is_some() {
                "the file's directory"
            } else {
                "the buffer's directory"
            };
            let target = file.unwrap_or_else(|| folder.clone());
            let shown = shown_tree(ed);
            let at = shown.and_then(|(_, buf)| state(ed, buf).map(|d| d.root.clone()));
            let next = next_root(at.as_deref(), &project, &folder).to_path_buf();
            let shown_next = ned_platform::path::shown(&next).into_owned();
            let said = if same_dir(&project, &folder) {
                if in_project {
                    format!("Tree at {shown_next}, the project's root and {what}")
                } else {
                    format!("Tree at {shown_next}, {what} (in no project)")
                }
            } else if same_dir(&next, &project) {
                format!("Tree at the project's root, {shown_next}")
            } else {
                format!("Tree at {what}, {shown_next}")
            };
            match shown {
                None => {
                    let (view, buf) = show_tree(cx, next)?;
                    reveal(cx, view, buf, &target);
                }
                Some((view, buf)) if at.as_deref().is_some_and(|at| same_dir(at, &next)) => {
                    reveal(cx, view, buf, &target);
                }
                Some((view, buf)) => {
                    move_to(cx, view, buf, next, Destination::Reveal(&target))?;
                }
            }
            cx.editor().message(said);
            Ok(())
        })?
    })
}

fn visit(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let target = core.update(|cx| {
            let outside_tree =
                || CmdError::user("dir.side_visit works in the project tree (open it with dir.side)");
            let (buf, at) = list::grammar::point(cx, &inv).ok_or_else(outside_tree)?;
            let ed = cx.editor();
            let root = state(ed, buf)
                .filter(|d| d.side)
                .ok_or_else(outside_tree)?
                .root
                .clone();
            let (_, tag) = entry_at(ed, buf, at).ok_or_else(|| CmdError::user("No file on this line"))?;
            let entry = Arc::clone(&tag.entry);
            // A mouse press leaves focus unchanged, so select the tree for directory visits.
            if entry.is_dir {
                ops::select(cx.editor(), inv.view).map_err(|e| CmdError::user(e.to_string()))?;
            }
            match (entry.is_dir, &*entry.key) {
                (true, ".") => {
                    buffer::relist(cx.editor(), buf);
                    buffer::kick(cx, buf);
                    Ok::<_, CmdError>(None)
                }
                (true, "..") => {
                    let parent = ned_platform::fs::ssh::parent(&root)
                        .ok_or_else(|| CmdError::user("No parent directory"))?;
                    buffer::navigate(cx, inv.view, buf, parent, Spot::FirstFile)?;
                    Ok(None)
                }
                (true, _) => Ok(Some((buf, entry))),
                (false, _) => {
                    let ed = cx.editor();
                    let main =
                        side::main_window(ed, inv.view).ok_or_else(|| CmdError::user("No main window"))?;
                    ops::select(ed, main).map_err(|e| CmdError::user(e.to_string()))?;
                    Ok(Some((buf, entry)))
                }
            }
        })??;
        match target {
            Some((buf, entry)) if entry.is_dir => subtree::toggle_dir(&core, buf, &entry).await,
            Some((_, entry)) => preview::visit_file(&core, entry.path.clone(), Visit::Here).await,
            None => Ok(()),
        }
    })
}

/// Last buffer, tree root and visited path. Save As can change just the path.
#[derive(Default)]
struct Followed(Option<(BufferId, PathBuf, Option<PathBuf>)>);

struct Follow;

impl PostInvocationHook for Follow {
    fn after(&self, cx: &mut Cx<'_>, _ended: &CommandEnd<'_>) {
        follow(cx);
    }
}

fn follow(cx: &mut Cx<'_>) {
    let ed = cx.editor();
    let Some((tree, buf)) = shown_tree(ed) else {
        return;
    };
    let Some(selected) = list::target::selected_window(ed).filter(|v| *v != tree) else {
        return;
    };
    if !opt(ed, FOLLOW, buf, tree) {
        return;
    }
    let Some(shown) = ed.views.get(selected).map(|v| v.buffer) else {
        return;
    };
    let Some(root) = state(ed, buf).map(|d| d.root.clone()) else {
        return;
    };
    let file = ed
        .buffers
        .get(shown)
        .and_then(|b| b.file.as_ref())
        .map(file_on_disk);
    let now = Some((shown, root, file.clone()));
    let followed = &mut ed.ext.get_or_default::<Followed>().0;
    if *followed == now {
        return;
    }
    *followed = now;
    if let Some(file) = file {
        reveal(cx, tree, buf, &file);
    }
}

/// A following tree moves only if it was showing the main buffer's old project.
/// A directory selected by hand elsewhere stays put.
fn project_changed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let Some(Value::Handle(ned_core::value::Handle::Buffer(id))) = args.first() else {
        return Ok(Value::Nil);
    };
    let ed = cx.editor();
    let Some(b) = ed.buffers.get(*id) else {
        return Ok(Value::Nil);
    };
    let dir = b.dir.clone();
    let project = ned_core::project::root::cached_root(ed, &dir).flatten();
    if state(ed, *id).is_some() {
        buffer::name_listing(ed, *id, &dir, project.as_ref());
    }
    let dir = resolved(ed, &dir);
    let old = args
        .get(1)
        .and_then(Value::as_str)
        .map_or(dir.as_path(), Path::new);
    let next = project.map_or_else(|| dir.clone(), |p| p.dir);
    if same_dir(old, &next) {
        return Ok(Value::Nil);
    }
    let trees: Vec<_> = ed
        .views
        .iter()
        .filter_map(|(view, window)| {
            let buf = window.buffer;
            let tree = state(ed, buf)?;
            if !tree.side || !same_dir(&tree.root, old) || !opt(ed, FOLLOW, buf, view) {
                return None;
            }
            let main = side::main_window(ed, view)?;
            (ed.views.get(main)?.buffer == *id).then_some((view, buf))
        })
        .collect();
    if trees.is_empty() {
        return Ok(Value::Nil);
    }
    let target = ed
        .buffers
        .get(*id)
        .and_then(|b| b.file.as_ref())
        .map_or(dir, |file| resolved(ed, &file_on_disk(file)));
    for (view, buf) in trees {
        move_to(cx, view, buf, next.clone(), Destination::Reveal(&target))?;
    }
    Ok(Value::Nil)
}

pub(crate) enum Destination<'a> {
    Place(Spot),
    Reveal(&'a Path),
}

pub(crate) fn move_to(
    cx: &mut Cx<'_>,
    view: ViewId,
    buf: BufferId,
    next: PathBuf,
    destination: Destination<'_>,
) -> CmdResult {
    // Two tabs may share a listing until their roots diverge.
    if cx
        .editor()
        .views
        .iter()
        .any(|(other, v)| other != view && v.buffer == buf)
    {
        let new = tree_of(cx, next)?;
        cx.editor().show_buffer(view, new);
        crate::look::side_font(cx.editor(), new);
        buffer::hold_frame(cx, new);
        match destination {
            Destination::Reveal(target) => reveal(cx, view, new, target),
            Destination::Place(spot) => place_later(cx, view, new, spot),
        }
        return Ok(());
    }
    let target = match destination {
        Destination::Reveal(target) => target,
        Destination::Place(spot) => {
            buffer::reroot(cx, Some(view), buf, next, spot);
            return Ok(());
        }
    };
    let spot = ned_platform::path::below(target, &next)
        .filter(|rel| !rel.as_os_str().is_empty())
        .map_or(Spot::FirstFile, |rel| {
            Spot::Entry(Arc::from(listing::key_of_rel(&rel)))
        });
    let parents: Vec<&Path> = target.parent().into_iter().collect();
    buffer::reroot_opening(cx, Some(view), buf, next, &parents, spot);
    Ok(())
}

fn mode() -> ModeDef {
    ModeDef {
        id: ModeId(0),
        name: Arc::from(MODE),
        kind: ModeKind::Minor { global: false },
        parent: None,
        extra_parents: SmallVec::new(),
        lighter: None,
        keymap: KeymapId(0),
        options: Vec::new(),
        detect: Detect::default(),
        language: None,
        initial_state: None,
        setup: None,
        teardown: None,
        globalize: None,
        owner: UnitId::default(),
        doc: Arc::from(
            "The project tree (`dir.side`), a directory listing in a side window: the listing's keys, and \
             \\<project-tree>\\[dir.side_visit] to expand a directory or open a file in the main window, \
             \\<dir>\\[dir.subtree_toggle] to expand or show a file keeping the focus, \\[dir.up] to move \
             the root up and \\<project-tree>\\[dir.side] to hide the tree.",
        ),
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    reg.mode(mode())?;
    reg.post_invocation(Rc::new(Follow));
    reg.on(crate::look::subscription(
        reg.unit(),
        ned_core::event::EventKind::Feature(ned_core::project::root::CHANGED.into()),
        ned_core::event::Scope::Global,
        project_changed,
    ));
    buffer::define(
        reg,
        StaticPlace::Anywhere,
        &[
            (
                "dir.side",
                "Show the project tree, a listing of the project's root (else of the buffer's directory), in a \
                 side window with the focus in it, or hide it, the focus going back to the main window. Names \
                 and the header use `side.font_family` from the first frame.",
                toggle,
            ),
            (
                "dir.side_focus",
                "Move the focus between the project tree and the main window, showing the tree when it is \
                 hidden.",
                focus,
            ),
            (
                "dir.side_root",
                "Move the project tree's root to a directory you pick, zoxide's directories listed under the \
                 start directory's entries.",
                root,
            ),
            (
                "dir.side_here",
                "Move the project tree's root to the current buffer's project root and show its file there, \
                 from any buffer or from the tree (which takes the main window's buffer); pressed again, to \
                 the buffer's directory and back. Shows the tree when it is hidden.",
                side_here,
            ),
        ],
    )?;
    buffer::define(
        reg,
        StaticPlace::Modes(&["project-tree"]),
        &[(
            "dir.side_visit",
            "In the project tree (`dir.side`): expand or fold the directory at point, the tree \
             focused, or open the file at point in the main window and focus it.",
            visit,
        )],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tree_on_windows_keeps_open_what_differs_only_in_case_or_separators() {
        use ned_platform::path::Style;
        if Style::HOST != Style::Windows {
            return;
        }
        let open = [
            Path::new(r"c:\Src\proj\a\b"),
            Path::new("//wsl.localhost/d/home/me/x"),
        ];
        let kept: Vec<String> = kept_open(Path::new("C:/src/Proj"), &open)
            .into_iter()
            .map(|(key, path)| format!("{key}={}", ned_platform::path::shown(&path)))
            .collect();
        assert_eq!(kept, ["a=C:/src/Proj/a", "a/b=C:/src/Proj/a/b"]);
        let kept = kept_open(Path::new(r"\\wsl.localhost\d\home"), &open);
        assert_eq!(kept.len(), 2, "a WSL share as either spelling: {kept:?}");
    }
}
