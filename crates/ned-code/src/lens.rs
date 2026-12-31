// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Code lenses are resolved only for visible lines, on the connection that supplied them.
//! Each buffer has at most one request or resolution in flight.

use std::collections::BTreeMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, CancelToken, SubId, UnitId, ViewId};
use ned_core::command::args::{ArgSpec, ArgValue, Args, SourceSpec};
use ned_core::command::dispatch::run_nested;
use ned_core::command::{Prefix, StaticPlace};
use ned_core::event::{EventKind, Scope};
use ned_core::face::{ColorRef, FaceSpec};
use ned_core::option::{TAB_WIDTH, opt};
use ned_core::prompt::{self, Asker};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::shell::{self, ShellKind};
use ned_core::view::pointer::{RowButton, RowButtons};
use ned_core::{
    AsyncCx, CmdError, CmdResult, CommandDef, Cx, Editor, Handler, Invocation, TaskScope, Value, decor,
};
use ned_lsp::ServerHandle;
use ned_lsp::lsp_types::{self, CodeLens, Location, request as req};
use ned_lsp::remote::HostUris;
use ned_platform::remote::wsl;
use ned_text::{
    DecorFilter, DecorKind, DecorScope, Decoration, Gravity, Placement, StyledText, Text, VRow, cluster_cells,
};
use rustc_hash::FxHashMap;
use smallvec::smallvec;
use unicode_segmentation::UnicodeSegmentation;

use crate::attach::{self, Prepared, lsp_error};
use crate::util::{event_buffer, subscription, visible_lines};

pub const NAMESPACE: &str = "lsp-code-lens";

pub const FACE: &str = "code-lens";

pub const RUN: &str = "lsp.code_lens_run";

const SEPARATOR: &str = " · ";

ned_core::declare_options! {
    /// Whether a buffer whose language server offers code lenses shows them: a dim row above a function
    /// with what the server says of it (`▶ Run · Debug`, `3 references`). Click a title to run it, or
    /// run `lsp.code_lens_run` on the function's line. Off by default; turning it on or off takes effect
    /// at once. `init.lua`: `ned.opt.lsp.code_lens = true`; in `settings.toml`: `code_lens = true` under
    /// `[lsp]`.
    pub ENABLE: bool = "lsp.code_lens", default false, scopes GLOBAL, flags PERSIST, apply apply_enable;
}

#[derive(Default)]
struct Lenses {
    buffers: FxHashMap<BufferId, Tracked>,
    shown: FxHashMap<u64, Shown>,
    next_id: u64,
    unit: UnitId,
}

#[derive(Clone)]
struct Shown {
    buffer: BufferId,
    command: lsp_types::Command,
    connection: (u64, u64),
}

#[derive(Default)]
struct Tracked {
    /// `None` before the first answer or after lenses went stale while hidden.
    held: Option<Held>,
    pending: Option<CancelToken>,
    generation: Option<u64>,
    sub: Option<SubId>,
}

#[derive(Clone)]
struct Held {
    synced: attach::Synced,
    lenses: Vec<CodeLens>,
}

fn lenses(ed: &mut Editor) -> &mut Lenses {
    ed.ext.get_or_default::<Lenses>()
}

fn enabled(ed: &Editor) -> bool {
    opt(ed, ENABLE, BufferId::default(), ViewId::default())
}

fn track(cx: &mut Cx<'_>, b: BufferId) {
    let ed = cx.editor();
    if attach::server_for(ed, b).is_none() {
        return;
    }
    let unit = lenses(ed).unit;
    let has_sub = lenses(ed).buffers.get(&b).is_some_and(|t| t.sub.is_some());
    if !has_sub {
        let sub = subscription(unit, Scope::Buffer(b), EventKind::ViewVisibleRange, on_scrolled);
        let sub = ed.subscribe(sub);
        lenses(ed).buffers.entry(b).or_default().sub = Some(sub);
    }
    refresh(cx, b);
}

