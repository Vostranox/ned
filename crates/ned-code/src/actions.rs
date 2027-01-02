// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Request LSP code actions at point or over the region. Preserve the server's diagnostic
//! fields, including `data`, while updating their ranges. Apply edits before running commands.

use std::cell::RefCell;
use std::cmp::Reverse;
use std::io::Write;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BatchLimits, BufferId, CancelToken, Deferred, Pos, Prio, Version, defer_drop};
use ned_complete::session::{self, Choice, SessionSpec, SortOrder};
use ned_complete::source::inproc::InProcSource;
use ned_complete::source::{Candidate, CandidateBatch, Category};
use ned_core::command::args::{Args, cancellable};
use ned_core::diagnostics::{Diagnostic, Severity, map};
use ned_core::prompt::Asker;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::select::ops::active_region;
use ned_core::{AsyncCx, CmdError, CmdResult, CommandDef, Editor, Handler, Invocation};
use ned_lsp::lsp_types::{
    self, CodeAction, CodeActionKind, CodeActionOrCommand, NumberOrString, request as req,
};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::attach::{self, Prepared, lsp_error};
use crate::diagnostics_ui::{RawDiagnostics, raw_of};
use crate::{definitions, rename};

const MAX_CONTEXT: usize = 100;

fn protocol_diagnostic(
    range: lsp_types::Range,
    d: &Diagnostic,
    original: Option<&lsp_types::Diagnostic>,
) -> lsp_types::Diagnostic {
    if let Some(sent) = original {
        return lsp_types::Diagnostic {
            range,
            ..sent.clone()
        };
    }
    lsp_types::Diagnostic {
        range,
        severity: Some(match d.severity {
            Severity::Error => lsp_types::DiagnosticSeverity::ERROR,
            Severity::Warning => lsp_types::DiagnosticSeverity::WARNING,
            Severity::Info => lsp_types::DiagnosticSeverity::INFORMATION,
            Severity::Hint => lsp_types::DiagnosticSeverity::HINT,
        }),
        code: d.code.as_deref().map(|c| NumberOrString::String(c.to_owned())),
        source: Some(d.source.to_string()),
        message: d.message.to_string(),
        ..lsp_types::Diagnostic::default()
    }
}

/// A point on either edge of a diagnostic counts as inside.
fn meet(a: &Range<Pos>, b: &Range<Pos>) -> bool {
    a.start <= b.end && b.start <= a.end
}

/// Equal display rows can carry different fixes. Use the newest text for each
/// finding and keep distinct payloads from reports about that same text.
fn action_diagnostics(
    doc: &Prepared,
    range: &Range<Pos>,
    sets: &[Arc<[Diagnostic]>],
    raw: &RawDiagnostics,
) -> Vec<lsp_types::Diagnostic> {
    let mut hits: Vec<_> = sets
        .iter()
        .flat_map(|set| set.iter())
        .filter(|d| meet(&d.range, range))
        .collect();
    hits.sort_by_key(|d| {
        let order = d.item.map(|(report, _)| {
            let r = &raw[report as usize];
            (r.version, r.ticket)
        });
        (d.range.start, d.range.end, Reverse(order))
    });
    let mut newest = FxHashMap::default();
    let mut sent = Vec::new();
    bounded_diagnostics(hits.into_iter().filter_map(|d| {
        let original = if let Some((report, index)) = d.item {
            let report = &raw[report as usize];
            if *newest.entry(d.content()).or_insert(report.version) != report.version {
                return None;
            }
            report.items.get(index as usize)
        } else {
            None
        };
        if let Some(item) = original {
            if sent.contains(&item) {
                return None;
            }
            sent.push(item);
        }
        Some(protocol_diagnostic(doc.range(d.range.clone()), d, original))
    }))
}

/// Budget the encoded array, including brackets and separators. Stop at the first overflow
/// to avoid repeatedly cloning large diagnostics.
const MAX_DIAGNOSTIC_BYTES: usize = 256 * 1024;

fn bounded_diagnostics(items: impl Iterator<Item = lsp_types::Diagnostic>) -> Vec<lsp_types::Diagnostic> {
    let mut diagnostics = Vec::new();
    let mut scratch = vec![0; MAX_DIAGNOSTIC_BYTES - 2];
    let mut remaining = scratch.as_mut_slice();
    for diagnostic in items.take(MAX_CONTEXT) {
        // Writing into a slice stops serialization as soon as the budget runs out.
        if !diagnostics.is_empty() && remaining.write_all(b",").is_err() {
            break;
        }
        if serde_json::to_writer(&mut remaining, &diagnostic).is_err() {
            break;
        }
        diagnostics.push(diagnostic);
    }
    diagnostics
}

