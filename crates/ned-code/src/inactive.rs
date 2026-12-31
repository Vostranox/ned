// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Inactive preprocessor branches use the `inactive-code` face. Their stored ranges follow edits.
//! After the first usable server report, local evaluation stops until detach.

use std::ops::Range;
use std::sync::Arc;

use ned_base::{BufferId, CancelToken, Cancelled, Pos, Prio, Version, ViewId};
use ned_core::event::{EventKind, Scope};
use ned_core::face::FaceSpec;
use ned_core::option::{OptType, opt};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::syntax::state::{SyntaxState, state as syntax_state};
use ned_core::{CmdError, Cx, Editor, TaskScope, Value, decor};
use ned_lsp::{InactiveRegionsParams, ServerHandle, Uri};
use ned_text::{DecorFilter, Decoration};
use rustc_hash::FxHashMap;
use smallvec::SmallVec;

use crate::attach;
use crate::util::{event_buffer, subscription};

pub const NAMESPACE: &str = "inactive-regions";

pub const FACE: &str = "inactive-code";

/// Over the syntax faces and rainbow delimiters (150), under the searches' highlights (200).
const PRIORITY: i32 = 160;

ned_core::declare_options! {
    /// Dim inactive preprocessor branches in C-family files. Changing this option updates every open
    /// buffer. While dimming is off, server reports still update the ranges shown when you turn it
    /// back on. Without a report, the editor checks the file and `editing.inactive_defines`.
    /// Branches with unknown conditions keep their syntax colours.
    /// Off by default in every scheme. Set `ned.opt.editing.inactive_regions = true` in init.lua
    /// to enable it.
    pub ENABLE: bool = "editing.inactive_regions", default false, scopes GLOBAL, flags PERSIST,
        apply apply_enable;
    /// The macros `editing.inactive_regions` takes as defined at the top of each file it decides without
    /// a server, as a build's `-D` flags define them (only whether they are defined counts). Per project
    /// in `.ned/project.toml`: `"editing.inactive_defines" = ["DEBUG", "USE_GL"]` under `[options]`;
    /// `init.lua`: `ned.opt.editing.inactive_defines = { "DEBUG" }`; in `settings.toml`:
    /// `inactive_defines = ["DEBUG"]` under `[editing]`.
    pub DEFINES: Vec<Arc<str>> = "editing.inactive_defines", default Vec::new(),
        scopes GLOBAL | MODE | PROJECT, flags SAFE, type OptType::List(Box::new(OptType::Str)),
        apply apply_defines;
}

#[derive(Debug, Default)]
struct Inactive {
    /// Keep the previous visibility for reports that arrive while init.lua runs.
    enabled: bool,
    buffers: FxHashMap<BufferId, Tracked>,
    next_ticket: u64,
}

#[derive(Debug, Default)]
struct Tracked {
    served: bool,
    evaluated: Option<Version>,
    /// Only results matching this ticket can replace the regions.
    pending: Option<u64>,
}

fn inactive(ed: &mut Editor) -> &mut Inactive {
    ed.ext.get_or_default::<Inactive>()
}

fn enabled(ed: &Editor) -> bool {
    ed.ext.get::<Inactive>().is_some_and(|state| state.enabled)
}

pub fn regions(ed: &Editor, b: BufferId) -> Vec<Range<Pos>> {
    let (Some(ns), Some(buffer)) = (ed.reg.namespaces.id(NAMESPACE), ed.buffers.get(b)) else {
        return Vec::new();
    };
    let filter = DecorFilter {
        namespaces: Some(vec![ns]),
        ..DecorFilter::default()
    };
    let len = buffer.text().len();
    let mut found: Vec<Range<Pos>> = buffer
        .decor()
        .query(0..len.max(1), &filter)
        .map(|(range, _, _)| range)
        .collect();
    found.sort_by_key(|r| (r.start, r.end));
    found
}