fn untrack(ed: &mut Editor, b: BufferId) {
    let state = lenses(ed);
    state.shown.retain(|_, shown| shown.buffer != b);
    let Some(tracked) = state.buffers.remove(&b) else {
        return;
    };
    if let Some(pending) = tracked.pending {
        pending.cancel();
    }
    if let Some(sub) = tracked.sub {
        ed.reg.subscriptions.remove(sub);
    }
    if let (Some(ns), Some(buffer)) = (ed.reg.namespaces.id(NAMESPACE), ed.buffers.get_mut(b)) {
        buffer.derived().decor.replace(ns, None, Vec::new());
    }
}

fn begin(ed: &mut Editor, b: BufferId) -> Option<CancelToken> {
    let tracked = lenses(ed).buffers.get_mut(&b)?;
    let cancel = CancelToken::detached();
    if let Some(previous) = tracked.pending.replace(cancel.clone()) {
        previous.cancel();
    }
    Some(cancel)
}

pub(crate) fn refresh(cx: &mut Cx<'_>, b: BufferId) {
    let ed = cx.editor();
    if !enabled(ed) {
        return;
    }
    if visible_lines(ed, b).is_empty() {
        if let Some(tracked) = lenses(ed).buffers.get_mut(&b) {
            tracked.held = None;
            tracked.generation = None;
            if let Some(previous) = tracked.pending.take() {
                previous.cancel();
            }
        }
        return;
    }
    let Some(cancel) = begin(ed, b) else {
        return;
    };
    if let Some(tracked) = lenses(ed).buffers.get_mut(&b) {
        tracked.generation = None;
    }
    cx.spawn(TaskScope::Detached, "lsp.code_lens", move |core| {
        Box::pin(async move {
            let Ok(prepared) = attach::prepare(&core, b, &cancel).await else {
                failed(&core, b, &cancel);
                return;
            };
            // In the same turn of the core as the preparation: no server event comes in between.
            let _ = core.update(|cx| asked_on(cx, b, &cancel, &prepared));
            let connection = prepared.synced.connection;
            let Some(resolves) = offered(&prepared.server) else {
                // A server without lenses: an empty answer, so that scrolls ask nothing.
                let held = Held {
                    synced: prepared.synced,
                    lenses: Vec::new(),
                };
                let _ = core.update(|cx| landed(cx, b, &cancel, held));
                return;
            };
            let params = lsp_types::CodeLensParams {
                text_document: prepared.document(),
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            };
            let Ok(found) = prepared
                .server
                .request_on::<req::CodeLensRequest>(connection, params, &cancel)
                .await
            else {
                failed(&core, b, &cancel);
                return;
            };
            let held = Held {
                synced: prepared.synced,
                lenses: found.unwrap_or_default(),
            };
            let held = if resolves {
                let Ok(lines) = core.read(|r| visible_lines(r.editor(), b)) else {
                    return;
                };
                resolved(&prepared.server, held, &lines, &cancel).await
            } else {
                held
            };
            let _ = core.update(|cx| landed(cx, b, &cancel, held));
        })
    });
}

fn failed(core: &AsyncCx, b: BufferId, cancel: &CancelToken) {
    let _ = core.update(|cx| {
        if let Some(tracked) = lenses(cx.editor()).buffers.get_mut(&b)
            && tracked.pending.as_ref().is_some_and(|c| c.same(cancel))
        {
            tracked.pending = None;
            tracked.generation = None;
        }
    });
}

/// Records the connection for `b`'s current request to avoid a duplicate when its start event arrives.
fn asked_on(cx: &mut Cx<'_>, b: BufferId, cancel: &CancelToken, prepared: &attach::Prepared) {
    // A request sent before a restart must be repeated once the document reopens.
    let Some(generation) = prepared.opened_on() else {
        return;
    };
    if let Some(tracked) = lenses(cx.editor()).buffers.get_mut(&b)
        && tracked.pending.as_ref().is_some_and(|c| c.same(cancel))
    {
        tracked.generation = Some(generation);
    }
}

fn offered(server: &ServerHandle) -> Option<bool> {
    let caps = server.capabilities()?;
    let lens = caps.code_lens_provider.as_ref()?;
    Some(lens.resolve_provider == Some(true))
}