async fn request_actions(
    core: &AsyncCx,
    prepared: &Prepared,
    range: Range<Pos>,
    only: Option<CodeActionKind>,
    cancel: &CancelToken,
) -> Result<(Vec<CodeActionOrCommand>, rename::Asked), CmdError> {
    // Send changes before computing positions. Hold later edits until the request is queued.
    let (raw, sets) = core.update(|cx| {
        attach::flush_documents(cx, &prepared.server);
        let ed = cx.editor();
        (
            raw_of(ed, prepared.buffer).unwrap_or_default(),
            map::unmerged(ed, prepared.buffer),
        )
    })?;
    let doc = prepared.clone();
    let params = core
        .services()
        .cpu
        .run(Prio::Interactive, cancel.clone(), move |_| {
            let params = lsp_types::CodeActionParams {
                text_document: doc.document(),
                range: doc.range(range.clone()),
                context: lsp_types::CodeActionContext {
                    diagnostics: action_diagnostics(&doc, &range, &sets, &raw),
                    only: only.map(|kind| vec![kind]),
                    trigger_kind: Some(lsp_types::CodeActionTriggerKind::INVOKED),
                },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            };
            ned_lsp::RawJson::encode(&params).map_err(|err| CmdError::user(err.to_string()))
        })
        .await??;
    let asked = core.read(|r| {
        let ed = r.editor();
        (prepared.same_document(ed) && attach::synced(ed, prepared.buffer) == Some(&prepared.synced))
            .then(|| rename::Asked::sent(ed, prepared.server.id()))
    })?;
    let asked = asked.ok_or(CmdError::Cancelled)?;
    let answer = prepared
        .server
        .request_encoded_on::<req::CodeActionRequest>(prepared.synced.connection, params, cancel)
        .await
        .map_err(|err| lsp_error(&err))?;
    Ok((answer.unwrap_or_default(), asked))
}

fn title(action: &CodeActionOrCommand) -> &str {
    match action {
        CodeActionOrCommand::Command(command) => &command.title,
        CodeActionOrCommand::CodeAction(action) => &action.title,
    }
}

fn kind(action: &CodeActionOrCommand) -> Option<&str> {
    match action {
        CodeActionOrCommand::Command(_) => None,
        CodeActionOrCommand::CodeAction(action) => action
            .kind
            .as_ref()
            .map(CodeActionKind::as_str)
            .filter(|s| !s.is_empty()),
    }
}

fn matches_kind(wanted: &CodeActionKind, got: &str) -> bool {
    let wanted = wanted.as_str();
    got == wanted
        || got
            .strip_prefix(wanted)
            .is_some_and(|suffix| suffix.starts_with('.'))
}

fn disabled(action: &CodeActionOrCommand) -> bool {
    matches!(action, CodeActionOrCommand::CodeAction(a) if a.disabled.is_some())
}

fn ordered(mut actions: Vec<CodeActionOrCommand>, only: Option<CodeActionKind>) -> Vec<CodeActionOrCommand> {
    let organize = only == Some(CodeActionKind::SOURCE_ORGANIZE_IMPORTS);
    if let Some(wanted) = only {
        actions.retain(|action| kind(action).is_none_or(|got| matches_kind(&wanted, got)));
    }
    let preferred = |a: &CodeActionOrCommand| {
        matches!(
            a,
            CodeActionOrCommand::CodeAction(CodeAction {
                is_preferred: Some(true),
                ..
            })
        )
    };
    actions.sort_by_key(|a| (organize && disabled(a), !preferred(a)));
    // A single usable organizer takes the same path as if it were offered alone.
    // Keep the picker for unknown kinds and when only explanations are available.
    if organize
        && let [first, second, ..] = actions.as_slice()
        && kind(first).is_some()
        && !disabled(first)
        && disabled(second)
    {
        actions.truncate(1);
    }
    actions
}

/// Bound the title copied into the prompt and the matcher. Preserve the
/// server's original title in the resolve parameters.
fn label(i: usize, text: &str) -> Arc<str> {
    if text.len() <= 1024 {
        Arc::from(text)
    } else {
        let prefix: String = text.chars().take(256).collect();
        Arc::from(format!("{prefix}… ({})", i + 1))
    }
}

