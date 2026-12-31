// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Terminal placement and the per-project quake terminal.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, ViewId};
use ned_core::buffer::kind;
use ned_core::command::args::Args;
use ned_core::command::invocation::Invocation;
use ned_core::list::target;
use ned_core::option::{OptType, opt};
use ned_core::project::root::find_root;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::term::{PreparedTerminal, TermStarter};
use ned_core::view::side::Side;
use ned_core::view::{DisplayAction, DisplayParams, Fit, Tab, display_buffer, display_unselected, ops};
use ned_core::{AsyncCx, CmdError, CmdResult, CommandDef, Cx, Editor, Handler};
use ned_display::TermState;

use crate::manager::{self, Placement, TermKind, TermSpec};
use crate::shell_integration;

/// The popup requests these rows at once because a terminal does not grow with its output.
const POPUP_ROWS: u16 = 25;

const POPUP: DisplayParams = DisplayParams {
    height: Fit::MaxRows(POPUP_ROWS),
    ..DisplayParams::POPUP
};

pub fn show(cx: &mut Cx<'_>, b: BufferId, placement: Placement) -> Option<ViewId> {
    let (action, params) = match placement {
        Placement::Popup => (DisplayAction::BottomPopup, POPUP),
        Placement::Window => (DisplayAction::Same, selected()),
        Placement::Tab => (DisplayAction::Tab, selected()),
        Placement::Hidden => return None,
    };
    display_buffer(cx, b, action, params)
}

pub fn show_unselected(cx: &mut Cx<'_>, sender: ViewId, b: BufferId) -> Option<ViewId> {
    display_unselected(cx, sender, b, DisplayAction::BottomPopup, POPUP)
}

fn selected() -> DisplayParams {
    DisplayParams {
        select: true,
        ..DisplayParams::PLAIN
    }
}

pub(crate) fn named(name: &str) -> Option<Placement> {
    Some(match name {
        "popup" => Placement::Popup,
        "window" => Placement::Window,
        "tab" => Placement::Tab,
        "hidden" => Placement::Hidden,
        _ => return None,
    })
}

ned_core::option_enum! {
    /// Where the quake terminal shows (`terminal.toggle_position`).
    pub enum TogglePosition {
        /// Below the windows, in the side slot popups show in.
        Bottom = "bottom",
        /// Above the windows, in the top side slot, which popups leave alone.
        Top = "top",
    }
}

ned_core::declare_options! {
    /// The height of the quake terminal (`\[terminal.toggle]`) in percent of the frame's rows, its mode line
    /// included, from 10 to 90. A change shows the next time the terminal is toggled on.
    pub TOGGLE_SIZE: u8 = "terminal.toggle_size", default 50, scopes GLOBAL,
        type OptType::Int { min: 10, max: 90 }, example 40;
    /// Where the quake terminal shows, full width: `bottom` below the windows, where popups show, or `top`
    /// above them. A change shows the next time the terminal is toggled on.
    pub TOGGLE_POSITION: TogglePosition = "terminal.toggle_position", default TogglePosition::Bottom,
        scopes GLOBAL, example TogglePosition::Top;
}

/// Keyed by the launch project's root, falling back to the launch directory.
#[derive(Default)]
struct Quakes(HashMap<PathBuf, BufferId>);

pub(crate) fn quake_root(ed: &Editor, b: BufferId) -> Option<&Path> {
    ed.ext
        .get::<Quakes>()?
        .0
        .iter()
        .find_map(|(root, &id)| (id == b).then_some(root.as_path()))
}

pub(crate) fn forget(ed: &mut Editor, b: BufferId) {
    if let Some(quakes) = ed.ext.get_mut::<Quakes>() {
        quakes.0.retain(|_, id| *id != b);
    }
}

pub(crate) fn remember_quake(ed: &mut Editor, root: PathBuf, b: BufferId) {
    if let Some(buffer) = ed.buffers.get_mut(b) {
        buffer.props.kind = Arc::from(kind::QUAKE);
        ed.ext.get_or_default::<Quakes>().0.insert(root, b);
    }
}

/// Show the terminal in the original tab. Leave focus where the user moved it.
fn show_quake(cx: &mut Cx<'_>, origin: ViewId, b: BufferId) -> Option<ViewId> {
    let ed = cx.editor();
    let percent = opt(ed, TOGGLE_SIZE, BufferId::default(), ViewId::default());
    let side = match opt(ed, TOGGLE_POSITION, BufferId::default(), ViewId::default()) {
        TogglePosition::Bottom => Side::Bottom,
        TogglePosition::Top => Side::Top,
    };
    let action = DisplayAction::Side {
        side,
        slot: 0,
        size: Some(Fit::Max(percent)),
    };
    if target::selected_window(ed) == Some(origin) {
        display_buffer(cx, b, action, selected())
    } else {
        display_unselected(cx, origin, b, action, DisplayParams::PLAIN)
    }
}

/// Tab indices can change while the project root or shell scripts are pending.
fn origin_tab(ed: &Editor, origin: ViewId) -> Option<&Tab> {
    ed.views.get(origin)?;
    let loc = ops::locate(ed, origin)?;
    ned_core::server::frontend_of(ed, loc.frame)?;
    ed.frames.get(loc.frame)?.tabs.get(loc.tab)
}