/// Drop failed resolutions or `landed` will immediately retry the same visible lenses.
async fn resolved(server: &ServerHandle, mut held: Held, lines: &[Range<u32>], cancel: &CancelToken) -> Held {
    let mut kept = Vec::with_capacity(held.lenses.len());
    for lens in std::mem::take(&mut held.lenses) {
        let line = lens.range.start.line;
        if lens.command.is_some() || !lines.iter().any(|shown| shown.contains(&line)) {
            kept.push(lens);
            continue;
        }
        match server
            .request_on::<req::CodeLensResolve>(held.synced.connection, lens, cancel)
            .await
        {
            Ok(lens) if lens.command.is_some() => kept.push(lens),
            Err(ned_lsp::LspError::Cancelled) => break,
            _ => {}
        }
    }
    held.lenses = kept;
    held
}

/// Scrolling may have exposed more lenses while the request ran.
fn landed(cx: &mut Cx<'_>, b: BufferId, cancel: &CancelToken, held: Held) {
    let ed = cx.editor();
    let connection = attach::synced(ed, b).map(|s| s.connection);
    let Some(tracked) = lenses(ed).buffers.get_mut(&b) else {
        return;
    };
    if !tracked.pending.as_ref().is_some_and(|c| c.same(cancel)) {
        return;
    }
    tracked.pending = None;
    if connection != Some(held.synced.connection) {
        return;
    }
    tracked.held = Some(held.clone());
    draw(ed, b, &held);
    resolve_shown(cx, b);
}

fn server_executes(caps: Option<&lsp_types::ServerCapabilities>, command: &lsp_types::Command) -> bool {
    caps.and_then(|caps| caps.execute_command_provider.as_ref())
        .is_some_and(|provider| provider.commands.contains(&command.command))
}

/// compile.project cannot supply per-run variables such as UPDATE_EXPECT.
fn needs_environment(command: &lsp_types::Command) -> bool {
    if !matches!(
        command.command.as_str(),
        "rust-analyzer.runSingle" | "rust-analyzer.run"
    ) {
        return false;
    }
    let Some(run) = command.arguments.as_ref().and_then(|args| args.first()) else {
        return false;
    };
    [run.get("environment"), run.pointer("/args/environment")]
        .into_iter()
        .flatten()
        .any(|env| env.as_object().is_some_and(|vars| !vars.is_empty()))
}

fn draw(ed: &mut Editor, b: BufferId, held: &Held) {
    let ns = decor::namespace(ed, NAMESPACE);
    let Some(face) = ed.reg.faces.id(FACE) else {
        return;
    };
    let tab = opt(ed, TAB_WIDTH, b, ViewId::default()).max(1);
    ed.flush(b);
    let mut shown = Vec::new();
    let caps = attach::server_for(ed, b).and_then(|server| server.capabilities());
    let state = lenses(ed);
    let mut by_line: Vec<(u32, &lsp_types::Command)> = held
        .lenses
        .iter()
        .filter_map(|lens| Some((lens.range.start.line, lens.command.as_ref()?)))
        .filter(|(_, cmd)| !needs_environment(cmd) || server_executes(caps.as_deref(), cmd))
        .filter(|(line, _)| *line < held.synced.text.line_count())
        .collect();
    by_line.sort_by_key(|(line, _)| *line);
    let mut made: Vec<Decoration> = Vec::new();
    for group in by_line.chunk_by(|a, b| a.0 == b.0) {
        let line = group[0].0;
        let mut titles: Vec<(u64, String)> = Vec::with_capacity(group.len());
        for (_, command) in group {
            state.next_id += 1;
            let id = state.next_id;
            let name = title(&command.title);
            let command = (*command).clone();
            let connection = held.synced.connection;
            shown.push((
                id,
                Shown {
                    buffer: b,
                    command,
                    connection,
                },
            ));
            titles.push((id, name));
        }
        made.push(row(&held.synced.text, line, &titles, face, tab));
    }
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return;
    };
    if buffer.version() != held.synced.version {
        let Some(changes) = buffer.changes().since(held.synced.version) else {
            return;
        };
        for d in &mut made {
            let at = changes.map(d.range.start, ned_text::Assoc::After);
            d.range = at..at;
        }
    }
    buffer.derived().decor.replace(ns, None, made);
    let state = lenses(ed);
    state.shown.retain(|_, shown| shown.buffer != b);
    state.shown.extend(shown);
}