pub(crate) struct Label {
    pub(crate) text: Arc<str>,
    pub(crate) annotation: Option<Arc<str>>,
}

pub(crate) type Titles = Arc<Deferred<Vec<Label>>>;

/// The picker can outlive the command, so retain only labels and stream them in batches.
pub(crate) fn choices(titles: Titles) -> Rc<InProcSource> {
    Rc::new(InProcSource::choices(
        "choices",
        Category::Text,
        titles.len(),
        Arc::new(move |req, sink| {
            let mut indices = 0usize..;
            for chunk in titles.chunks(BatchLimits::ITEMS.max_weight) {
                if req.cancel.is_cancelled() {
                    break;
                }
                let candidates = chunk
                    .iter()
                    .zip(&mut indices)
                    .map(|(label, i)| Candidate {
                        annotation: label.annotation.clone(),
                        ..Candidate::new(Arc::clone(&label.text)).with_key(i.to_string())
                    })
                    .collect();
                if sink.push_blocking(CandidateBatch(candidates)).is_err() {
                    break;
                }
            }
        }),
    ))
}

async fn pick(
    core: &AsyncCx,
    inv: &Invocation,
    default_title: &str,
    titles: Titles,
) -> Result<Arc<str>, CmdError> {
    let prompt = format!("Pick an action (default {}): ", label(0, default_title));
    let default = Arc::clone(&titles[0].text);
    let spec = SessionSpec {
        sort: SortOrder::Store,
        require_match: true,
        default: Some(Arc::clone(&default)),
        ..SessionSpec::new(prompt, choices(titles))
    };
    Ok(match session::pick(core, Asker::of(inv), spec).await? {
        Choice::Candidate(c) => c.text,
        Choice::Input(text) if text.is_empty() => default,
        Choice::Input(text) => text,
    })
}

