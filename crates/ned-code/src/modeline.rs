// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The mode line shows indexing in the activity area so it stays visible when space is tight.

use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, FaceId};
use ned_core::command::dispatch::run_nested;
use ned_core::command::{ArgValue, Args};
use ned_core::decor::icon::Icon;
use ned_core::diagnostics::{Counts, Severity};
use ned_core::face::ensure_face;
use ned_core::files::visit::abbreviate;
use ned_core::menu::{self, SuffixAction};
use ned_core::redisplay::modeline::{
    Activity, SegmentCx, Span, define_buffer_activity, define_rust_segment, define_segment_about, icon_text,
};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::Value;
use ned_core::{AsyncCx, CmdError, CmdResult, CommandDef, Editor, Handler, Invocation};
use ned_lsp::{LspError, ServerHandle, ServerPhase};

use crate::attach;
use crate::diagnostics_ui::{self, Faces};

pub const SEGMENT: &str = "tooling";

pub const SERVER_SEGMENT: &str = "lsp";

pub const MARK: Icon = Icon::new("language-server", "\u{ea86}", "lsp");

pub const MENU: &str = "lsp.menu";

#[derive(Clone, Copy, Debug)]
struct SegmentFaces {
    starting: FaceId,
    counts: FaceId,
    server: FaceId,
}

fn other_work(server: &ServerHandle) -> bool {
    server.current_work().is_some_and(|p| !p.indexing)
}

fn indexing(ed: &Editor, b: BufferId) -> Option<Activity> {
    let work = attach::server_for(ed, b)?.current_work().filter(|p| p.indexing)?;
    let text = match work.percentage {
        Some(percent) => format!("Indexing {percent}%"),
        None => "Indexing".to_owned(),
    };
    Some(Activity {
        text,
        failed: false,
        running: true,
        command: Some(MENU),
    })
}

fn starting(phase: ServerPhase) -> bool {
    matches!(
        phase,
        ServerPhase::Starting | ServerPhase::Initializing | ServerPhase::Restarting
    )
}

fn bar_counts(ed: &Editor, counts: Counts, faces: &Faces, number: FaceId) -> Vec<Span> {
    let mut out = Vec::with_capacity(5);
    let levels = [
        (counts.errors, Severity::Error),
        (counts.warnings, Severity::Warning),
    ];
    for (count, severity) in levels.into_iter().filter(|(count, _)| *count > 0) {
        if !out.is_empty() {
            out.push(Span::new("  ", &[number]));
        }
        if let Some(icon) = icon_text(ed, diagnostics_ui::icon(severity)) {
            out.push(Span::new(format!("{icon} "), &[faces.level(severity).word]));
        }
        out.push(Span::new(count.to_string(), &[number]));
    }
    out
}

fn render_server(s: &SegmentCx<'_>) -> Vec<Span> {
    let (ed, b) = (s.editor, s.buffer.id);
    let (Some(own), Some(faces)) = (ed.ext.get::<SegmentFaces>(), ed.ext.get::<Faces>()) else {
        return Vec::new();
    };
    let server = attach::server_for(ed, b);
    let phase = server.as_ref().map(ServerHandle::phase);
    // While it starts: `Some(None)` before the lookup knows the server's name, then `Some(Some(name))`.
    let starting_name = attach::lookup_for(ed, b)
        .map(attach::PendingLookup::name)
        .or_else(|| {
            server
                .as_ref()
                .filter(|_| phase.is_some_and(starting))
                .map(|s| Some(s.name()))
        });
    let face = match phase {
        _ if starting_name.is_some() => own.starting,
        Some(ServerPhase::Running) => own.server,
        Some(ServerPhase::Failed) => faces.error.word,
        Some(ServerPhase::Stopped) => return Vec::new(),
        Some(_) => own.starting,
        None if attach::awaiting_trust(ed, b) => own.starting,
        None if attach::missing_for(ed, b).is_some() => faces.level(Severity::Warning).word,
        None => return Vec::new(),
    };
    let Some(mark) = icon_text(ed, MARK).map(|mark| Span::new(mark, &[face])) else {
        return Vec::new();
    };
    match starting_name {
        // A fast lookup flashes no words, only the spinner.
        Some(None) => return Activity::running_spans(ed, mark, face).into(),
        Some(Some(name)) => {
            let mut spans = vec![mark, Span::new(" ", &[face])];
            let label = Span::new(format!("{name} starting"), &[face]);
            spans.extend(Activity::running_spans(ed, label, face));
            return spans;
        }
        None => {}
    }
    if phase != Some(ServerPhase::Running) {
        return vec![mark];
    }
    let mut spans = if server.as_ref().is_some_and(other_work) {
        Activity::running_spans(ed, mark, face).into()
    } else {
        vec![mark]
    };
    if crate::hover::lightbulb(ed, b)
        && let Some(bulb) = icon_text(ed, crate::hover::LIGHTBULB)
    {
        spans.push(Span::new(" ", &[face]));
        spans.push(Span::new(bulb, &[face]));
    }
    spans
}