/// Strip variation selectors such as the one in rust-analyzer's `▶︎`.
fn title(text: &str) -> String {
    text.chars()
        .filter(|c| !matches!(c, '\u{FE00}'..='\u{FE0F}'))
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .collect()
}

/// Button columns must count grapheme clusters the same way the layout does.
fn cells(text: &str) -> u16 {
    let total: u32 = text.graphemes(true).map(|c| u32::from(cluster_cells(c))).sum();
    u16::try_from(total).unwrap_or(u16::MAX)
}

fn row(text: &Text, line: u32, titles: &[(u64, String)], face: ned_base::FaceId, tab: u32) -> Decoration {
    let span = text.line_range(line);
    let lead = text.slice(span.clone()).to_cow();
    let mut indent: u32 = 0;
    for c in lead.chars() {
        match c {
            ' ' => indent += 1,
            '\t' => indent += tab - indent % tab,
            _ => break,
        }
    }
    let indent = u16::try_from(indent).unwrap_or(u16::MAX);
    let mut shown = String::new();
    let mut buttons = Vec::with_capacity(titles.len());
    let mut col = indent;
    for (i, (id, title)) in titles.iter().enumerate() {
        if i > 0 {
            shown.push_str(SEPARATOR);
            col = col.saturating_add(cells(SEPARATOR));
        }
        shown.push_str(title);
        let end = col.saturating_add(cells(title));
        buttons.push(RowButton {
            row: 0,
            cols: col..end,
            command: Arc::from(RUN),
            args: Some(Arc::from(format!("[{id}]"))),
        });
        col = end;
    }
    let rows: Arc<[VRow]> = Arc::from([VRow {
        indent,
        text: StyledText::plain(&shown, Some(face)),
        face: None,
        extend: false,
    }]);
    Decoration {
        range: span.start..span.start,
        kind: DecorKind::VirtualLines {
            placement: Placement::Above,
            rows,
            wrap: false,
            embed: None,
        },
        priority: 0,
        scope: DecorScope::Buffer,
        // A line opened at the start of the lens's line goes above the row: it stays with its line.
        gravity: (Gravity::Right, Gravity::Right),
        evaporate: false,
        data: Some(Arc::new(RowButtons(buttons))),
    }
}

pub fn rows(ed: &Editor, b: BufferId) -> Vec<(u32, String)> {
    let (Some(ns), Some(buffer)) = (ed.reg.namespaces.id(NAMESPACE), ed.buffers.get(b)) else {
        return Vec::new();
    };
    let filter = DecorFilter {
        namespaces: Some(vec![ns]),
        ..DecorFilter::default()
    };
    let text = buffer.text();
    let mut found: Vec<(u32, String)> = buffer
        .decor()
        .query(0..text.len() + 1, &filter)
        .filter_map(|(range, _, d)| match &d.kind {
            DecorKind::VirtualLines { rows, .. } => {
                let row = rows.first()?;
                Some((text.line_of(range.start), row.text.text.to_string()))
            }
            _ => None,
        })
        .collect();
    found.sort();
    found
}

fn of_line(ed: &Editor, b: BufferId, line: u32) -> Vec<(u64, String)> {
    let (Some(ns), Some(buffer)) = (ed.reg.namespaces.id(NAMESPACE), ed.buffers.get(b)) else {
        return Vec::new();
    };
    let Some(state) = ed.ext.get::<Lenses>() else {
        return Vec::new();
    };
    let start = buffer.text().line_range(line).start;
    let filter = DecorFilter {
        namespaces: Some(vec![ns]),
        ..DecorFilter::default()
    };
    buffer
        .decor()
        .query(start..start + 1, &filter)
        .filter(|(range, _, _)| range.start == start)
        .filter_map(|(_, _, d)| d.data.as_deref()?.downcast_ref::<RowButtons>().cloned())
        .flat_map(|buttons| buttons.0)
        .filter_map(|button| {
            let id = button_id(button.args.as_deref()?)?;
            Some((id, title(&state.shown.get(&id)?.command.title)))
        })
        .collect()
}