/// Keep the current regions if the change log no longer reaches `version`.
pub fn show(ed: &mut Editor, b: BufferId, version: Version, regions: Vec<Range<Pos>>) {
    ed.flush(b);
    let ns = decor::namespace(ed, NAMESPACE);
    let Some(face) = ed.reg.faces.id(FACE) else {
        return;
    };
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return;
    };
    let mut made: Vec<Decoration> = regions
        .into_iter()
        .map(|range| Decoration {
            priority: PRIORITY,
            ..Decoration::highlight(range, face)
        })
        .collect();
    if buffer.version() != version {
        let Some(changes) = buffer.changes().since(version) else {
            return;
        };
        crate::diagnostics_ui::decorate::moved(&mut made, &changes);
    }
    buffer.derived().decor.replace(ns, None, made);
}

fn clear(ed: &mut Editor, b: BufferId) {
    ed.flush(b);
    if let Some(ns) = ed.reg.namespaces.id(NAMESPACE)
        && let Some(buffer) = ed.buffers.get_mut(b)
    {
        buffer.derived().decor.replace(ns, None, Vec::new());
    }
}

fn set_visible(ed: &mut Editor, b: BufferId, on: bool) {
    ed.flush(b);
    if let Some(ns) = ed.reg.namespaces.id(NAMESPACE)
        && let Some(buffer) = ed.buffers.get_mut(b)
    {
        buffer.derived().decor.set_visible(ns, on);
    }
}

fn ticket(ed: &mut Editor, b: BufferId) -> u64 {
    let state = inactive(ed);
    state.next_ticket += 1;
    let ticket = state.next_ticket;
    state.buffers.entry(b).or_default().pending = Some(ticket);
    ticket
}

/// `None` means the language has no preprocessor.
fn spawn(
    cx: &mut Cx<'_>,
    b: BufferId,
    version: Version,
    prio: Prio,
    work: impl FnOnce() -> Option<Vec<Range<Pos>>> + Send + 'static,
) {
    let ticket = ticket(cx.editor(), b);
    let cpu = cx.services().cpu.clone();
    cx.spawn(TaskScope::Detached, "inactive_regions", move |core| {
        Box::pin(async move {
            let found = cpu.run(prio, CancelToken::detached(), move |_| work()).await;
            let _ = core.update(|cx| landed(cx.editor(), b, ticket, version, found));
        })
    });
}

fn landed(
    ed: &mut Editor,
    b: BufferId,
    ticket: u64,
    version: Version,
    found: Result<Option<Vec<Range<Pos>>>, Cancelled>,
) {
    let current = inactive(ed)
        .buffers
        .get_mut(&b)
        .filter(|tracked| tracked.pending == Some(ticket));
    let Some(tracked) = current else {
        return;
    };
    tracked.pending = None;
    match found {
        Ok(Some(regions)) => {
            show(ed, b, version, regions);
            if !enabled(ed) {
                set_visible(ed, b, false);
            }
        }
        Ok(None) => {
            inactive(ed).buffers.remove(&b);
            clear(ed, b);
        }
        // Only pool shutdown cancels this detached job.
        Err(Cancelled) => {}
    }
}

fn evaluate(cx: &mut Cx<'_>, b: BufferId) {
    let ed = cx.editor();
    let Some(tree) = syntax_state(ed, b).and_then(SyntaxState::tree).cloned() else {
        return;
    };
    let defines = opt(ed, DEFINES, b, ViewId::default());
    let version = tree.version();
    inactive(ed).buffers.entry(b).or_default().evaluated = Some(version);
    spawn(cx, b, version, Prio::Background, move || {
        ned_lang::preproc::inactive_regions(tree.root(), tree.text(), &defines)
    });
}

fn step(cx: &mut Cx<'_>) {
    let ed = cx.editor();
    let Some(state) = ed.ext.get::<Inactive>().filter(|s| !s.buffers.is_empty()) else {
        return;
    };
    // Wait for the final inactive_defines before evaluating a local tree.
    if ned_lua::unit::reloading(ed) {
        return;
    }
    let mut due: SmallVec<[BufferId; 4]> = SmallVec::new();
    let mut gone: SmallVec<[BufferId; 4]> = SmallVec::new();
    for (&b, tracked) in &state.buffers {
        if tracked.served || tracked.pending.is_some() {
            continue;
        }
        let Some(buffer) = ed.buffers.get(b) else {
            gone.push(b);
            continue;
        };
        let Some(syntax) = buffer.ext.get::<SyntaxState>() else {
            gone.push(b);
            continue;
        };
        let Some(tree) = syntax.tree() else {
            continue;
        };
        let fresh = tree.version() == buffer.version();
        if tracked.evaluated != Some(tree.version()) && (fresh || !syntax.parsing()) {
            due.push(b);
        }
    }
    for b in gone {
        inactive(ed).buffers.remove(&b);
        clear(ed, b);
    }
    for b in due {
        evaluate(cx, b);
    }
}

