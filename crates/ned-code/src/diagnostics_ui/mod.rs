// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Map pushed and pulled diagnostics from the text sent to the server to the current buffer.

pub mod annotate;
pub mod commands;
pub mod decorate;
pub mod echo;
pub mod list;

use std::sync::Arc;

use ned_base::{BufferId, CancelToken, FaceId, Prio, ServerId, SubId, Version};
use ned_core::diagnostics::map::{self, changed_kind};
use ned_core::diagnostics::{self, DiagSource, DiagTags, Diagnostic, LspReport, Severity};
use ned_core::event::bus::{Scope, SubOptions, subscribe_with};
use ned_core::event::kinds::EventKind;
use ned_core::face::ensure_face;
use ned_core::option::opt;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{CmdError, Cx, Editor, TaskScope, Value};
use ned_lsp::lsp_types::{self, NumberOrString, PublishDiagnosticsParams};
use ned_lsp::{PositionEncoding, ServerHandle, Uri};
use ned_text::Text;
use rustc_hash::FxHashMap;
use smallvec::SmallVec;

use crate::attach::{self, Report, Synced};
use crate::util::{Hook, event_buffer, subscription};

/// Larger sets go to the CPU pool for both placement and decoration.
pub(crate) const ON_CORE: usize = 256;

ned_core::declare_options! {
    /// Whether diagnostics also show as text beside their lines.
    pub INLINE: bool = "lsp.diagnostics_inline", default false, scopes GLOBAL, flags PERSIST;
    /// On the current line, show diagnostics after the code (`eol`), underneath it (`below`) or
    /// aligned to the right (`sideline`). Other lines show only warnings and errors, after the code.
    pub INLINE_POSITION: Arc<str> = "lsp.diagnostics_inline_position", default Arc::from("eol"),
        scopes GLOBAL, flags PERSIST, type positions();
}

fn positions() -> ned_core::option::OptType {
    ned_core::option::OptType::Enum(Arc::from([
        Arc::from("eol"),
        Arc::from("below"),
        Arc::from("sideline"),
    ]))
}