fn button_id(args: &str) -> Option<u64> {
    args.trim_start_matches('[')
        .trim_end_matches(']')
        .trim()
        .parse()
        .ok()
}

fn id_argument(args: &Args) -> Option<u64> {
    match args.0.first()? {
        ArgValue::Number(n) | ArgValue::Value(Value::Int(n)) => u64::try_from(*n).ok(),
        ArgValue::Value(Value::Num(n)) if *n >= 0.0 => Some(*n as u64),
        ArgValue::Text(text) => text.trim().parse().ok(),
        _ => None,
    }
}

fn run_command(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let chosen = match id_argument(&args) {
            Some(id) => id,
            None => at_point(&core, &inv).await?,
        };
        let shown = core
            .read(|r| {
                r.editor()
                    .ext
                    .get::<Lenses>()
                    .and_then(|state| state.shown.get(&chosen).cloned())
            })?
            .ok_or_else(|| CmdError::user("That code lens is gone"))?;
        run(&core, &inv, shown).await
    })
}

impl Shown {
    /// A workspace lookup can move the buffer while we wait, even if both servers still run.
    async fn prepare(&self, core: &AsyncCx, cancel: &CancelToken) -> Result<Prepared, CmdError> {
        let prepared = attach::prepare(core, self.buffer, cancel).await?;
        if prepared.synced.connection != self.connection {
            return Err(CmdError::Cancelled);
        }
        Ok(prepared)
    }
}

const LENS_AT_POINT: &str = "lsp.code_lens_at_point";

fn at_view(ed: &Editor, view: ned_base::ViewId) -> Vec<(u64, String)> {
    let Some(view) = ed.views.get(view) else {
        return Vec::new();
    };
    let Some(buffer) = ed.buffers.get(view.buffer) else {
        return Vec::new();
    };
    let text = buffer.text();
    of_line(
        ed,
        view.buffer,
        text.line_of(view.sels.primary().head.min(text.len())),
    )
}

async fn at_point(core: &AsyncCx, inv: &Invocation) -> Result<u64, CmdError> {
    let mut found = core.read(|r| at_view(r.editor(), inv.view))?;
    crate::util::unique_labels(&mut found);
    match found.as_slice() {
        [] => Err(CmdError::user("No code lens on this line")),
        [(id, _)] => Ok(*id),
        [(first, default), ..] => {
            let titles: Arc<[Arc<str>]> = found.iter().map(|(_, t)| Arc::from(t.as_str())).collect();
            let spec = ArgSpec::Choose {
                prompt: Arc::from(format!("Run code lens (default {default}): ")),
                source: SourceSpec::Static(titles),
            };
            let picked = match prompt::ask_with_default(core, Asker::of(inv), &spec, default).await? {
                ArgValue::Text(picked) if picked.is_empty() => return Ok(*first),
                ArgValue::Text(picked) => picked,
                _ => return Err(CmdError::Quit),
            };
            found
                .iter()
                .find(|(_, t)| **t == *picked)
                .map(|(id, _)| *id)
                .ok_or_else(|| CmdError::user(format!("No code lens `{picked}'")))
        }
    }
}