fn about_server(s: &SegmentCx<'_>) -> Option<String> {
    if let Some(lookup) = attach::lookup_for(s.editor, s.buffer.id) {
        return Some(lookup.label());
    }
    let Some(server) = attach::server_for(s.editor, s.buffer.id) else {
        if attach::awaiting_trust(s.editor, s.buffer.id) {
            return Some("Waiting for project trust".to_owned());
        }
        return attach::missing_for(s.editor, s.buffer.id).map(|missing| {
            ned_core::keymap::describe::substitute_keys(s.editor, s.buffer.id, &missing.text()).into_owned()
        });
    };
    let status = server.status();
    let state = match status.error.filter(|_| status.phase == ServerPhase::Failed) {
        Some(LspError::NotRunning { reason, .. }) => format!("failed: {reason}"),
        Some(err) => format!("failed: {err}"),
        None => crate::servers::phase_word(status.phase).to_owned(),
    };
    let work = server
        .current_work()
        .map(|work| format!(", {}", work.label))
        .unwrap_or_default();
    Some(format!(
        "Language server {} in {}, {state}{work}; click for its actions",
        server.name(),
        abbreviate(server.root())
    ))
}

fn render_counts(s: &SegmentCx<'_>) -> Vec<Span> {
    let (ed, b) = (s.editor, s.buffer.id);
    let (Some(own), Some(faces)) = (ed.ext.get::<SegmentFaces>(), ed.ext.get::<Faces>()) else {
        return Vec::new();
    };
    if !diagnostics_ui::enabled(ed) {
        return Vec::new();
    }
    bar_counts(ed, ed.diagnostics.counts(b), faces, own.counts)
}

fn menu(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let name = match args.get(0) {
            None => return core.update(|cx| menu::open(cx, MENU))?,
            Some(ArgValue::Text(name) | ArgValue::Value(Value::Str(name))) => name,
            Some(_) => return Err(CmdError::user("No action")),
        };
        let command = core
            .read(|r| {
                let spec = menu::engine::spec(r.editor(), MENU)?;
                spec.groups
                    .iter()
                    .flat_map(|group| &group.suffixes)
                    .find_map(|s| match &s.action {
                        SuffixAction::Command(cmd) if s.desc == *name => Some(Arc::clone(cmd)),
                        _ => None,
                    })
            })?
            .ok_or_else(|| CmdError::user(format!("No such action: {name}")))?;
        let id = core
            .read(|r| r.editor().reg.commands.id(&command))?
            .ok_or_else(|| CmdError::user(format!("{command} is not defined")))?;
        run_nested(&core, &inv, id, inv.origin, None).await
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let ed = reg.editor();
    let faces = SegmentFaces {
        starting: ensure_face(ed, "modeline-inactive-lsp"),
        counts: ensure_face(ed, "modeline-diagnostics"),
        server: ensure_face(ed, "modeline-lsp"),
    };
    reg.extension(faces);
    define_buffer_activity(reg, "lsp.indexing", indexing);
    define_rust_segment(reg, SEGMENT, render_counts);
    define_rust_segment(reg, SERVER_SEGMENT, render_server);
    define_segment_about(reg, SERVER_SEGMENT, about_server);
    reg.command(CommandDef::anywhere(
        MENU,
        "Choose an action of the buffer's language server: retry an unsuccessful lookup, restart it, shut it \
         down, show its log, list the servers, code actions or rename; what a click on the bar's server mark \
         opens.",
        Handler::Async(menu),
    ))?;
    Ok(())
}
