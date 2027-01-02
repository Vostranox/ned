// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Rename, code actions and `workspace/applyEdit` share one queue. Plan the whole edit before
//! changing anything. Confirm file operations and edits outside visited buffers.
//! Shift the server's ranges as the user types. Typing inside a replacement range blocks the edit.

mod commit;
mod plan;
mod world;

use std::cell::RefCell;
use std::ops::Range;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::time::SystemTime;

use futures_util::future::{self, Either, LocalBoxFuture, try_join};
use ned_base::{BufferId, CancelToken, Deferred, Pos, Prio};
use ned_complete::session::{self, SessionSpec, SortOrder};
use ned_core::command::args::{ArgSpec, ArgValue, Args, Initial};
use ned_core::files::{FileBinding, sync};
use ned_core::prompt::{self, Asker, choice};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::waits::EntryGuard;
use ned_core::syntax::languages::language_def;
use ned_core::{AsyncCx, CmdError, CmdResult, CommandDef, Cx, Editor, Handler, Invocation};
use ned_lang::LanguageDef;
use ned_lang::syntax::lang::LangSyntax;
use ned_lang::syntax::{CharCursor, SyntaxDef};
use ned_lsp::lsp_types::{
    self, ApplyWorkspaceEditParams, ApplyWorkspaceEditResponse, WorkspaceEdit, request as req,
};
use ned_lsp::{PositionEncoding, ServerHandle};
use ned_text::Text;
use rustc_hash::FxHashMap;
use tokio::sync::{Mutex, OwnedMutexGuard};

use self::commit::{Edited, Failure, Run, Spellings};
use self::plan::{Kind, Operation, Planned, Step, StepError};
pub(crate) use self::world::{Paths, World};
use crate::actions::{ActionDocument, Label, Titles, choices};
use crate::attach::{self, Synced, lsp_error};
use crate::util::provider_enabled;

struct Confirmation {
    question: Arc<str>,
    details: Option<Titles>,
}

fn summary(steps: &[Planned]) -> Confirmation {
    const MAX_QUESTION_BYTES: usize = 512;
    const SUFFIX: &str = ". Proceed? ";
    let mut lines = Vec::with_capacity(steps.len());
    let mut question = String::from("The server wants to: ");
    let mut fits = true;
    let mut deletes = 0;
    for Planned { step, skipped } in steps {
        let mut line = match step {
            // Its directory is made instead.
            Step::Placeholder { .. } => continue,
            Step::Edit { path, edits, .. } => {
                let n = edits.len();
                format!(
                    "edit {} ({n} change{})",
                    path.display(),
                    if n == 1 { "" } else { "s" }
                )
            }
            Step::Create { path, .. } => format!("create {}", path.display()),
            Step::Directory { .. } => format!("create the directory {}", step.path().display()),
            Step::Rename { from, to, .. } => format!("rename {} to {}", from.display(), to.display()),
            Step::Delete { path, .. } => format!("delete {}", path.display()),
        };
        deletes += usize::from(matches!(step, Step::Delete { .. }) && !skipped);
        line.push_str(match step {
            Step::Delete { .. } if *skipped => " (skipped: missing)",
            _ if *skipped => " (skipped: it exists)",
            _ => "",
        });
        let separator = if lines.is_empty() { "" } else { ", " };
        fits &= question.len() + separator.len() + line.len() + SUFFIX.len() <= MAX_QUESTION_BYTES;
        if fits {
            question.push_str(separator);
            question.push_str(&line);
        }
        lines.push(Label {
            text: line.into(),
            annotation: None,
        });
    }
    let details = if fits {
        question.push_str(SUFFIX);
        None
    } else {
        let n = lines.len();
        let noun = if n == 1 { "operation" } else { "operations" };
        question = format!("Apply {n} {noun} from the server ({deletes} deletes)? ");
        Some(Arc::new(Deferred::new(lines)))
    };
    Confirmation {
        question: question.into(),
        details,
    }
}

/// Renames, chosen actions and their server callbacks keep the command's own reader.
async fn confirm(core: &AsyncCx, asker: Option<&Asker>, confirmation: Confirmation) -> CmdResult {
    let asker = asker.ok_or_else(|| CmdError::user("No frame to confirm the server's edit in"))?;
    let Confirmation { question, details } = confirmation;
    let Some(details) = details else {
        let yes = if asker.inv.is_some() {
            let spec = ArgSpec::YesNo { prompt: question };
            prompt::ask(core, asker.clone(), &spec, None).await? == ArgValue::Bool(true)
        } else {
            choice::ask_when_idle(core, &asker.cancel, "workspace/applyEdit", async |offer| {
                choice::trusts(core, offer, &question).await
            })
            .await?
        };
        return if yes { Ok(()) } else { Err(CmdError::Quit) };
    };
    loop {
        let reviewer = if asker.inv.is_some() {
            let label = format!("{question}(y, n, v view) ");
            match prompt::ask(core, asker.clone(), &ArgSpec::Char, Some(&label)).await? {
                ArgValue::Char('y') => return Ok(()),
                ArgValue::Char('v') => asker.clone(),
                _ => return Err(CmdError::Quit),
            }
        } else {
            let answer = choice::ask_when_idle(core, &asker.cancel, "workspace/applyEdit", async |offer| {
                choice::read_with_view(core, offer, &question).await
            })
            .await?;
            match &*answer {
                choice::YES => return Ok(()),
                choice::VIEW => core
                    .read(|r| Asker::focused(r.editor(), asker.cancel.clone()))?
                    .ok_or(CmdError::Cancelled)?,
                _ => return Err(CmdError::Quit),
            }
        };
        let spec = SessionSpec {
            sort: SortOrder::Store,
            require_match: true,
            ..SessionSpec::new(
                "Server operations (select to return): ",
                choices(Arc::clone(&details)),
            )
        };
        session::pick(core, reviewer, spec).await?;
    }
}