async fn run(core: &AsyncCx, inv: &Invocation, shown: Shown) -> CmdResult {
    let prepared = shown.prepare(core, &inv.cancel).await?;
    let Shown { buffer, command, .. } = shown;
    if server_executes(prepared.server.capabilities().as_deref(), &command) {
        return execute(core, &prepared, command, inv).await;
    }
    match command.command.as_str() {
        "rust-analyzer.showReferences" | "editor.action.showReferences" => {
            let locations: Vec<Location> = command
                .arguments
                .as_ref()
                .and_then(|args| args.get(2))
                .and_then(|value| serde_json::from_value(value.clone()).ok())
                .unwrap_or_default();
            if locations.is_empty() {
                return Err(CmdError::user(format!("{}: nothing to show", command.title)));
            }
            let items = crate::definitions::items_of(core, &prepared, locations, &inv.cancel).await?;
            let title = crate::definitions::LookupKind::References.title();
            crate::definitions::present(core, inv, items, title).await
        }
        "rust-analyzer.runSingle" | "rust-analyzer.run" => {
            let runnable = core
                .read(|r| {
                    let ed = r.editor();
                    let value = command.arguments.as_ref()?.first()?;
                    let dir = &ed.buffers.get(buffer)?.dir;
                    command_line(value, prepared.server.root(), dir, |cwd| {
                        shell::kind(
                            ed,
                            &r.services().env,
                            buffer,
                            &wsl::job_dir(wsl::Feature::Compile, cwd),
                        )
                    })
                })?
                .ok_or_else(|| CmdError::user(format!("{}: no command line to run", command.title)))?;
            compile(core, inv, runnable).await
        }
        "rust-analyzer.debugSingle" => Err(CmdError::user(format!(
            "{}: ned has no debugger to run it",
            command.title
        ))),
        _ => execute(core, &prepared, command, inv).await,
    }
}

async fn execute(
    core: &AsyncCx,
    prepared: &Prepared,
    command: lsp_types::Command,
    inv: &Invocation,
) -> CmdResult {
    let _interrupt = core.keep_interruptible(&inv.cancel);
    let params = lsp_types::ExecuteCommandParams {
        command: command.command,
        arguments: command.arguments.unwrap_or_default(),
        work_done_progress_params: Default::default(),
    };
    let _command =
        core.update(|cx| crate::rename::executing(cx, inv, &prepared.server.connection_ended()))?;
    prepared
        .server
        .request_on::<req::ExecuteCommand>(prepared.synced.connection, params, &inv.cancel)
        .await
        .map(drop)
        .map_err(|err| lsp_error(&err))
}

#[derive(Debug, PartialEq, Eq)]
struct Runnable {
    command: String,
    cwd: PathBuf,
}

/// Resolve the working directory on the server's host before picking the shell that reads the arguments.
fn command_line(
    value: &serde_json::Value,
    root: &Path,
    buffer_dir: &Path,
    shell: impl FnOnce(&Path) -> ShellKind,
) -> Option<Runnable> {
    let args = value.get("args")?;
    let cwd = ["cwd", "workspaceRoot"]
        .iter()
        .find_map(|key| args.get(key).and_then(serde_json::Value::as_str))
        .map(|dir| {
            HostUris::of(root)
                .and_then(|host| host.client_path(dir))
                .unwrap_or_else(|| dir.to_owned())
        })
        .map_or_else(|| buffer_dir.to_owned(), PathBuf::from);
    let kind = shell(&cwd);
    let quoted = |word: &str| kind.quote(word);
    let strings = |key: &str| -> Vec<String> {
        args.get(key)
            .and_then(serde_json::Value::as_array)
            .map(|a| a.iter().filter_map(|s| s.as_str().map(quoted)).collect())
            .unwrap_or_default()
    };
    let mut words = match value.get("kind").and_then(serde_json::Value::as_str) {
        Some("cargo") => {
            let cargo = args
                .get("overrideCargo")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("cargo");
            let mut words = vec![kind.command_word(cargo)];
            words.extend(strings("cargoArgs"));
            let rest = strings("executableArgs");
            if !rest.is_empty() {
                words.push("--".to_owned());
                words.extend(rest);
            }
            words
        }
        Some("shell") => {
            let mut words = vec![kind.command_word(args.get("program")?.as_str()?)];
            words.extend(strings("args"));
            words
        }
        _ => return None,
    };
    words.retain(|w| !w.is_empty());
    Some(Runnable {
        command: words.join(" "),
        cwd,
    })
}