fn shown_quake(ed: &Editor, tab: &Tab) -> Option<(BufferId, ViewId)> {
    tab.slots().find_map(|slot| {
        let b = ed.views.get(slot.view)?.buffer;
        quake_root(ed, b).map(|_| (b, slot.view))
    })
}

fn hide(ed: &mut Editor, view: ViewId) -> CmdResult {
    let view = if let Some(at) = ops::locate(ed, view)
        && let Some(buffer) = ed.views.get(view).map(|v| v.buffer)
        && ned_core::view::config::unzoom(ed, view)
    {
        // Zoom moved the popup's buffer to a main window. Its restored slot has a new view.
        let tab = &ed.frames[at.frame].tabs[at.tab];
        if ed.views.get(tab.selected).is_some_and(|v| v.buffer == buffer) {
            tab.selected
        } else {
            target::shown_in(ed, tab, buffer).ok_or(CmdError::Cancelled)?
        }
    } else {
        view
    };
    if ops::locate(ed, view).is_some_and(|loc| loc.place == ops::Place::Window) {
        return ned_core::view::history::give_up(ed, view)
            .map(drop)
            .map_err(|err| CmdError::user(err.to_string()));
    }
    ops::quit(ed, view).map_err(|err| CmdError::user(err.to_string()))
}

enum First {
    Hidden,
    Root(PathBuf),
    Dir(PathBuf),
}

/// A quake terminal keeps its original project even after the shell changes directory.
fn first_step(ed: &mut Editor, origin: ViewId, b: BufferId) -> Result<First, CmdError> {
    let tab = origin_tab(ed, origin).ok_or(CmdError::Cancelled)?;
    if let Some((_, view)) = shown_quake(ed, tab) {
        hide(ed, view)?;
        return Ok(First::Hidden);
    }
    if let Some(root) = quake_root(ed, b) {
        return Ok(First::Root(root.to_path_buf()));
    }
    Ok(First::Dir(ned_core::view::buffer_dir(ed, origin)))
}

fn quake(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let root = match core.update(|cx| first_step(cx.editor(), inv.view, inv.buffer))?? {
            First::Hidden => return Ok(()),
            First::Root(root) => root,
            First::Dir(dir) if ned_platform::fs::ssh::is_absolute(&dir) => {
                find_root(&core, &dir).await?.map_or(dir, |root| root.dir)
            }
            First::Dir(dir) => dir,
        };
        if let Some(saved) = core.read(|r| {
            let ed = r.editor();
            if ed.ext.get::<Quakes>().is_some_and(|q| q.0.contains_key(&root)) {
                return None;
            }
            crate::session::saved_quake(ed, &root)
        })? {
            ned_core::session::restore::materialize(&core, saved).await?;
        }
        shell_integration::scripts_ready(&core).await;
        core.update(|cx| toggle(cx, inv.view, root))?
    })
}

fn toggle(cx: &mut Cx<'_>, origin: ViewId, root: PathBuf) -> CmdResult {
    let ed = cx.editor();
    let tab = origin_tab(ed, origin).ok_or(CmdError::Cancelled)?;
    let known = ed
        .ext
        .get::<Quakes>()
        .and_then(|q| q.0.get(&root).copied())
        .filter(|b| ed.buffers.get(*b).is_some());
    if let Some(b) = known {
        if let Some(view) = target::shown_in(ed, tab, b) {
            return hide(ed, view);
        }
        show_quake(cx, origin, b);
        return Ok(());
    }
    let spec = manager::shell_spec(Arc::from("quake"), root.clone(), Placement::Hidden);
    manager::spawn_shown(cx, spec, |cx, b| {
        remember_quake(cx.editor(), root, b);
        show_quake(cx, origin, b)
    })?;
    Ok(())
}

struct Starter;

impl Starter {
    fn spec(argv: &[String], dir: &Path) -> TermSpec {
        let argv: Vec<OsString> = argv.iter().map(OsString::from).collect();
        TermSpec {
            name: manager::default_name(&argv),
            kind: if argv.is_empty() {
                TermKind::Shell
            } else {
                TermKind::Command
            },
            argv,
            cwd: dir.to_path_buf(),
            env: Vec::new(),
            placement: Placement::Window,
            state: TermState::Char,
            follow: false,
        }
    }
}

impl TermStarter for Starter {
    fn prepare(
        &self,
        cx: &mut Cx<'_>,
        argv: &[String],
        dir: &Path,
        view: ViewId,
        name: Option<&str>,
    ) -> PreparedTerminal {
        manager::prepare_window(cx, Self::spec(argv, dir), view, name)
    }

    fn start(
        &self,
        cx: &mut Cx<'_>,
        argv: &[String],
        dir: &Path,
        view: ViewId,
    ) -> Result<BufferId, CmdError> {
        manager::spawn_shown(cx, Self::spec(argv, dir), |cx, b| {
            cx.editor().show_buffer(view, b);
            Some(view)
        })
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    reg.term_starter(Rc::new(Starter));
    reg.command(CommandDef::anywhere(
        "terminal.toggle",
        "Toggle the project's quake terminal in a full-width slot at the bottom or the top of the frame.",
        Handler::Async(quake),
    ))
    .map(|_| ())
}