/// clangd omits the version, so use the last text sent.
pub(crate) fn reported(cx: &mut Cx<'_>, server: &ServerHandle, params: InactiveRegionsParams) {
    let ed = cx.editor();
    let uri = Uri::from(&params.text_document.uri);
    let Some((b, snapshot)) = attach::pushed(ed, server, &uri, params.text_document.version) else {
        return;
    };
    let Some(encoding) = server.encoding() else {
        return;
    };
    if !attach::accept_report(ed, b, attach::Report::InactiveRegions, &snapshot) {
        return;
    }
    inactive(ed).buffers.entry(b).or_default().served = true;
    spawn(cx, b, snapshot.version, Prio::Interactive, move || {
        let regions = params.regions.iter();
        Some(
            regions
                .map(|&range| encoding.byte_range(&snapshot.text, range))
                .collect(),
        )
    });
}

/// A server that stopped may still have a report on the CPU pool.
pub(crate) fn forget_pending(ed: &mut Editor, b: BufferId) {
    if let Some(tracked) = ed
        .ext
        .get_mut::<Inactive>()
        .and_then(|state| state.buffers.get_mut(&b))
        && tracked.served
    {
        tracked.pending = None;
    }
}

pub(crate) fn detached(ed: &mut Editor, b: BufferId) {
    if inactive(ed).buffers.remove(&b).is_some() {
        clear(ed, b);
        if enabled(ed) {
            inactive(ed).buffers.insert(b, Tracked::default());
        }
    }
}

fn apply_enable(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    ned_lua::unit::apply_after_reload(cx, ENABLE.name, sync_enable);
    Ok(Value::Nil)
}

/// Server ranges follow edits even while hidden. Disabling dimming discards local ranges and
/// invalidates pending local evaluations because the current tree can supply them again.
fn sync_enable(cx: &mut Cx<'_>) {
    let ed = cx.editor();
    let on = opt(ed, ENABLE, BufferId::default(), ViewId::default());
    if std::mem::replace(&mut inactive(ed).enabled, on) == on {
        return;
    }
    let buffers: Vec<_> = ed.buffers.iter().map(|(b, _)| b).collect();
    for b in buffers {
        if inactive(ed).buffers.get(&b).is_some_and(|tracked| tracked.served) {
            set_visible(ed, b, on);
        } else if on {
            if syntax_state(ed, b).is_some() {
                inactive(ed).buffers.entry(b).or_default();
            }
        } else {
            inactive(ed).buffers.remove(&b);
            clear(ed, b);
        }
    }
}

fn apply_defines(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    for tracked in inactive(cx.editor()).buffers.values_mut() {
        tracked.evaluated = None;
    }
    Ok(Value::Nil)
}

fn on_mode_changed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let ed = cx.editor();
    if let Some(b) = event_buffer(args)
        && enabled(ed)
    {
        let tracked = inactive(ed).buffers.entry(b).or_default();
        tracked.evaluated = None;
        if !tracked.served {
            tracked.pending = None;
        }
    }
    Ok(Value::Nil)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    let shadow = reg.editor().reg.faces.id("shadow");
    reg.face(
        FACE,
        FaceSpec {
            inherit: shadow.into_iter().collect(),
            ..FaceSpec::default()
        },
    );
    decor::namespace(reg.editor(), NAMESPACE);
    reg.background("inactive_regions", step);
    reg.on(subscription(
        reg.unit(),
        Scope::Global,
        EventKind::BufferModeChanged,
        on_mode_changed,
    ));
    Ok(())
}