async fn compile(core: &AsyncCx, inv: &Invocation, runnable: Runnable) -> CmdResult {
    let id = core
        .read(|r| r.editor().reg.commands.id("compile.project"))?
        .ok_or_else(|| CmdError::user("compile.project is not available"))?;
    let spec = BTreeMap::from([(Arc::from("command"), Value::Str(runnable.command.into()))]);
    let args = Args(smallvec![
        ArgValue::Value(Value::Map(Rc::new(spec))),
        ArgValue::Path(runnable.cwd)
    ]);
    // A prefix on the lens must not redirect the build to a terminal.
    let inv = Invocation {
        prefix: Prefix::None,
        ..inv.clone()
    };
    run_nested(core, &inv, id, inv.origin, Some(args)).await
}

fn apply_enable(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if args.first().and_then(Value::as_bool).unwrap_or(false) {
        let buffers: Vec<BufferId> = cx.editor().buffers.iter().map(|(b, _)| b).collect();
        for b in buffers {
            track(cx, b);
        }
    } else {
        let ed = cx.editor();
        let tracked: Vec<BufferId> = lenses(ed).buffers.keys().copied().collect();
        for b in tracked {
            untrack(ed, b);
        }
    }
    Ok(Value::Nil)
}

fn on_attached(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(b) = event_buffer(args)
        && enabled(cx.editor())
    {
        track(cx, b);
    }
    Ok(Value::Nil)
}

fn on_detached(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(b) = event_buffer(args) {
        untrack(cx.editor(), b);
    }
    Ok(Value::Nil)
}

/// A pending request will check the visible lines again in `landed`.
fn on_scrolled(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let Some(b) = event_buffer(args) else {
        return Ok(Value::Nil);
    };
    let Some(tracked) = lenses(cx.editor()).buffers.get(&b) else {
        return Ok(Value::Nil);
    };
    match (&tracked.held, &tracked.pending) {
        (_, Some(_)) => {}
        (None, None) => refresh(cx, b),
        (Some(_), None) => resolve_shown(cx, b),
    }
    Ok(Value::Nil)
}

fn resolve_shown(cx: &mut Cx<'_>, b: BufferId) {
    let ed = cx.editor();
    let lines = visible_lines(ed, b);
    let Some(tracked) = ed.ext.get::<Lenses>().and_then(|s| s.buffers.get(&b)) else {
        return;
    };
    let Some(held) = tracked.held.as_ref() else {
        return;
    };
    let waiting = |r: &Range<u32>| {
        held.lenses
            .iter()
            .any(|lens| lens.command.is_none() && r.contains(&lens.range.start.line))
    };
    if tracked.pending.is_some() || attach::synced(ed, b) != Some(&held.synced) || !lines.iter().any(waiting)
    {
        return;
    }
    let held = held.clone();
    let Some(server) = attach::server_for(ed, b).filter(|server| offered(server) == Some(true)) else {
        return;
    };
    let Some(cancel) = begin(ed, b) else {
        return;
    };
    cx.spawn(TaskScope::Detached, "lsp.code_lens_resolve", move |core| {
        Box::pin(async move {
            let held = resolved(&server, held, &lines, &cancel).await;
            if cancel.is_cancelled() {
                return;
            }
            let _ = core.update(|cx| landed(cx, b, &cancel, held));
        })
    });
}

/// The server can be ready before its start event reaches the core.
pub(crate) fn server_started(cx: &mut Cx<'_>, server: &ServerHandle, generation: u64) {
    if !enabled(cx.editor()) {
        return;
    }
    for b in attach::buffers_of(cx.editor(), server) {
        let asked = lenses(cx.editor())
            .buffers
            .get(&b)
            .is_some_and(|tracked| tracked.generation == Some(generation));
        if !asked {
            refresh(cx, b);
        }
    }
}

