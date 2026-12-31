// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The UI can bypass the core only for the current route epoch.
//! `Editor::routing_changed` invalidates the route before redisplay rebuilds it.

use std::rc::Rc;
use std::sync::Arc;

use ned_base::InputSeq;
use ned_core::buffer::Buffer;
use ned_core::command::{kbd_macro, lookup};
use ned_core::editor::RouteChange;
use ned_core::keymap::{describe, prefix_arg};
use ned_core::option::opt;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::term::TermRouter;
use ned_core::value::Value;
use ned_core::{CmdError, Cx, Editor};
use ned_display::{RouteMode, TermHandle, TermRoute, TermState};

use crate::{lifecycle, manager, state};

ned_core::declare_options! {
    /// Whether keys typed into a terminal go from the UI straight to its program.
    /// The typing bypass makes echo independent of a busy core, in char and passthrough state; off sends
    /// every key through the core (the kill switch).
    pub TYPING_BYPASS: bool = "terminal.typing_bypass", default true, scopes GLOBAL, apply reroute;
}

fn reroute(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    cx.editor().routing_changed(RouteChange::Keymap);
    Ok(Value::Nil)
}

struct Router;

impl TermRouter for Router {
    fn activity(&self, ed: &Editor, buffer: ned_base::BufferId) -> Option<ned_core::term::TermActivity> {
        Some(manager::entry(ed, buffer)?.shared.activity())
    }

    fn route(&self, ed: &Editor, epoch: u64) -> Option<Arc<TermRoute>> {
        mark_visible(ed);
        build(ed, epoch)
    }

    fn hidden_input(&self, ed: &Editor, buffer: &Buffer) -> bool {
        let state = state::keys_of(ed, buffer.modal.state);
        matches!(state, TermState::Char | TermState::Passthrough)
            && manager::entry(ed, buffer.id)
                .filter(|entry| lifecycle::program_running(entry))
                .and_then(|entry| entry.shared.job_handle())
                .is_some_and(ned_proc::JobHandle::hidden_input)
    }

    fn key_released(&self, ed: &mut Editor, press: InputSeq) {
        manager::release_key(ed, press);
    }
}

pub(crate) fn build(ed: &Editor, epoch: u64) -> Option<Arc<TermRoute>> {
    let frame = ed.focused_frame()?;
    let view = ed.focused_view(frame)?;
    let b = ed.views.get(view)?.buffer;
    if !opt(ed, TYPING_BYPASS, b, view) || lookup::has_keyboard(ed) {
        return None;
    }
    let entry = manager::entry(ed, b)?;
    if !lifecycle::program_running(entry) || manager::writing(ed, b) {
        return None;
    }
    // The state-only chord set cannot see conditional layers above the terminal map.
    use ned_core::keymap::layer::{LayerWhen, priority};
    if ed.reg.layers.iter().any(|layer| {
        layer.priority >= priority::TERMINAL_CHAR
            && matches!(
                layer.when,
                LayerWhen::Mode(_) | LayerWhen::MajorState(..) | LayerWhen::When(_)
            )
    }) {
        return None;
    }
    let state = ed.buffers.get(b)?.modal.state;
    let mode = match state::keys_of(ed, state) {
        TermState::Char => RouteMode::Char,
        TermState::Passthrough => RouteMode::Passthrough,
        TermState::Copy | TermState::Exited => return None,
    };
    Some(Arc::new(TermRoute {
        epoch,
        view,
        term: Arc::clone(&entry.shared) as TermHandle,
        mode,
        reserved: Arc::new(describe::reserved_chords(ed, state)),
        prefix_pending: prefix_arg::input_pending(ed),
        recording_macro: kbd_macro::recording(ed),
        replay_pending: kbd_macro::replay_pending(ed),
    }))
}

/// Previews count for UI wakes but supply no grid size.
fn mark_visible(ed: &Editor) {
    let terminals = manager::buffers(ed);
    if terminals.is_empty() {
        return;
    }
    manager::forget_grids(ed);
    let shown = manager::shown_windows(ed);
    let previews: Vec<_> = ned_core::view::ops::visible_frames(ed)
        .flat_map(|f| &f.floats)
        .map(|f| f.view)
        .chain(shown.iter().map(|(v, _)| *v))
        .filter_map(|v| ned_core::term::ScreenPreview::target(ed, v))
        .collect();
    for &b in terminals {
        let Some(entry) = manager::entry(ed, b) else {
            continue;
        };
        let visible = shown.iter().any(|(_, shows)| *shows == b);
        entry.shared.set_visible(visible || previews.contains(&b));
        // Showing a different terminal in the same grid may produce no resize event.
        if visible {
            manager::fit(ed, b, &shown);
        }
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    reg.term_router(Rc::new(Router));
    Ok(())
}