pub(crate) fn icon(severity: Severity) -> ned_core::decor::icon::Icon {
    use ned_core::decor::icon::{ERROR, INFO, WARNING};
    match severity {
        Severity::Error => ERROR,
        Severity::Warning => WARNING,
        Severity::Info => INFO,
        Severity::Hint => crate::hover::LIGHTBULB,
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct LevelFaces {
    pub(crate) underline: FaceId,
    pub(crate) fringe: FaceId,
    pub(crate) annotate: FaceId,
    /// The level's icon in the list and the mode line (bold).
    pub(crate) word: FaceId,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Faces {
    pub(crate) error: LevelFaces,
    pub(crate) warning: LevelFaces,
    pub(crate) info: LevelFaces,
    pub(crate) unnecessary: FaceId,
    pub(crate) deprecated: FaceId,
    pub(crate) shadow: FaceId,
    /// An annotation's leading blanks, drawn as the code's visible whitespace.
    pub(crate) padding: FaceId,
}

impl Faces {
    pub(crate) fn level(&self, severity: Severity) -> &LevelFaces {
        match severity {
            Severity::Error => &self.error,
            Severity::Warning => &self.warning,
            Severity::Info | Severity::Hint => &self.info,
        }
    }

    fn ensure_in(ed: &mut Editor) -> Faces {
        let mut level = |name: &str| LevelFaces {
            underline: ensure_face(ed, &format!("diagnostic-{name}")),
            fringe: ensure_face(ed, &format!("diagnostic-fringe-{name}")),
            annotate: ensure_face(ed, &format!("diagnostic-annotate-{name}")),
            word: ensure_face(ed, &format!("diagnostic-error-list-{name}")),
        };
        let (error, warning, info) = (level("error"), level("warning"), level("info"));
        Faces {
            error,
            warning,
            info,
            unnecessary: ensure_face(ed, "diagnostic-unnecessary"),
            deprecated: ensure_face(ed, "diagnostic-deprecated"),
            shadow: ensure_face(ed, "shadow"),
            padding: ensure_face(ed, "whitespace-space"),
        }
    }
}

pub(crate) fn faces(ed: &mut Editor) -> Faces {
    if let Some(faces) = ed.ext.get::<Faces>() {
        return *faces;
    }
    let faces = Faces::ensure_in(ed);
    ed.ext.insert(faces);
    faces
}

#[derive(Clone, Default)]
pub(crate) struct RawReport {
    /// The original version, even after the display ranges have been remapped.
    pub(crate) version: Version,
    pub(crate) ticket: u64,
    pub(crate) items: Arc<[lsp_types::Diagnostic]>,
}

pub(crate) type RawDiagnostics = [RawReport; 2];

#[derive(Default)]
pub(crate) struct Ui {
    unit: ned_base::UnitId,
    subs: FxHashMap<BufferId, SmallVec<[SubId; 2]>>,
    pulls: FxHashMap<BufferId, CancelToken>,
    /// The text last asked about on each connection.
    pulled: FxHashMap<BufferId, Synced>,
    /// A late conversion can only be superseded by the same kind of report.
    placing: FxHashMap<BufferId, [u64; 2]>,
    decorating: FxHashMap<BufferId, u64>,
    next_ticket: u64,
    /// Code actions need the server's original diagnostics, including `data`.
    raw: FxHashMap<BufferId, RawDiagnostics>,
}

impl Ui {
    fn finish_pull(&mut self, b: BufferId, cancel: &CancelToken) -> bool {
        if !self.pulls.get(&b).is_some_and(|c| c.same(cancel)) {
            return false;
        }
        self.pulls.remove(&b);
        !cancel.is_cancelled()
    }
}

pub(crate) fn ui(ed: &mut Editor) -> &mut Ui {
    ed.ext.get_or_default::<Ui>()
}

pub(crate) fn enabled(ed: &Editor) -> bool {
    opt(ed, diagnostics::ENABLE, BufferId::default(), Default::default())
}

pub(crate) fn severity_of(item: &lsp_types::Diagnostic) -> Severity {
    match item.severity {
        Some(lsp_types::DiagnosticSeverity::WARNING) => Severity::Warning,
        Some(lsp_types::DiagnosticSeverity::INFORMATION) => Severity::Info,
        Some(lsp_types::DiagnosticSeverity::HINT) => Severity::Hint,
        _ => Severity::Error,
    }
}

pub(crate) fn code_of(item: &lsp_types::Diagnostic) -> Option<Arc<str>> {
    item.code.as_ref().map(|code| match code {
        NumberOrString::Number(n) => Arc::from(n.to_string()),
        NumberOrString::String(s) => Arc::from(s.as_str()),
    })
}

pub(crate) fn raw_of(ed: &Editor, b: BufferId) -> Option<RawDiagnostics> {
    ed.ext.get::<Ui>()?.raw.get(&b).cloned()
}

pub(crate) fn forget_raw(ed: &mut Editor, b: BufferId) {
    let state = ui(ed);
    state.raw.remove(&b);
    state.placing.remove(&b);
    state.pulled.remove(&b);
    if let Some(pull) = state.pulls.remove(&b) {
        pull.cancel();
    }
}

/// Keep the original item index when sorting diagnostics for display.
pub(crate) fn convert(
    text: &Text,
    encoding: PositionEncoding,
    items: &[lsp_types::Diagnostic],
    server: &str,
    report: LspReport,
) -> Vec<Diagnostic> {
    let mut set: Vec<Diagnostic> = items
        .iter()
        .enumerate()
        .map(|(i, item)| {
            let severity = severity_of(item);
            let mut tags = DiagTags::empty();
            for tag in item.tags.iter().flatten() {
                if *tag == lsp_types::DiagnosticTag::UNNECESSARY {
                    tags |= DiagTags::UNNECESSARY;
                } else if *tag == lsp_types::DiagnosticTag::DEPRECATED {
                    tags |= DiagTags::DEPRECATED;
                }
            }
            Diagnostic {
                range: encoding.byte_range(text, item.range),
                severity,
                message: Arc::from(item.message.as_str()),
                source: Arc::from(item.source.as_deref().unwrap_or(server)),
                code: code_of(item),
                tags,
                item: u32::try_from(i).ok().map(|index| (report, index)),
            }
        })
        .collect();
    set.sort_by_key(|d| (d.range.start, d.range.end));
    set
}

/// Missing or newer versions use the last text sent. Discard reports for versions no longer kept.
pub(crate) fn published(cx: &mut Cx<'_>, server: &ServerHandle, params: PublishDiagnosticsParams) {
    let uri = Uri::from(&params.uri);
    let Some((b, snapshot)) = attach::pushed(cx.editor(), server, &uri, params.version) else {
        return;
    };
    place(cx, b, server, snapshot, LspReport::Push, params.diagnostics);
}

/// Servers can push compiler results and answer pulls with independent analysis.
fn place(
    cx: &mut Cx<'_>,
    b: BufferId,
    server: &ServerHandle,
    snapshot: Synced,
    report: LspReport,
    diagnostics: Vec<lsp_types::Diagnostic>,
) {
    let ed = cx.editor();
    let Some(encoding) = server.encoding() else {
        return;
    };
    if !attach::accept_report(ed, b, Report::Diagnostics(report), &snapshot) {
        return;
    }
    let version = snapshot.version;
    let id = attach::server_id(ed, server);
    let name: Arc<str> = Arc::from(server.name());
    let state = ui(ed);
    state.next_ticket += 1;
    let ticket = state.next_ticket;
    state.placing.entry(b).or_default()[report as usize] = ticket;
    let raw = RawReport {
        version,
        ticket,
        items: Arc::from(diagnostics),
    };
    if raw.items.len() <= ON_CORE {
        let set = convert(&snapshot.text, encoding, &raw.items, &name, report);
        store(cx, b, id, report, set, raw);
        return;
    }
    let cpu = cx.services().cpu.clone();
    cx.spawn(TaskScope::Detached, "lsp.diagnostics", move |core| {
        Box::pin(async move {
            let text = snapshot.text.clone();
            let sent = Arc::clone(&raw.items);
            let placed = cpu
                .run(Prio::Interactive, CancelToken::detached(), move |_| {
                    convert(&text, encoding, &sent, &name, report)
                })
                .await;
            let Ok(set) = placed else {
                return;
            };
            let _ = core.update(|cx| {
                if ui(cx.editor())
                    .placing
                    .get(&b)
                    .is_some_and(|t| t[report as usize] == ticket)
                    && attach::accept_report(cx.editor(), b, Report::Diagnostics(report), &snapshot)
                {
                    store(cx, b, id, report, set, raw);
                }
            });
        })
    });
}

/// Code actions use the stored diagnostics' indices to look up the matching raw items.
fn store(
    cx: &mut Cx<'_>,
    b: BufferId,
    id: ServerId,
    report: LspReport,
    set: Vec<Diagnostic>,
    raw: RawReport,
) {
    if map::publish(cx, b, DiagSource::Lsp(id, report), Some(raw.version), set) {
        let ed = cx.editor();
        // A restart kept the old ranges visible only until the new connection answered.
        if !ui(ed).raw.contains_key(&b) {
            let other = match report {
                LspReport::Push => LspReport::Pull,
                LspReport::Pull => LspReport::Push,
            };
            let stale = DiagSource::Lsp(id, other);
            if ed.diagnostics.sources(b).any(|s| *s == stale) {
                ed.diagnostics.replace(b, stale, None, Vec::new());
            }
        }
        ui(ed).raw.entry(b).or_default()[report as usize] = raw;
    }
}

pub(crate) fn pull(cx: &mut Cx<'_>, b: BufferId) -> bool {
    let ed = cx.editor();
    let Some(server) = attach::server_for(ed, b) else {
        return false;
    };
    let offered = server
        .capabilities()
        .is_some_and(|caps| caps.diagnostic_provider.is_some());
    if !offered {
        return false;
    }
    let Some(prepared) = attach::prepared_now(ed, b) else {
        return false;
    };
    let cancel = CancelToken::detached();
    let state = ui(ed);
    state.pulled.insert(b, prepared.synced.clone());
    if let Some(previous) = state.pulls.insert(b, cancel.clone()) {
        previous.cancel();
    }
    cx.spawn(TaskScope::Detached, "lsp.pull_diagnostics", move |core| {
        Box::pin(async move {
            let current = core.read(|r| attach::synced(r.editor(), b) == Some(&prepared.synced));
            if cancel.is_cancelled() || !current.unwrap_or(false) {
                let _ = core.update(|cx| ui(cx.editor()).finish_pull(b, &cancel));
                return;
            }
            let params = lsp_types::DocumentDiagnosticParams {
                text_document: prepared.document(),
                identifier: None,
                previous_result_id: None,
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            };
            let answer = prepared
                .server
                .request_on::<lsp_types::request::DocumentDiagnosticRequest>(
                    prepared.synced.connection,
                    params,
                    &cancel,
                )
                .await;
            let _ = core.update(|cx| {
                if ui(cx.editor()).finish_pull(b, &cancel)
                    && let Ok(lsp_types::DocumentDiagnosticReportResult::Report(
                        lsp_types::DocumentDiagnosticReport::Full(report),
                    )) = answer
                {
                    place(
                        cx,
                        b,
                        &prepared.server,
                        prepared.synced,
                        LspReport::Pull,
                        report.full_document_diagnostic_report.items,
                    );
                }
            });
        })
    });
    true
}

pub(crate) fn pull_changed(cx: &mut Cx<'_>, b: BufferId) {
    let ed = cx.editor();
    let pulled = ed.ext.get::<Ui>().and_then(|state| state.pulled.get(&b));
    if pulled != attach::synced(ed, b) {
        pull(cx, b);
    }
}

pub(crate) fn refresh(cx: &mut Cx<'_>, b: BufferId) {
    decorate::redecorate(cx, b);
    let ed = cx.editor();
    annotate::reannotate(ed, b);
    let shown = enabled(ed) && !ed.diagnostics.snapshot().of(b).is_empty();
    watch(ed, b, shown);
    list::follow(cx);
    echo::arm(cx);
}

/// Only buffers showing diagnostics need scroll and point subscriptions.
fn watch(ed: &mut Editor, b: BufferId, on: bool) {
    let state = ui(ed);
    if on == state.subs.contains_key(&b) {
        return;
    }
    if !on {
        let subs = state.subs.remove(&b).unwrap_or_default();
        for sub in subs {
            ed.reg.subscriptions.remove(sub);
        }
        return;
    }
    let unit = state.unit;
    let hooks: [(EventKind, Hook); 2] = [
        (EventKind::ViewVisibleRange, on_scrolled),
        (EventKind::ViewSelectionChanged, on_moved),
    ];
    let subs: SmallVec<[SubId; 2]> = hooks
        .into_iter()
        .map(|(kind, callback)| ed.subscribe(subscription(unit, Scope::Buffer(b), kind, callback)))
        .collect();
    ui(ed).subs.insert(b, subs);
}

fn on_changed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(b) = event_buffer(args) {
        refresh(cx, b);
    }
    Ok(Value::Nil)
}

fn on_scrolled(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(b) = event_buffer(args) {
        annotate::reannotate(cx.editor(), b);
    }
    Ok(Value::Nil)
}

fn on_moved(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(b) = event_buffer(args) {
        annotate::point_moved(cx.editor(), b);
        echo::arm(cx);
    }
    Ok(Value::Nil)
}

fn on_focus(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    let ed = cx.editor();
    if let Some(view) = ed.focused_frame().and_then(|f| ed.focused_view(f))
        && let Some(b) = ed.views.get(view).map(|v| v.buffer)
        && ui(ed).subs.contains_key(&b)
        && opt(ed, INLINE, b, view)
    {
        ed.flush(b);
        annotate::point_moved(ed, b);
    }
    Ok(Value::Nil)
}

fn on_killed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(b) = event_buffer(args) {
        let ed = cx.editor();
        watch(ed, b, false);
        forget_raw(ed, b);
        annotate::forget(ed, b);
        ui(ed).decorating.remove(&b);
        list::follow(cx);
    }
    Ok(Value::Nil)
}

fn on_toggled(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    let buffers: Vec<BufferId> = cx.editor().diagnostics.buffers().collect();
    for b in buffers {
        refresh(cx, b);
    }
    Ok(Value::Nil)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    let faces = Faces::ensure_in(reg.editor());
    reg.extension(diagnostics::Underlines([
        faces.error.underline,
        faces.warning.underline,
        faces.info.underline,
    ]));
    reg.extension(faces);
    let unit = reg.unit();
    reg.extension(Ui {
        unit,
        ..Ui::default()
    });
    let global = |kind, callback: Hook| subscription(unit, Scope::Global, kind, callback);
    reg.on(global(changed_kind(), on_changed));
    reg.on(global(EventKind::FocusChanged, on_focus));
    reg.on(global(EventKind::BufferKilled, on_killed));
    for option in [
        "lsp.diagnostics",
        "lsp.diagnostics_inline",
        "lsp.diagnostics_inline_position",
    ] {
        subscribe_with(
            reg,
            global(EventKind::AnyOptionChanged, on_toggled),
            SubOptions {
                about: Some(Arc::from(option)),
                ..SubOptions::default()
            },
        );
    }
    list::install(reg)?;
    commands::install(reg)
}