/// Unversioned edits refer to the last text sent before the request, or before an unsolicited edit arrived.
pub(crate) struct Asked(Deferred<FxHashMap<BufferId, AskedDocument>>);

struct AskedDocument {
    /// Identifies this opening of the document.
    serial: u64,
    text: Synced,
    binding: FileBinding,
    /// Deletion must still refer to the bytes on disk at the time of the request.
    disk_hash: Option<u128>,
}

impl Default for Asked {
    fn default() -> Self {
        Self(Deferred::new(FxHashMap::default()))
    }
}

impl Asked {
    /// Flush pending changes and snapshot the texts in the same turn that sends the request.
    pub(crate) fn now(cx: &mut Cx<'_>, server: &ServerHandle) -> Self {
        attach::flush_documents(cx, server);
        Self::sent(cx.editor(), server.id())
    }

    pub(crate) fn sent(ed: &Editor, id: u64) -> Self {
        let documents = attach::documents_of(ed, id);
        Self(Deferred::new(
            documents
                .filter_map(|(buffer, serial, text)| {
                    let document = AskedDocument {
                        serial,
                        text: text.clone(),
                        binding: ed.buffers.get(buffer)?.file.clone()?,
                        disk_hash: sync::state(ed, buffer)
                            .filter(|state| !state.disk_differs() && state.conflict().is_none())
                            .and_then(|state| state.fingerprint()),
                    };
                    Some((buffer, document))
                })
                .collect(),
        ))
    }

    fn holds(&self, buffer: BufferId, serial: u64, text: &Synced) -> bool {
        self.0
            .get(&buffer)
            .is_some_and(|document| document.serial == serial && &document.text == text)
    }

    fn documents(&self) -> impl Iterator<Item = (&BufferId, &AskedDocument)> {
        self.0.iter()
    }
}

pub(crate) struct Steps {
    steps: Deferred<Vec<Step>>,
    /// Only `documentChanges` has indices the server can use in `failedChange`.
    ordered: bool,
}

impl Steps {
    pub(crate) fn of(edit: WorkspaceEdit, paths: &mut Paths) -> Result<Self, CmdError> {
        let ordered = edit.document_changes.is_some();
        let steps = Deferred::new(plan::steps(edit)?);
        paths.add(&steps);
        Ok(Self { steps, ordered })
    }
}

pub(crate) enum Edit {
    Now(Box<WorkspaceEdit>, Asked),
    Earlier(Steps, World),
}

pub(crate) struct Request {
    pub(crate) server: u64,
    pub(crate) action: Option<Rc<ActionDocument>>,
    pub(crate) edit: Edit,
    pub(crate) encoding: PositionEncoding,
    /// Without an asker, refuse edits that need confirmation.
    pub(crate) asker: Option<Asker>,
    /// Cancellation stops further steps but lets a disk operation in progress finish.
    pub(crate) stops: Vec<CancelToken>,
}

#[derive(Clone)]
struct Stops(Vec<CancelToken>);

impl Stops {
    fn fired(&self) -> bool {
        self.0.iter().any(CancelToken::is_cancelled)
    }

    fn check(&self) -> CmdResult {
        if self.fired() {
            return Err(CmdError::Cancelled);
        }
        Ok(())
    }

    async fn until<T>(&self, work: impl Future<Output = T>) -> Result<T, CmdError> {
        self.check()?;
        let stopped = future::select_all(self.0.iter().map(|token| Box::pin(token.cancelled())));
        match future::select(std::pin::pin!(work), stopped).await {
            Either::Left((done, _)) => Ok(done),
            Either::Right(_) => Err(CmdError::Cancelled),
        }
    }
}

struct Alive(CancelToken);