pub(crate) fn server_refreshed(cx: &mut Cx<'_>, server: &ServerHandle) {
    if !enabled(cx.editor()) {
        return;
    }
    for b in attach::buffers_of(cx.editor(), server) {
        refresh(cx, b);
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    let palette = |name: &str| Some(ColorRef::Palette(Arc::from(name)));
    reg.face(
        FACE,
        FaceSpec {
            fg: palette("fg-dim"),
            ..FaceSpec::default()
        },
    );
    decor::namespace(reg.editor(), NAMESPACE);
    let unit = reg.unit();
    reg.extension(Lenses {
        unit,
        ..Lenses::default()
    });
    attach::on_attachment(reg, on_attached, on_detached);
    ned_core::keymap::map::define_predicate(
        reg,
        LENS_AT_POINT,
        ned_core::keymap::map::Predicate::Key(|ctx| {
            ctx.view()
                .is_some_and(|view| !at_view(ctx.editor(), view).is_empty())
        }),
    )?;
    reg.command(CommandDef::at(
        StaticPlace::States(&[LENS_AT_POINT]),
        RUN,
        "In a buffer showing code lenses (`lsp.code_lens`): run a lens of point's line, asking which of \
         several; a click on a lens's title runs that one.",
        Handler::Async(run_command),
    ))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_runnable_of_a_remote_workspace_runs_on_its_host() {
        let value = serde_json::json!({
            "kind": "cargo",
            "args": {"cwd": "/home/me/p", "cargoArgs": ["run"]},
        });
        let cwd = |root: &str| {
            command_line(&value, Path::new(root), Path::new("/other"), |_| ShellKind::Posix).map(|r| r.cwd)
        };
        for root in ["/home/me/p", "/ssh:h:/home/me/p"] {
            assert_eq!(cwd(root).as_deref(), Some(Path::new(root)));
        }
    }

    #[test]
    fn a_lens_waiting_for_lookup_cannot_move_to_another_live_server() {
        use std::cell::Cell;
        use std::rc::Rc;
        use std::time::Duration;

        use ned_app::headless::{Harness, HarnessOpts, ext};

        let mut h = Harness::new(HarnessOpts {
            files: vec![
                (".project".into(), String::new()),
                ("lib.rs".into(), "fn f() {}\n".into()),
                ("main.rs".into(), "fn main() {}\n".into()),
            ],
            services: ext::services("lsp"),
            ..HarnessOpts::default()
        })
        .unwrap();
        let Ok(Value::Str(path)) = ext::call(&mut h, "lsp", "server", Vec::new()) else {
            return;
        };
        let mut visit = |name: &str| {
            h.keys("C-x C-f");
            h.type_text(name);
            h.keys("RET");
            h.update(|cx| cx.editor().buffers.by_name(name).unwrap())
        };
        let lib = visit("lib.rs");
        let b = visit("main.rs");
        let root = h.path("");
        let done = Rc::new(Cell::new(false));
        let finished = Rc::clone(&done);
        let _ = h.run("lens.lookup", move |core| async move {
            let start = |items: &str| {
                core.update(|cx| {
                    attach::lsp(cx.editor());
                    let (c, _) = attach::offer(cx.editor(), b).unwrap();
                    let alternative =
                        attach::by_command(&[path.as_ref(), "--quiet", "--items", items], &c).unwrap();
                    attach::start_by_hand(cx, b, &c, alternative, root.clone()).unwrap()
                })
                .unwrap()
            };
            let old = start("1");
            let cancel = CancelToken::detached();
            let prepared = attach::prepare(&core, b, &cancel).await.unwrap();
            let other = attach::prepare(&core, lib, &cancel).await.unwrap();
            assert_eq!(other.server.id(), old.id());
            let shown = Shown {
                buffer: b,
                connection: prepared.synced.connection,
                command: lsp_types::Command {
                    title: "Run".into(),
                    command: "run".into(),
                    arguments: None,
                },
            };
            let probe = core.update(|cx| attach::Probe::begin(cx, b, None, true)).unwrap();
            let mut preparing = Box::pin(shown.prepare(&core, &cancel));
            assert!(futures_util::poll!(&mut preparing).is_pending());
            let new = start("2");
            assert_ne!(old.id(), new.id());
            drop(probe);
            assert!(matches!(preparing.await, Err(CmdError::Cancelled)));
            assert!(other.synced.is_open(&old));
            assert_eq!(old.phase(), ned_lsp::ServerPhase::Running);
            assert_eq!(new.phase(), ned_lsp::ServerPhase::Running);
            finished.set(true);
        });
        h.wait_for(|_| done.get(), Duration::from_secs(10)).unwrap();
    }
}