/// Encode arbitrary server JSON off the core. Run `then` in the same turn that queues the
/// request so the document snapshot matches what the server sees.
async fn send<R: req::Request, T>(
    core: &AsyncCx,
    prepared: &Prepared,
    ended: &CancelToken,
    params: R::Params,
    cancel: &CancelToken,
    then: impl FnOnce(&mut ned_core::Cx<'_>) -> Result<T, CmdError>,
) -> Result<(R::Result, T), CmdError>
where
    R::Params: Send + 'static,
{
    let encoded = core
        .services()
        .cpu
        .run(Prio::Interactive, cancel.clone(), move |_| {
            ned_lsp::RawJson::encode(&params).map_err(|err| CmdError::user(err.to_string()))
        })
        .await??;
    let read = core.update(|cx| {
        current(prepared, ended)?;
        then(cx)
    })??;
    let answer = prepared
        .server
        .request_encoded_on::<R>(prepared.synced.connection, encoded, cancel)
        .await
        .map_err(|err| lsp_error(&err))?;
    current(prepared, ended)?;
    Ok((answer, read))
}

/// Action data and commands belong only to the connection that offered them.
fn current(prepared: &Prepared, ended: &CancelToken) -> CmdResult {
    if ended.is_cancelled() {
        return Err(ended_error(prepared));
    }
    Ok(())
}

/// A server can keep running after a document closes and reopens at the same URI.
/// Allow typing in the original document while the picker is open.
fn check_document(ed: &Editor, prepared: &Prepared) -> CmdResult {
    if !prepared.same_document(ed) {
        return Err(CmdError::user("The document changed. Ask for code actions again"));
    }
    Ok(())
}

/// An action can rename its own file (or its parent directory). Only the
/// buffer that actually followed that rename may continue under a new URI.
pub(crate) struct ActionDocument {
    original: Prepared,
    moved_to: RefCell<Option<PathBuf>>,
}

impl ActionDocument {
    pub(crate) fn check(&self, ed: &Editor) -> CmdResult {
        if let Some(path) = self.moved_to.borrow().as_ref() {
            let file = ed.buffers.get(self.original.buffer).and_then(|b| b.file.as_ref());
            if file.is_some_and(|file| file.path == *path) {
                return Ok(());
            }
        }
        check_document(ed, &self.original)
    }

    pub(crate) fn moving(&self, ed: &Editor, buffer: BufferId, to: &Path) {
        if buffer == self.original.buffer && self.check(ed).is_ok() {
            self.moved_to.replace(Some(to.to_owned()));
        }
    }
}

fn ended_error(prepared: &Prepared) -> CmdError {
    CmdError::user(format!(
        "{} restarted or stopped; ask for code actions again",
        prepared.server.name()
    ))
}

fn enabled(action: &CodeAction) -> CmdResult {
    if let Some(disabled) = &action.disabled {
        return Err(CmdError::user(format!("{}: {}", action.title, disabled.reason)));
    }
    Ok(())
}

fn row(action: &CodeActionOrCommand, duplicate: bool, index: usize) -> Label {
    let detail = match action {
        CodeActionOrCommand::Command(command) => Some(command.command.as_str()),
        CodeActionOrCommand::CodeAction(_) => kind(action),
    };
    let name = label(index, title(action));
    let text = if let CodeActionOrCommand::CodeAction(action) = action
        && let Some(disabled) = &action.disabled
    {
        Arc::from(format!("{name} (disabled: {})", label(index, &disabled.reason)))
    } else if duplicate {
        match detail {
            Some(kind) => Arc::from(format!("{name} ({} #{})", label(index, kind), index + 1)),
            None => Arc::from(format!("{name} ({})", index + 1)),
        }
    } else {
        return Label {
            text: name,
            annotation: detail.map(|s| label(index, s)),
        };
    };
    Label {
        text,
        annotation: None,
    }
}

fn labels(actions: &[CodeActionOrCommand]) -> Vec<Label> {
    let mut counts = FxHashMap::default();
    for action in actions {
        *counts.entry(title(action)).or_insert(0) += 1;
    }
    let mut generated = FxHashSet::default();
    actions
        .iter()
        .enumerate()
        .map(|(i, action)| {
            let mut choice = row(action, counts[title(action)] > 1, i);
            // A literal server title takes precedence over any label we generate.
            if &*choice.text != title(action) {
                if counts.contains_key(&*choice.text) {
                    choice = row(action, false, i);
                }
                while counts.contains_key(&*choice.text) || !generated.insert(choice.text.clone()) {
                    choice.text = format!("{} [{}]", choice.text, i + 1).into();
                }
            }
            choice
        })
        .collect()
}

struct Offered {
    action: CodeActionOrCommand,
    edit: Option<Result<rename::Steps, CmdError>>,
}

impl Offered {
    fn new(mut action: CodeActionOrCommand, paths: &mut rename::Paths) -> Self {
        let edit = match &mut action {
            CodeActionOrCommand::CodeAction(action) => action.edit.take(),
            CodeActionOrCommand::Command(_) => None,
        };
        let edit = edit.map(|edit| rename::Steps::of(edit, paths));
        Self { action, edit }
    }
}

/// An offered edit refers to `world`, a resolved edit to the documents at resolve time.
/// Even on cancellation the action can still own the server's entire data tree.
async fn apply(
    core: &AsyncCx,
    inv: &Invocation,
    prepared: &Prepared,
    offered: Offered,
    world: rename::World,
    ended: &CancelToken,
    only: Option<&CodeActionKind>,
) -> CmdResult {
    let mut action = Deferred::new(match offered.action {
        CodeActionOrCommand::Command(command) => CodeAction {
            command: Some(command),
            ..Default::default()
        },
        CodeActionOrCommand::CodeAction(action) => action,
    });
    enabled(&action)?;
    current(prepared, ended)?;
    let steps = offered.edit.transpose();
    let steps = steps.map_err(|err| rename::unchanged(None, err))?;
    let mut edit = steps.map(|steps| rename::Edit::Earlier(steps, world));
    if edit.is_none() && action.command.is_none() {
        let offered_kind = action.kind.clone();
        let (resolved, sent) = send::<req::CodeActionResolveRequest, _>(
            core,
            prepared,
            ended,
            action.into_inner(),
            &inv.cancel,
            |cx| {
                check_document(cx.editor(), prepared)?;
                Ok(rename::Asked::now(cx, &prepared.server))
            },
        )
        .await?;
        action = Deferred::new(resolved);
        if let Some(got) = action.kind.as_ref().filter(|k| !k.as_str().is_empty()) {
            if only.is_some_and(|wanted| !matches_kind(wanted, got.as_str())) {
                return Err(CmdError::user("No code actions here"));
            }
        } else {
            action.kind = offered_kind;
        }
        enabled(&action)?;
        edit = action
            .edit
            .take()
            .map(|edit| rename::Edit::Now(Box::new(edit), sent));
    }
    let document = Rc::new(ActionDocument {
        original: prepared.clone(),
        moved_to: RefCell::default(),
    });
    if let Some(edit) = edit {
        core.read(|r| document.check(r.editor()))??;
        let request = rename::Request {
            server: prepared.server.id(),
            action: Some(Rc::clone(&document)),
            edit,
            encoding: prepared.encoding,
            asker: Some(Asker::of(inv)),
            stops: vec![inv.cancel.clone(), ended.clone()],
        };
        rename::apply(core, request).await?;
    }
    if let Some(command) = action.command.take() {
        let params = lsp_types::ExecuteCommandParams {
            command: command.command,
            arguments: command.arguments.unwrap_or_default(),
            work_done_progress_params: Default::default(),
        };
        let (answer, _command) =
            send::<req::ExecuteCommand, _>(core, prepared, ended, params, &inv.cancel, |cx| {
                document.check(cx.editor())?;
                attach::flush_documents(cx, &prepared.server);
                Ok(rename::executing(cx, inv, ended))
            })
            .await?;
        defer_drop(answer);
    }
    Ok(())
}

pub(crate) fn offered(caps: &lsp_types::ServerCapabilities) -> bool {
    matches!(
        &caps.code_action_provider,
        Some(
            lsp_types::CodeActionProviderCapability::Simple(true)
                | lsp_types::CodeActionProviderCapability::Options(_)
        )
    )
}

fn target(core: &AsyncCx, inv: &Invocation) -> Result<(Range<Pos>, Version), CmdError> {
    core.update(|cx| {
        let ed = cx.editor();
        ed.flush(inv.buffer);
        let view = ed.views.get(inv.view).filter(|view| view.buffer == inv.buffer)?;
        let at = view.sels.primary().head;
        let range = active_region(&view.sels, view.sels.primary()).unwrap_or(at..at);
        Some((range, ed.buffers.get(inv.buffer)?.version()))
    })?
    .ok_or_else(|| CmdError::user("No window"))
}

async fn code_actions(core: &AsyncCx, inv: &Invocation, only: Option<CodeActionKind>) -> CmdResult {
    core.update(ned_core::edit::commit::commit_current)?;
    let origin = definitions::origin(core, inv)?;
    let start = target(core, inv)?;
    let prepared = attach::prepare(core, inv.buffer, &inv.cancel).await?;
    // Point or the text may have changed while the server started.
    if target(core, inv)? != start || start.1 != prepared.synced.version {
        return Err(CmdError::Cancelled);
    }
    let (range, _) = start;
    let offered = prepared.server.capabilities().is_some_and(|caps| offered(&caps));
    if !offered {
        return Err(CmdError::user(format!(
            "{} offers no code actions",
            prepared.server.name()
        )));
    }
    let pool = &core.services().cpu;
    // Take the cancellation token while the document is still open on this connection.
    let ended = prepared.server.connection_ended();
    if !prepared.synced.is_open(&prepared.server) {
        return Err(ended_error(&prepared));
    }
    let ((actions, titles), world) = {
        let activity = attach::waiting(core, &prepared.server, "code actions")?;
        let (actions, asked) = request_actions(core, &prepared, range, only.clone(), &inv.cancel).await?;
        drop(activity);
        let server = prepared.server.id();
        let filter = only.clone();
        let listed = rename::World::capture(core, server, asked, &inv.cancel, move || {
            let actions = ordered(actions, filter);
            let titles = labels(&actions);
            let mut paths = rename::Paths::default();
            let offered = actions.into_iter().map(|action| Offered::new(action, &mut paths));
            let offered = Deferred::new(offered.collect::<Vec<_>>());
            Ok(((offered, Arc::new(Deferred::new(titles))), paths))
        });
        cancellable(&inv.cancel, listed).await??
    };
    core.read(|r| check_document(r.editor(), &prepared))??;
    let picked = match titles.as_slice() {
        [] => return Err(CmdError::user("No code actions here")),
        [one] if only.is_some() && kind(&actions[0].action).is_some() => Arc::clone(&one.text),
        _ => {
            definitions::check_origin(core, inv, origin)?;
            pick(core, inv, title(&actions[0].action), Arc::clone(&titles)).await?
        }
    };
    let _activity = attach::waiting(core, &prepared.server, "code action")?;
    let action = pool
        .run(Prio::Interactive, inv.cancel.clone(), move |_| {
            let mut actions = actions.into_inner();
            // The chosen row keeps its label even if two actions read alike.
            // An answer typed into the prompt has only its text.
            let i = titles
                .iter()
                .position(|t| Arc::ptr_eq(&t.text, &picked))
                .or_else(|| titles.iter().position(|t| t.text == picked))
                .ok_or_else(|| CmdError::user(format!("No code action `{picked}'")))?;
            Ok::<_, CmdError>(Deferred::new(actions.swap_remove(i)))
        })
        .await??;
    apply(
        core,
        inv,
        &prepared,
        action.into_inner(),
        world,
        &ended,
        only.as_ref(),
    )
    .await
}

macro_rules! action_command {
    ($name:ident, $kind:expr) => {
        fn $name(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
            Box::pin(async move { code_actions(&core, &inv, $kind).await })
        }
    };
}

action_command!(all, None);
action_command!(quickfix, Some(CodeActionKind::QUICKFIX));
action_command!(organize_imports, Some(CodeActionKind::SOURCE_ORGANIZE_IMPORTS));
action_command!(extract, Some(CodeActionKind::REFACTOR_EXTRACT));
action_command!(inline, Some(CodeActionKind::REFACTOR_INLINE));
action_command!(rewrite, Some(CodeActionKind::REFACTOR_REWRITE));

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    type Run = fn(AsyncCx, Invocation, Args) -> LocalBoxFuture<'static, CmdResult>;
    let commands: [(&str, &str, Run); 6] = [
        (
            "lsp.code_actions",
            "Apply a code action the language server offers at the region or point.",
            all,
        ),
        (
            "lsp.code_action_quickfix",
            "Apply a quick fix the language server offers at the region or point.",
            quickfix,
        ),
        (
            "lsp.code_action_organize_imports",
            "Organize the imports of this buffer through its language server.",
            organize_imports,
        ),
        (
            "lsp.code_action_extract",
            "Apply an extract refactoring the language server offers at the region or point.",
            extract,
        ),
        (
            "lsp.code_action_inline",
            "Apply an inline refactoring the language server offers at the region or point.",
            inline,
        ),
        (
            "lsp.code_action_rewrite",
            "Apply a rewrite the language server offers at the region or point.",
            rewrite,
        ),
    ];
    for (name, doc, run) in commands {
        reg.command(CommandDef::anywhere(name, doc, Handler::Async(run)))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_literal_title_wins_over_a_numbered_duplicate() {
        let actions = ["Fix", "Fix", "Fix (quickfix #1)"].map(|title| {
            CodeActionOrCommand::CodeAction(CodeAction {
                title: title.into(),
                kind: Some(CodeActionKind::QUICKFIX),
                ..Default::default()
            })
        });
        let rows = labels(&actions);
        assert_eq!(&*rows[2].text, "Fix (quickfix #1)");
        assert_eq!(rows.iter().map(|r| &r.text).collect::<FxHashSet<_>>().len(), 3);
    }

    #[test]
    fn organize_imports_defaults_to_an_enabled_action_even_over_a_preferred_one() {
        use serde_json::json;
        let list = |second: serde_json::Value| {
            let rows = json!([{"title":"Sort","kind":"source.organizeImports",
                "isPreferred":true,"disabled":{"reason":"Generated"}}, second]);
            ordered(
                serde_json::from_value(rows).unwrap(),
                Some(CodeActionKind::SOURCE_ORGANIZE_IMPORTS),
            )
        };
        let direct = list(json!({"title":"Group","kind":"source.organizeImports"}));
        assert_eq!(direct.iter().map(title).collect::<Vec<_>>(), ["Group"]);
        let choices = list(json!({"title":"Unknown"}));
        assert_eq!(choices.iter().map(title).collect::<Vec<_>>(), ["Unknown", "Sort"]);
    }

    #[test]
    fn action_context_limits_bytes_even_for_one_diagnostic() {
        let item = |n| lsp_types::Diagnostic {
            data: Some(serde_json::json!({"fix": "\n".repeat(n)})),
            ..Default::default()
        };
        assert!(bounded_diagnostics(std::iter::once(item(MAX_DIAGNOSTIC_BYTES))).is_empty());
        let kept = bounded_diagnostics((0..20).map(|_| item(50_000)));
        assert_eq!(kept.len(), 2);
        assert!(serde_json::to_vec(&kept).unwrap().len() <= MAX_DIAGNOSTIC_BYTES);
    }
}