impl Drop for Alive {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

#[derive(Default)]
struct EditTurn(Arc<Mutex<()>>);

/// The flag records whether this edit had to wait.
async fn edit_turn(core: &AsyncCx) -> Result<(OwnedMutexGuard<()>, bool), CmdError> {
    let turn = core.update(|cx| Arc::clone(&cx.editor().ext.get_or_default::<EditTurn>().0))?;
    if let Ok(free) = Arc::clone(&turn).try_lock_owned() {
        return Ok((free, false));
    }
    Ok((turn.lock_owned().await, true))
}

struct Decided {
    steps: Deferred<Vec<Planned>>,
    files: Vec<Edited>,
    operations: Vec<Operation>,
    spellings: RefCell<Spellings>,
    checks: world::Checks,
}

async fn decide(
    core: &AsyncCx,
    alive: &CancelToken,
    asker: Option<&Asker>,
    steps: Deferred<Vec<Step>>,
    mut world: World,
    waited: bool,
    rename_started: Option<SystemTime>,
) -> Result<Decided, (Option<usize>, CmdError)> {
    let none = |err: CmdError| (None, err);
    let at = |(i, err): StepError| (Some(i), err);
    let sv = core.services();
    let planned = sv.cpu.run(Prio::Interactive, alive.clone(), move |_| {
        let names = world.names(&steps)?;
        let plan = plan::plan(steps.into_inner(), &names)?;
        let (files, checks) = world.select(&plan.steps, plan.files, &plan.operations, rename_started)?;
        let question = summary(&plan.steps);
        // Free large edits off the core even if the user declines.
        Ok::<_, StepError>((
            Deferred::new(plan.steps),
            files,
            checks,
            plan.operations,
            question,
        ))
    });
    let planned = planned.await.map_err(|err| none(err.into()))?;
    let (steps, files, checks, operations, question) = planned.map_err(at)?;
    let mut hosts = rustc_hash::FxHashSet::default();
    for Operation { step, kind } in &operations {
        if let Kind::Rename { from, .. } = kind {
            let host = ned_platform::fs::ssh::RemoteName::parse(&from.path).map(|name| name.key());
            if hosts.insert(host) {
                let able = sv.vfs.can_rename_known(&from.path).await;
                able.map_err(|err| (Some(*step), commit::failed("rename", &from.path, &err)))?;
            }
        }
    }
    if waited {
        world::reading(core, checks.disk(core, &operations))
            .await
            .map_err(none)?
            .map_err(at)?;
    }
    let spellings = RefCell::default();
    let kinds = operations.iter().map(|operation| &operation.kind);
    commit::learn(core, &spellings, kinds).await.map_err(none)?;
    core.update(|cx| {
        let ed = cx.editor();
        checks.buffers(ed)?;
        commit::allowed(ed, &operations, &spellings.borrow())
    })
    .map_err(|err| none(err.into()))?
    .map_err(at)?;
    if steps.iter().any(|planned| planned.step.is_operation()) || files.iter().any(Edited::opens) {
        confirm(core, asker, question).await.map_err(none)?;
    }
    Ok(Decided {
        steps,
        files,
        operations,
        spellings,
        checks,
    })
}

/// Counts changed files, excluding skips and empty text changes.
/// A failed file operation leaves earlier changes in place.
pub(crate) async fn apply(core: &AsyncCx, request: Request) -> Result<usize, CmdError> {
    run(core, request, None, &mut None).await
}

/// Disk targets are unknown until the rename reply arrives.
#[derive(Clone)]
struct Rename {
    started: SystemTime,
    buffer: BufferId,
    text: Text,
    at: Pos,
    language: Option<Arc<LanguageDef>>,
    new: Arc<str>,
}

async fn run(
    core: &AsyncCx,
    mut request: Request,
    rename: Option<Rename>,
    failed_change: &mut Option<u32>,
) -> Result<usize, CmdError> {
    let alive = Alive(CancelToken::detached());
    let answers = request.asker.as_ref().map(|asker| asker.cancel.clone());
    let ends = std::mem::take(&mut request.stops);
    let stops = Stops(ends.into_iter().chain(answers).chain([alive.0.clone()]).collect());
    let earlier = matches!(request.edit, Edit::Earlier(..));
    // The place in the queue is taken before the files are read, so edits run in the order they came.
    let arrived = try_join(
        edit_turn(core),
        arrive(core, &alive.0, request.server, request.edit),
    );
    let arrived = stops.until(arrived).await?;
    let ((turn, waited), (Steps { steps, ordered }, world)) = arrived.map_err(|err| unchanged(None, err))?;
    let mut fail = |step: Option<usize>| {
        *failed_change = step.filter(|_| ordered).and_then(|step| u32::try_from(step).ok());
    };
    let decide = decide(
        core,
        &alive.0,
        request.asker.as_ref(),
        steps,
        world,
        waited || earlier,
        rename.as_ref().map(|r| r.started),
    );
    let decided = match stops.until(decide).await? {
        Ok(decided) => decided,
        Err((step, err)) => {
            fail(step);
            return Err(unchanged(None, err));
        }
    };
    let edit = Run {
        core: core.clone(),
        action: request.action,
        ordered,
        encoding: request.encoding,
        rename,
        stops: stops.clone(),
        alive: alive.0.clone(),
        steps: Arc::new(decided.steps),
        spellings: decided.spellings,
        checks: decided.checks,
    };
    let steps = Arc::clone(&edit.steps);
    match edit.carry_out(decided.files, decided.operations, turn).await {
        Ok(done) => Ok(done),
        Err(Failure::Refused((step, err))) => {
            stops.check()?;
            fail(Some(step));
            Err(unchanged(steps.get(step).map(|planned| planned.step.path()), err))
        }
        Err(Failure::Partial((step, err))) => {
            fail(Some(step));
            Err(err)
        }
    }
}

async fn arrive(
    core: &AsyncCx,
    alive: &CancelToken,
    server: u64,
    edit: Edit,
) -> Result<(Steps, World), CmdError> {
    let (edit, asked) = match edit {
        Edit::Now(edit, asked) => (edit, asked),
        Edit::Earlier(steps, world) => return Ok((steps, world)),
    };
    World::capture(core, server, asked, alive, move || {
        let mut paths = Paths::default();
        Ok((Steps::of(*edit, &mut paths)?, paths))
    })
    .await
}

pub(crate) fn unchanged(path: Option<&Path>, err: CmdError) -> CmdError {
    if matches!(err, CmdError::Quit | CmdError::Cancelled) {
        return err;
    }
    CmdError::user(match path {
        Some(path) => format!("{}: {err}. No changes applied", path.display()),
        None => format!("{err}. No changes applied"),
    })
}

#[derive(Default)]
struct Executing(Vec<(CancelToken, Asker)>);

/// A server can wait for workspace/applyEdit before replying to executeCommand.
/// Keep the invocation only for the lifetime of that request on that connection.
pub(crate) fn executing(cx: &mut Cx<'_>, inv: &Invocation, connection: &CancelToken) -> EntryGuard {
    let mut asker = Asker::of(inv);
    asker.cancel = inv.cancel.child();
    let request = asker.cancel.clone();
    cx.editor()
        .ext
        .get_or_default::<Executing>()
        .0
        .push((connection.clone(), asker));
    EntryGuard::new(cx, move |cx| {
        cx.editor()
            .ext
            .get_or_default::<Executing>()
            .0
            .retain(|(_, a)| !a.cancel.same(&request));
    })
}

fn edit_asker(ed: &Editor, connection: &CancelToken) -> Option<Asker> {
    // applyEdit carries no parent request id. Only a single waiting command on this
    // connection identifies a caller. Ambiguous requests keep the typing guard.
    if let Some(executing) = ed.ext.get::<Executing>() {
        let mut callers = executing.0.iter().filter(|(ended, _)| ended.same(connection));
        if let Some((_, asker)) = callers.next()
            && callers.next().is_none()
        {
            return Some(asker.clone());
        }
    }
    Asker::focused(ed, connection.child())
}

pub(crate) async fn apply_requested(
    core: &AsyncCx,
    server: &ServerHandle,
    encoding: PositionEncoding,
    params: ApplyWorkspaceEditParams,
    ended: CancelToken,
) -> ApplyWorkspaceEditResponse {
    let mut failed_change = None;
    // Snapshot before queuing because typing can continue during the wait.
    let started = core.read(|r| {
        let ed = r.editor();
        (edit_asker(ed, &ended), Asked::sent(ed, server.id()))
    });
    let result = match started {
        Ok((asker, asked)) => {
            let request = Request {
                server: server.id(),
                action: None,
                edit: Edit::Now(Box::new(params.edit), asked),
                encoding,
                asker,
                stops: vec![ended.clone()],
            };
            run(core, request, None, &mut failed_change).await
        }
        Err(err) => Err(err.into()),
    };
    match result {
        Ok(_) => ApplyWorkspaceEditResponse {
            applied: true,
            failure_reason: None,
            failed_change: None,
        },
        Err(err) => {
            // A retired connection no longer awaits an answer.
            if !matches!(err, CmdError::Quit | CmdError::Cancelled) && !ended.is_cancelled() {
                let _ = core.update(|cx| cx.editor().report_error(server.name(), &err));
            }
            ApplyWorkspaceEditResponse {
                applied: false,
                failure_reason: Some(err.to_string()),
                failed_change,
            }
        }
    }
}

fn syntax(language: Option<&LanguageDef>) -> &SyntaxDef {
    language.map_or(&LangSyntax::plain().syntax, |def| &def.syntax.syntax)
}

fn symbol_range(chars: &CharCursor<'_>, at: Pos, syntax: &SyntaxDef, reach: usize) -> Range<Pos> {
    let part = |c| crate::definitions::constituent(&syntax.table, c);
    let at = chars.snap(at);
    let (mut start, mut end) = (at, at);
    while at - start < reach && chars.before(start).is_some_and(part) {
        start = chars.prev(start);
    }
    while end - at < reach && chars.at(end).is_some_and(part) {
        end = chars.next(end);
    }
    start..end
}

/// Only the prompt needs a bounded excerpt. Verification runs on the worker.
fn prompt_symbol(text: &Text, at: Pos, syntax: &SyntaxDef) -> String {
    let chars = CharCursor::new(text);
    let part = |c| crate::definitions::constituent(&syntax.table, c);
    let Range { start, end } = symbol_range(&chars, at, syntax, 256);
    let mut name = text.slice(start..end).to_cow().into_owned();
    if chars.before(start).is_some_and(part) {
        name.insert(0, '…');
    }
    if chars.at(end).is_some_and(part) {
        name.push('…');
    }
    name
}

fn rename(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (at, version, language) = core
            .update(|cx| {
                let ed = cx.editor();
                ed.flush(inv.buffer);
                let view = ed.views.get(inv.view)?;
                let buffer = ed.buffers.get(inv.buffer)?;
                (view.buffer == inv.buffer).then(|| {
                    (
                        view.sels.primary().head,
                        buffer.version(),
                        language_def(ed, inv.buffer),
                    )
                })
            })?
            .ok_or_else(|| CmdError::user("The rename target is gone"))?;
        let prepared = attach::prepare(&core, inv.buffer, &inv.cancel).await?;
        if prepared.synced.version != version {
            return Err(CmdError::user(
                "The rename target changed while waiting for the server",
            ));
        }
        let offered = prepared
            .server
            .capabilities()
            .is_some_and(|caps| provider_enabled(caps.rename_provider.as_ref()));
        if !offered {
            return Err(CmdError::user(format!(
                "{} does not rename",
                prepared.server.name()
            )));
        }
        let old = prompt_symbol(&prepared.synced.text, at, syntax(language.as_deref()));
        let old = (!old.is_empty()).then_some(old);
        let spec = ArgSpec::Text {
            prompt: Arc::from(format!(
                "Rename `{}' to: ",
                old.as_deref().unwrap_or("unknown symbol")
            )),
            history: Some(Arc::from("lsp-rename")),
            initial: Initial::Empty,
        };
        let new_name = match prompt::ask(&core, Asker::of(&inv), &spec, None).await? {
            ArgValue::Text(name) if !name.is_empty() => name,
            _ => return Err(CmdError::user("No new name")),
        };
        let params = lsp_types::RenameParams {
            text_document_position: prepared.at(at),
            new_name: new_name.to_string(),
            work_done_progress_params: Default::default(),
        };
        let ended = prepared.server.connection_ended();
        let activity = attach::waiting(&core, &prepared.server, "rename")?;
        let asked = core.update(|cx| {
            let asked = Asked::now(cx, &prepared.server);
            // A mode switch can reopen the same URI with identical text and version.
            asked
                .holds(inv.buffer, prepared.serial, &prepared.synced)
                .then_some(asked)
        })?;
        let asked = asked.ok_or_else(|| CmdError::user("The symbol changed while reading its new name"))?;
        let rename = Rename {
            started: SystemTime::now(),
            buffer: inv.buffer,
            text: prepared.synced.text.clone(),
            at,
            language,
            new: Arc::clone(&new_name),
        };
        let edit = prepared
            .server
            .request_on::<req::Rename>(prepared.synced.connection, params, &inv.cancel)
            .await
            .map_err(|err| lsp_error(&err))?
            .ok_or_else(|| CmdError::user("The server renamed nothing"))?;
        drop(activity);
        let request = Request {
            server: prepared.server.id(),
            action: None,
            edit: Edit::Now(Box::new(edit), asked),
            encoding: prepared.encoding,
            asker: Some(Asker::of(&inv)),
            stops: vec![inv.cancel.clone(), ended],
        };
        let files = run(&core, request, Some(rename), &mut None).await?;
        if files == 0 {
            return Err(CmdError::user("The server renamed nothing"));
        }
        core.update(|cx| {
            cx.editor().message(format!(
                "Renamed `{}' to `{new_name}' in {files} file{}",
                old.as_deref().unwrap_or("the symbol"),
                if files == 1 { "" } else { "s" }
            ));
        })?;
        Ok(())
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.command(CommandDef::anywhere(
        "lsp.rename",
        "Ask the language server to rename the symbol at point. Review the proposed changes when \
         the server needs to open other files or perform file operations.\n\n\
         Text edits stay in buffers for you to save. Confirmed file operations change the disk \
         immediately. If a later operation fails, earlier changes remain in place.",
        Handler::Async(rename),
    ))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use ned_app::headless::{Harness, HarnessOpts};
    use ned_base::{CpuPermit, CpuPool};
    use ned_core::edit::{Caps, Origin};
    use ned_core::files::visit;
    use ned_lsp::Uri;
    use ned_lsp::lsp_types::{
        DocumentChanges, OneOf, Position, Range as LspRange, TextDocumentEdit, TextEdit,
    };

    use super::commit::Source;
    use super::*;

    fn edit(line: u32, from: u32, to: u32, text: &str) -> TextEdit {
        TextEdit {
            range: LspRange::new(Position::new(line, from), Position::new(line, to)),
            new_text: text.to_owned(),
        }
    }

    /// Windows needs a drive for an absolute path.
    fn w(name: &str) -> String {
        let root = if ned_platform::RUNNING_ON_WINDOWS {
            "C:/w"
        } else {
            "/w"
        };
        format!("{root}/{name}")
    }

    fn uri(path: &str) -> lsp_types::Uri {
        Uri::from_file_path(Path::new(path)).expect("a uri").to_lsp()
    }

    #[test]
    fn reopening_identical_text_invalidates_a_pending_rename_prompt() {
        let buffer = BufferId::default();
        let path = std::path::PathBuf::from(w("source.rs"));
        let text = Synced {
            connection: (1, 1),
            uri: Uri::from_file_path(&path).expect("a uri"),
            sent: 1,
            revision: crate::attach::Revision::Numbered,
            version: ned_base::Version(1),
            text: Text::from("fn old() {}"),
        };
        let reopened = AskedDocument {
            serial: 2,
            text: text.clone(),
            binding: FileBinding {
                path,
                ..Default::default()
            },
            disk_hash: None,
        };
        let asked = Asked(Deferred::new([(buffer, reopened)].into_iter().collect()));
        assert!(asked.holds(buffer, 2, &text));
        assert!(!asked.holds(buffer, 1, &text));
    }

    fn request(edit: WorkspaceEdit, asker: Option<Asker>) -> Request {
        Request {
            server: 0,
            action: None,
            edit: Edit::Now(Box::new(edit), Asked::default()),
            encoding: PositionEncoding::Utf16,
            asker,
            stops: Vec::new(),
        }
    }

    fn unversioned(path: &Path, edits: Vec<TextEdit>) -> WorkspaceEdit {
        WorkspaceEdit {
            document_changes: Some(DocumentChanges::Edits(vec![TextDocumentEdit {
                text_document: lsp_types::OptionalVersionedTextDocumentIdentifier {
                    uri: uri(&path.to_string_lossy()),
                    version: None,
                },
                edits: edits.into_iter().map(OneOf::Left).collect(),
            }])),
            ..WorkspaceEdit::default()
        }
    }

    fn focused(core: &AsyncCx) -> Option<Asker> {
        core.read(|r| Asker::focused(r.editor(), CancelToken::detached()))
            .expect("the editor is free")
    }

    fn hold(cpu: &CpuPool) -> Vec<CpuPermit> {
        let budget = cpu.budget();
        std::iter::from_fn(|| budget.try_acquire(Prio::Interactive)).collect()
    }

    /// Call `type_into` while the change waits for a worker, until it returns false.
    fn carried_out(
        text: &str,
        edits: Vec<TextEdit>,
        mut type_into: impl FnMut(&mut Cx<'_>, BufferId) -> bool + 'static,
    ) -> (String, Result<usize, String>) {
        let mut h = Harness::new(HarnessOpts {
            files: vec![("symbols".into(), text.into())],
            ..HarnessOpts::default()
        })
        .expect("harness");
        let path = h.path("symbols");
        let result = h
            .run("rename", move |core| async move {
                let b = visit::find_noselect(&core, &path, &CancelToken::never())
                    .await
                    .expect("file");
                let steps = plan::steps(unversioned(&path, edits)).expect("steps");
                let steps = steps.into_iter().map(|step| Planned { step, skipped: false });
                let alive = CancelToken::detached();
                let run = Run {
                    core: core.clone(),
                    action: None,
                    ordered: true,
                    encoding: PositionEncoding::Utf16,
                    rename: None,
                    stops: Stops(vec![alive.clone()]),
                    alive,
                    steps: Arc::new(Deferred::new(steps.collect())),
                    spellings: RefCell::default(),
                    checks: world::Checks::default(),
                };
                let binding = core.read(|r| r.editor().buffers.get(b)?.file.clone());
                let binding = binding.expect("the editor is free").expect("a file");
                let source = Source::Disk {
                    hash: Some(sync::fingerprint_of(&core, &path).await.expect("read")),
                    visitor: Some((b, Arc::new(binding))),
                };
                let file = Edited {
                    path,
                    edits: vec![0],
                    source,
                };
                let (turn, _) = edit_turn(&core).await.expect("free");
                let mut carried = std::pin::pin!(run.carry_out(vec![file], Vec::new(), turn));
                let cpu = core.services().cpu.clone();
                let mut typing = true;
                while typing {
                    let held = hold(&cpu);
                    if let std::task::Poll::Ready(ended) = futures_util::poll!(carried.as_mut()) {
                        return ended;
                    }
                    typing = core.update(|cx| type_into(cx, b)).expect("the editor is free");
                    drop(held);
                    while !cpu.is_idle() {
                        tokio::task::yield_now().await;
                    }
                }
                carried.await
            })
            .expect("finished");
        let ended = result.map_err(|failure| match failure {
            Failure::Refused((_, err)) => err.to_string(),
            Failure::Partial((_, err)) => panic!("partly done: {err}"),
        });
        (h.buffer("symbols"), ended)
    }

    fn typed_during_the_edit(typed: &'static str, at: usize) -> (String, Result<usize, String>) {
        let edits = vec![edit(1, 0, 4, "renamed"), edit(2, 0, 4, "renamed")];
        carried_out("first\nname\nname", edits, move |cx, b| {
            cx.edit_with(b, Origin::User, Caps::empty())
                .expect("editable")
                .insert(at, typed)
                .expect("inserted");
            false
        })
    }

    #[test]
    fn a_bad_endpoint_leaves_even_valid_edits_unapplied() {
        let mut bad = edit(0, 3, 0, "beta");
        bad.range.end.line = 42;
        let source = "fn alpha() {}\nfn keep() {}\n";
        let (text, result) = carried_out(source, vec![edit(0, 0, 0, "// hello\n"), bad], |_, _| false);
        assert!(result.is_err());
        assert_eq!(text, source);
    }

    #[test]
    fn an_inserted_import_keeps_lf_and_a_noop_counts_no_file() {
        let (text, _) = carried_out("fn a() {}\n", vec![edit(0, 0, 0, "use foo;\r\n")], |_, _| false);
        assert_eq!(text, "use foo;\nfn a() {}\n");
        let (_, count) = carried_out("abc", vec![edit(0, 0, 3, "abc")], |_, _| false);
        assert_eq!(count.expect("no-op"), 0);
    }

    #[test]
    fn typing_during_an_edit_moves_its_ranges_or_refuses_it() {
        let (text, result) = typed_during_the_edit("extra\n", 0);
        assert_eq!(result.expect("mapped"), 1);
        assert_eq!(text, "extra\nfirst\nrenamed\nrenamed");
        let (text, result) = typed_during_the_edit("my_", 6);
        assert_eq!(result.expect("beside the range"), 1);
        assert_eq!(text, "first\nmy_renamed\nrenamed");
        let (text, result) = typed_during_the_edit("extra\n", 7);
        let err = result.expect_err("inside a range");
        assert!(err.contains("symbols") && err.contains("changed"), "{err}");
        assert_eq!(text, "first\nnextra\name\nname");
    }

    #[test]
    fn an_edit_gives_up_when_the_typing_never_stops() {
        let (text, result) = carried_out("name\n", vec![edit(0, 0, 4, "renamed")], |cx, b| {
            cx.edit(b).expect("editable").insert(5, "x").expect("inserted");
            true
        });
        assert!(result.is_err());
        assert!(text.starts_with("name\nx"));
    }

    #[test]
    fn an_ordered_edit_follows_a_modified_buffer_across_a_rename() {
        use serde_json::json;
        let mut h = Harness::new(HarnessOpts {
            cols: 160,
            files: vec![("before.txt".into(), "start".into())],
            ..HarnessOpts::default()
        })
        .expect("harness");
        let from = h.path("before.txt");
        let to = h.path("after.txt");
        let path = from.clone();
        let buffer = h
            .run("open", move |core| async move {
                visit::find_noselect(&core, &path, &CancelToken::never()).await
            })
            .expect("finished")
            .expect("file");
        let step = |path: &Path, end, replacement: &str| {
            json!({
                "textDocument": { "uri": uri(&path.to_string_lossy()), "version": null },
                "edits": [edit(0, 0, end, replacement)]
            })
        };
        let changes = json!({"documentChanges": [
            step(&from, 5, "middle"),
            {"kind":"rename", "oldUri": uri(&from.to_string_lossy()), "newUri": uri(&to.to_string_lossy())},
            step(&to, 6, "end")
        ]});
        let edit = serde_json::from_value(changes).expect("ordered workspace edit");
        let result = std::rc::Rc::new(std::cell::RefCell::new(None));
        let answer = result.clone();
        h.run("edit", move |core| async move {
            let asker = focused(&core);
            answer.replace(Some(apply(&core, request(edit, asker)).await));
        });
        h.settle().keys("y").settle();
        assert_eq!(h.buffer("scratch"), "y");
        assert!(result.borrow().is_none(), "typing did not approve the edit");
        h.keys("M-y").settle();
        assert_eq!(result.take().expect("answered").expect("applied"), 1);
        h.update(|cx| {
            let ed = cx.editor();
            ed.flush(buffer);
            assert_eq!(ed.buffers.visiting(&to), Some(buffer));
            let b = ed.buffers.get(buffer).expect("same buffer");
            assert_eq!(b.text(), &Text::from("end"));
            assert!(b.modified());
        });
    }

    #[test]
    fn the_full_server_question_can_grow_past_the_usual_echo_height() {
        let mut h = Harness::new(HarnessOpts {
            cols: 80,
            rows: 24,
            ..HarnessOpts::default()
        })
        .expect("harness");
        let steps = ["one", "two", "three", "four"].map(|name| Planned {
            step: Step::Create {
                path: format!("{name}/{}", "x".repeat(102)).into(),
                skip_if_taken: false,
            },
            skipped: false,
        });
        let plan = summary(&steps);
        assert!(plan.details.is_none() && plan.question.len() > 480);
        let result = std::rc::Rc::new(RefCell::new(None));
        let answer = result.clone();
        h.run("workspace edit", move |core| async move {
            let asker = focused(&core);
            answer.replace(Some(confirm(&core, asker.as_ref(), plan).await));
        });
        h.settle();
        let shown = h.screen().replace('\n', "");
        assert!(shown.contains("The server wants to: create one/"), "{shown}");
        assert!(shown.contains("Proceed? (M-y or M-n)"), "{shown}");
        h.keys("M-y").settle();
        result.take().expect("answered").expect("approved");
    }

    #[test]
    fn workspace_large_confirmation_can_review_the_last_operation_and_decline() {
        let mut h = Harness::new(HarnessOpts::default()).unwrap();
        let edits = (0..2048)
            .map(|i| TextDocumentEdit {
                text_document: lsp_types::OptionalVersionedTextDocumentIdentifier {
                    uri: uri(&w(&format!("file{i}.rs"))),
                    version: None,
                },
                edits: vec![OneOf::Left(edit(0, 0, 0, "bar"))],
            })
            .collect();
        let change = WorkspaceEdit {
            document_changes: Some(DocumentChanges::Edits(edits)),
            ..WorkspaceEdit::default()
        };
        h.record_screens();
        h.run("workspace review", move |core| async move {
            let asker = focused(&core);
            apply(&core, request(change, asker)).await
        });
        assert!(h.screen().contains("2048 operations"), "{}", h.screen());
        h.keys("y n v").settle();
        assert_eq!(h.buffer("scratch"), "ynv");
        assert!(h.screen().contains("2048 operations"), "{}", h.screen());
        h.keys("M-v").settle();
        assert!(h.screen().contains("1/2048"), "{}", h.screen());
        h.type_text("file2047").settle();
        assert!(h.screen().contains("file2047.rs (1 change)"), "{}", h.screen());
        h.keys("RET").settle();
        assert!(h.screen().contains("2048 operations"), "{}", h.screen());
        h.keys("M-n").settle();
        assert!(!h.screen().contains("2048 operations"));
        let frames = h.screens();
        assert!(frames.iter().all(|s| !s.contains("The server wants to: edit")));
        assert!(h.update(|cx| cx.editor().buffers.by_name("file0.rs")).is_none());
    }

    #[test]
    fn workspace_unversioned_edit_rejects_stale_coordinates() {
        let mut h = Harness::new(HarnessOpts {
            files: vec![("test.txt".into(), "text\n".into())],
            ..HarnessOpts::default()
        })
        .unwrap();
        let path = h.path("test.txt");
        let edit = unversioned(&path, vec![edit(0, 0, 4, "new")]);
        let result = h.run("workspace edit", move |core| async move {
            let buffer = visit::find_noselect(&core, &path, &CancelToken::never())
                .await
                .unwrap();
            let asker = focused(&core);
            let held = hold(&core.services().cpu);
            let mut applying = std::pin::pin!(apply(&core, request(edit, asker)));
            assert!(futures_util::poll!(applying.as_mut()).is_pending());
            core.update(|cx| {
                cx.edit_with(buffer, Origin::User, Caps::WRITABLE)
                    .expect("editable")
                    .insert(0, "// ")
                    .expect("inserted");
            })
            .unwrap();
            drop(held);
            applying.await
        });
        assert!(result.expect("answered").is_err());
        assert_eq!(h.buffer("test.txt"), "// text\n");
    }

    #[test]
    fn a_save_after_the_first_step_stops_the_pending_delete() {
        use ned_core::files::save::write_turn;
        let mut h = Harness::new(HarnessOpts {
            cols: 160,
            files: vec![("keep.txt".into(), "first".into())],
            ..HarnessOpts::default()
        })
        .expect("harness");
        let path = h.path("keep.txt");
        let (turn, stamp) = h
            .run("hold save", move |core| async move {
                let stat = core.services().vfs.stat(&path).await.expect("file");
                let turn = write_turn(&core, &path, Some(&stat), &CancelToken::never()).await;
                (turn.expect("save turn"), stat.mtime.expect("file time"))
            })
            .expect("held");
        let spelled = |path| uri(&h.path(path).to_string_lossy());
        let changes = serde_json::json!({"documentChanges": [
            {"kind": "create", "uri": spelled("done")},
            {"kind": "delete", "uri": spelled("keep.txt")},
            {"kind": "create", "uri": spelled("later")}
        ]});
        let edit = serde_json::from_value(changes).expect("workspace edit");
        let result = std::rc::Rc::new(RefCell::new(None));
        let answer = result.clone();
        h.run("workspace edit", move |core| async move {
            let asker = focused(&core);
            answer.replace(Some(apply(&core, request(edit, asker)).await));
        });
        h.settle().keys("M-y").settle();
        assert_eq!(h.fixture().read("done").as_deref(), Some(""));
        assert!(result.borrow().is_none(), "the delete waits for the save");
        h.fixture().write("keep.txt", "other").expect("write in place");
        ned_platform::test_tools::set_modified(&h.path("keep.txt"), stamp).expect("restore time");
        drop(turn);
        h.settle();
        let err = result
            .take()
            .expect("answered")
            .expect_err("changed file")
            .to_string();
        assert!(
            err.contains("Completed:") && err.contains("Still pending:"),
            "{err}"
        );
        assert_eq!(h.fixture().read("keep.txt").as_deref(), Some("other"));
        assert!(h.fixture().read("later").is_none());
    }

    #[test]
    fn a_protected_text_stops_every_step_before_the_first() {
        use ned_text::{SpanKeys, SpanPatch, SpanProps};
        let mut h = Harness::new(HarnessOpts {
            cols: 160,
            files: vec![
                ("notes.txt".into(), "one two\n".into()),
                ("gone.txt".into(), "x".into()),
            ],
            ..HarnessOpts::default()
        })
        .expect("harness");
        let (notes, gone) = (h.path("notes.txt"), h.path("gone.txt"));
        let path = notes.clone();
        let result = std::rc::Rc::new(std::cell::RefCell::new(None));
        let answer = result.clone();
        let spelled = |path: &Path| uri(&path.to_string_lossy());
        // The insertion moves the protected word to where the last step edits.
        let changes = serde_json::json!({"documentChanges": [
            {"textDocument": {"uri": spelled(&notes), "version": null}, "edits": [edit(0, 0, 0, "zero ")]},
            {"kind": "delete", "uri": spelled(&gone)},
            {"textDocument": {"uri": spelled(&notes), "version": null}, "edits": [edit(0, 9, 12, "2")]}
        ]});
        let change = serde_json::from_value(changes).expect("a workspace edit");
        h.run("edit", move |core| async move {
            let b = visit::find_noselect(&core, &path, &CancelToken::never())
                .await
                .expect("file");
            core.update(|cx| {
                let protect = SpanPatch {
                    keys: SpanKeys::READ_ONLY,
                    props: SpanProps {
                        read_only: Some(true),
                        ..SpanProps::default()
                    },
                };
                cx.edit_with(b, Origin::Provider, Caps::WRITABLE)
                    .expect("editable")
                    .set_span(4..7, protect)
                    .expect("protected");
            })
            .expect("the editor is free");
            ned_core::files::save::save(&core, b, &CancelToken::never())
                .await
                .expect("the file's text is the buffer's");
            let asker = focused(&core);
            answer.replace(Some(apply(&core, request(change, asker)).await));
        });
        h.settle().keys("M-y").settle();
        let err = result.take().expect("answered").expect_err("refused").to_string();
        assert!(
            err.contains("read-only") && err.contains("No changes applied"),
            "{err}"
        );
        assert_eq!(h.buffer("notes.txt"), "one two\n");
        assert_eq!(h.fixture().read("gone.txt").as_deref(), Some("x"));
    }
}
