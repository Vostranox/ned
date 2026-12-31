// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Manual server choices apply to the project's buffers until the server stops.

use std::borrow::Cow;
use std::future::Future;
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::{LocalBoxFuture, join_all};
use ned_base::{BufferId, ItemKey, ModeId, ViewId};
use ned_core::buffer::provider::{BufferProvider, Refresh};
use ned_core::buffer::{BufferKind, BufferSpec};
use ned_core::command::StaticPlace;
use ned_core::command::args::{ArgSpec, ArgValue, Args, Initial, SourceSpec, cancellable};
use ned_core::files::visit::abbreviate;
use ned_core::list::{self, Item, ItemKind, ListBehavior, Visit};
use ned_core::mode::{Detect, ModeDef, ModeKind, activate};
use ned_core::option::OptScope;
use ned_core::prompt::{self, Asker};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::view::{DisplayAction, DisplayParams, display_buffer};
use ned_core::{AsyncCx, CmdError, CmdResult, CommandDef, Cx, Editor, Handler, Invocation, TaskScope, Value};
use ned_lsp::{LspError, ServerHandle, ServerPhase, ServerSpec};
use ned_platform::RUNNING_ON_WINDOWS;
use ned_text::{HistoryPolicy, SelectionSet};
use smallvec::SmallVec;

use crate::attach::{self, Alternative, Candidate};
use crate::log_buffer;
use crate::util::replace_provider_text;

pub const LIST_BUFFER: &str = "lsp servers";

pub const LIST_MODE: &str = "language-server-list";

const LIST_KIND: &str = "lsp";

async fn start(core: AsyncCx, inv: Invocation) -> CmdResult {
    let (offer, current) = core.read(|r| {
        let ed = r.editor();
        (attach::offer(ed, inv.buffer), attach::server_for(ed, inv.buffer))
    })?;
    let (c, alternatives) = offer.ok_or_else(|| CmdError::user("[lsp] This buffer visits no file"))?;
    if let Some(current) = &current {
        let spec = ArgSpec::YesNo {
            prompt: Arc::from(format!(
                "[lsp] Shut down {} before starting another? ",
                current.name()
            )),
        };
        if !matches!(
            prompt::ask(&core, Asker::of(&inv), &spec, None).await?,
            ArgValue::Bool(true)
        ) {
            return Err(CmdError::user("[lsp] Connection attempt aborted"));
        }
    }
    // If the host can't be queried, still offer the first configured command.
    let probe = attach::installed(&core, &c.dir, alternatives.clone(), usize::MAX);
    let (installed, failure) = match lookup(&core, &inv, None, probe).await? {
        Ok(found) => (found, None),
        Err(error) => (Vec::new(), Some(error)),
    };
    let asks_line = inv.prefix.is_given() || installed.is_empty();
    let chosen = match installed.as_slice() {
        [only] if !asks_line => only.clone(),
        [_, _, ..] if !asks_line => choose(&core, &inv, &installed).await?,
        _ => {
            let guess = installed.first().or(alternatives.first());
            typed(&core, &inv, &c, guess, installed.is_empty(), failure).await?
        }
    };
    let name = Arc::clone(&chosen.spec.name);
    let root = lookup(
        &core,
        &inv,
        Some(Arc::clone(&name)),
        attach::workspace(&core, &c.dir, &chosen),
    )
    .await??;
    let project = abbreviate(&root);
    // Choose the new server before stopping the current one so cancelling leaves it running.
    let server = core.update(|cx| {
        let ed = cx.editor();
        let killed = || CmdError::user("[lsp] The buffer was killed");
        ed.buffers.get(inv.buffer).ok_or_else(killed)?;
        // The file may have been renamed during the prompts or lookups.
        let now = attach::offer(ed, inv.buffer).map(|(now, _)| now);
        let id = |server: &Option<ServerHandle>| server.as_ref().map(ServerHandle::id);
        let same_server = id(&attach::server_for(ed, inv.buffer)) == id(&current);
        let now = now
            .filter(|now| same_server && now.shares_lookup(&c))
            .ok_or(CmdError::Cancelled)?;
        if let Some(current) = &current {
            attach::stop(cx, current);
        }
        attach::start_by_hand(cx, inv.buffer, &now, chosen, root).ok_or_else(killed)
    })??;
    if let Err(err) = server.started(&inv.cancel).await {
        if matches!(err, LspError::Cancelled) {
            return Err(CmdError::Cancelled);
        }
        core.update(|cx| attach::stop(cx, &server))?;
        return Err(CmdError::user(format!("[lsp] {name} could not start: {err}")));
    }
    core.update(|cx| {
        cx.editor().message(format!(
            "[lsp] {name} now manages {} buffers in {project}",
            c.language
        ));
    })?;
    Ok(())
}

/// Keep the choice prompt out of the lookup's busy time.
async fn lookup<T>(
    core: &AsyncCx,
    inv: &Invocation,
    name: Option<Arc<str>>,
    probe: impl Future<Output = T>,
) -> Result<T, CmdError> {
    let b = inv.buffer;
    let lookup = core
        .update(|cx| {
            cx.editor().buffers.get(b)?;
            Some(attach::Probe::begin(cx, b, name, false))
        })?
        .ok_or_else(|| CmdError::user("[lsp] The buffer was killed"))?;
    let (result, _) = lookup.run(cancellable(&inv.cancel, probe)).await?;
    result
}

async fn choose(
    core: &AsyncCx,
    inv: &Invocation,
    installed: &[Alternative],
) -> Result<Alternative, CmdError> {
    let names: Arc<[Arc<str>]> = installed.iter().map(|a| Arc::clone(&a.spec.name)).collect();
    let default = names.first().cloned().ok_or(CmdError::Quit)?;
    let spec = ArgSpec::Choose {
        prompt: Arc::from(format!(
            "[lsp] More than one server executable available (default {default}): "
        )),
        source: SourceSpec::Static(names),
    };
    let picked = match prompt::ask_with_default(core, Asker::of(inv), &spec, &default).await? {
        ArgValue::Text(picked) if picked.is_empty() => default,
        ArgValue::Text(picked) => picked,
        _ => return Err(CmdError::Quit),
    };
    installed
        .iter()
        .find(|a| a.spec.name == picked)
        .cloned()
        .ok_or_else(|| CmdError::user(format!("[lsp] No server `{picked}'")))
}

fn lookup_message(
    mode: &str,
    guess: Option<&Alternative>,
    missing: bool,
    failure: Option<std::io::Error>,
) -> String {
    match (failure, guess) {
        (Some(error), _) => format!("[lsp] Server lookup failed: {error}. "),
        (_, None) => format!("[lsp] Couldn't guess a language server for `{mode}'; "),
        (_, Some(a)) if missing => format!(
            "[lsp] Can't find `{}' in PATH; ",
            a.spec.program.to_string_lossy()
        ),
        _ => String::new(),
    }
}

async fn typed(
    core: &AsyncCx,
    inv: &Invocation,
    c: &Candidate,
    guess: Option<&Alternative>,
    missing: bool,
    failure: Option<std::io::Error>,
) -> Result<Alternative, CmdError> {
    let why = lookup_message(&c.mode, guess, missing, failure);
    let spec = ArgSpec::Text {
        prompt: Arc::from(format!("{why}Enter program to execute: ")),
        history: Some(Arc::from("lsp-command")),
        initial: guess.map_or(Initial::Empty, |a| {
            Initial::Text(Arc::from(command_line(&a.spec, RUNNING_ON_WINDOWS)))
        }),
    };
    let line = match prompt::ask(core, Asker::of(inv), &spec, None).await? {
        ArgValue::Text(line) => line,
        _ => return Err(CmdError::Quit),
    };
    let words =
        command_words(&line, RUNNING_ON_WINDOWS).ok_or_else(|| CmdError::user("[lsp] Unbalanced quotes"))?;
    attach::by_command(&words, c).ok_or_else(|| CmdError::user("[lsp] No program to execute"))
}

fn command_line(spec: &ServerSpec, windows: bool) -> String {
    std::iter::once(&spec.program)
        .chain(&spec.args)
        .map(|word| quoted(&word.to_string_lossy(), windows))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The Windows C runtime only needs doubled backslashes before a double quote,
/// including the closing quote.
fn quoted(word: &str, windows: bool) -> String {
    let special = |ch: char| ch.is_whitespace() || ch == '"' || (matches!(ch, '\'' | '\\') && !windows);
    if !word.is_empty() && !word.contains(special) {
        return word.to_owned();
    }
    let mut out = String::from("\"");
    let mut backslashes = 0;
    for ch in word.chars() {
        match ch {
            '\\' if windows => backslashes += 1,
            '\\' => out.push_str("\\\\"),
            '"' => {
                out.extend(std::iter::repeat_n('\\', 2 * backslashes + 1));
                out.push('"');
                backslashes = 0;
            }
            other => {
                out.extend(std::iter::repeat_n('\\', backslashes));
                out.push(other);
                backslashes = 0;
            }
        }
    }
    out.extend(std::iter::repeat_n('\\', 2 * backslashes));
    out.push('"');
    out
}

/// On Windows, single quotes are literal (`C:\Users\O'Brien`). Backslashes in paths such as
/// `C:\tools\clangd.exe` and `\\server\share` are literal except before a double quote. As in the
/// C runtime, `2n` backslashes there give `n` backslashes and a grouping quote, while `2n + 1`
/// give `n` backslashes and a literal quote.
fn command_words(line: &str, windows: bool) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            ch if ch.is_whitespace() => words.extend(word.take()),
            '\\' => {
                let escaped = backslashed(&mut chars, windows)?;
                word.get_or_insert_default().push_str(&escaped);
            }
            '"' | '\'' if ch == '"' || !windows => {
                let group = word.get_or_insert_default();
                loop {
                    match chars.next()? {
                        close if close == ch => break,
                        '\\' if ch == '"' => group.push_str(&backslashed(&mut chars, windows)?),
                        other => group.push(other),
                    }
                }
            }
            other => word.get_or_insert_default().push(other),
        }
    }
    words.extend(word);
    Some(words)
}

/// `command_words` has already consumed the first backslash.
fn backslashed(chars: &mut std::iter::Peekable<std::str::Chars<'_>>, windows: bool) -> Option<String> {
    if !windows {
        return chars.next().map(String::from);
    }
    let mut run = 1;
    while chars.next_if_eq(&'\\').is_some() {
        run += 1;
    }
    if chars.peek() != Some(&'"') {
        return Some("\\".repeat(run));
    }
    let mut out = "\\".repeat(run / 2);
    if run % 2 == 1 {
        out.push(chars.next()?);
    }
    Some(out)
}

async fn stop(core: AsyncCx, inv: Invocation) -> CmdResult {
    let server = match core.read(|r| attach::server_for(r.editor(), inv.buffer))? {
        Some(server) => server,
        None if core.update(|cx| attach::stop_buffer(cx, inv.buffer))? => {
            core.update(|cx| cx.editor().message("[lsp] Stopped looking for a language server"))?;
            return Ok(());
        }
        None => pick(&core, &inv, "[lsp] Stop which server").await?,
    };
    core.update(|cx| stop_server(cx, &server))?;
    Ok(())
}

async fn pick(core: &AsyncCx, inv: &Invocation, question: &str) -> Result<ServerHandle, CmdError> {
    let servers: Vec<ServerHandle> = core
        .read(|r| listed(r.editor()))?
        .into_iter()
        .map(|(s, _)| s)
        .collect();
    let mut rows: Vec<_> = servers
        .iter()
        .map(|s| (s.id(), format!("{} {}", s.name(), abbreviate(s.root()))))
        .collect();
    crate::util::unique_labels(&mut rows);
    let labels: Arc<[Arc<str>]> = rows.into_iter().map(|(_, label)| Arc::from(label)).collect();
    let default = labels
        .first()
        .cloned()
        .ok_or_else(|| CmdError::user("[lsp] No language server runs"))?;
    let spec = ArgSpec::Choose {
        prompt: Arc::from(format!("{question} (default {default}): ")),
        source: SourceSpec::Static(Arc::clone(&labels)),
    };
    let picked = match prompt::ask_with_default(core, Asker::of(inv), &spec, &default).await? {
        ArgValue::Text(picked) if picked.is_empty() => default,
        ArgValue::Text(picked) => picked,
        _ => return Err(CmdError::Quit),
    };
    labels
        .iter()
        .position(|label| *label == picked)
        .and_then(|at| servers.into_iter().nth(at))
        .ok_or_else(|| CmdError::user(format!("[lsp] No server `{picked}'")))
}

fn stop_server(cx: &mut Cx<'_>, server: &ServerHandle) {
    attach::stop(cx, server);
    cx.editor().message(format!(
        "[lsp] Stopping {} for {}",
        server.name(),
        abbreviate(server.root())
    ));
    relist_when_down(cx, vec![server.clone()]);
}

fn stop_all(cx: &mut Cx<'_>, _inv: &Invocation, _args: &Args) -> CmdResult {
    let servers: Vec<ServerHandle> = listed(cx.editor()).into_iter().map(|(s, _)| s).collect();
    attach::detach_all(cx);
    let said = match servers.len() {
        0 => "[lsp] No language server runs".to_owned(),
        1 => "[lsp] Stopping 1 server".to_owned(),
        n => format!("[lsp] Stopping {n} servers"),
    };
    cx.editor().message(said);
    relist_when_down(cx, servers);
    Ok(())
}

async fn enable(core: AsyncCx, inv: Invocation) -> CmdResult {
    let before: Vec<u64> = core.read(|r| managing(r.editor()).iter().map(ServerHandle::id).collect())?;
    set_enable(&core, true).await?;
    // The applier checks open buffers when the option turns on. If it's already on, buffers whose
    // server stopped still need another lookup.
    core.update(attach::reconsider_all)?;
    attach::looked_up(&core, &inv.cancel).await?;
    core.update(|cx| {
        let managing = managing(cx.editor());
        let mut started: Vec<&str> = Vec::new();
        let fresh = managing.iter().filter(|s| !before.contains(&s.id()));
        for name in fresh.map(ServerHandle::name) {
            if !started.contains(&name) {
                started.push(name);
            }
        }
        let said = if started.is_empty() {
            "LSP on: no new server started".to_owned()
        } else {
            format!("LSP on: started {}", started.join(", "))
        };
        cx.editor().message(said);
    })?;
    Ok(())
}

async fn disable(core: AsyncCx) -> CmdResult {
    let servers: Vec<ServerHandle> = core
        .read(|r| listed(r.editor()))?
        .into_iter()
        .map(|(s, _)| s)
        .collect();
    set_enable(&core, false).await?;
    core.update(|cx| {
        // The applier stops every server when the option turns off. If it's already off, servers
        // started by hand still need to stop.
        attach::detach_all(cx);
        let said = match servers.len() {
            0 => "LSP off: no server ran".to_owned(),
            1 => "LSP off: stopped 1 server".to_owned(),
            n => format!("LSP off: stopped {n} servers"),
        };
        cx.editor().message(said);
        relist_when_down(cx, servers);
    })?;
    Ok(())
}

async fn set_enable(core: &AsyncCx, on: bool) -> CmdResult {
    let id = core
        .read(|r| r.editor().reg.options.id(attach::ENABLE.name))?
        .ok_or_else(|| CmdError::user("[lsp] lsp.enable is not defined"))?;
    core.set_option(id, OptScope::Global, Value::Bool(on))
        .await
        .map_err(|err| CmdError::user(err.to_string()))
}

fn managing(ed: &Editor) -> Vec<ServerHandle> {
    attach::servers(ed)
        .into_iter()
        .filter(|server| !attach::buffers_of(ed, server).is_empty())
        .collect()
}

fn relist_when_down(cx: &mut Cx<'_>, servers: Vec<ServerHandle>) {
    let Some(buf) = cx.editor().singleton(LIST_KIND) else {
        return;
    };
    relist(cx, buf);
    cx.spawn(TaskScope::Detached, "lsp.list", move |core| {
        Box::pin(async move {
            join_all(servers.iter().map(ServerHandle::stopped)).await;
            let _ = core.update(|cx| relist(cx, buf));
        })
    });
}

fn relist(cx: &mut Cx<'_>, buf: BufferId) {
    if cx.editor().buffers.get(buf).is_some()
        && let Err(err) = render(cx, buf)
    {
        tracing::warn!(target: "ned_code", %err, "listing the language servers");
    }
}

fn listed(ed: &Editor) -> Vec<(ServerHandle, usize)> {
    attach::servers(ed)
        .into_iter()
        .map(|server| {
            let buffers = attach::buffers_of(ed, &server).len();
            (server, buffers)
        })
        .filter(|(server, buffers)| match server.phase() {
            ServerPhase::Stopped => false,
            ServerPhase::Failed => *buffers > 0,
            _ => true,
        })
        .collect()
}

pub(crate) fn phase_word(phase: ServerPhase) -> &'static str {
    match phase {
        ServerPhase::Starting => "starting",
        ServerPhase::Initializing => "initializing",
        ServerPhase::Running => "running",
        ServerPhase::Restarting => "restarting",
        ServerPhase::ShuttingDown => "shutting down",
        ServerPhase::Stopped => "stopped",
        ServerPhase::Failed => "failed",
    }
}

fn row(name: &str, buffers: &str, status: &str, project: &str) -> String {
    format!("{name:<20} {buffers:>7}  {status:<13}  {project}\n")
}

fn titles() -> String {
    row("SERVER", "BUFFERS", "STATUS", "PROJECT")
}

fn render(cx: &mut Cx<'_>, buf: BufferId) -> CmdResult {
    let ed = cx.editor();
    ed.flush(buf);
    let servers = listed(ed);
    let last = u32::try_from(servers.len()).unwrap_or(u32::MAX);
    let points = ed
        .views
        .iter()
        .filter(|(_, view)| view.buffer == buf)
        .filter_map(|(id, view)| {
            let line = ed.buffers.get(buf)?.text().line_of(view.sels.primary().head);
            let row = server_at(ed, id, buf)
                .and_then(|old| servers.iter().position(|(s, _)| s.id() == old.id()))
                .map_or_else(|| line.max(1).min(last), |i| i as u32 + 1);
            Some((id, row))
        })
        .collect();
    let mut text = titles();
    let mut items = Vec::new();
    for (server, buffers) in servers {
        let start = text.len();
        text.push_str(&row(
            server.name(),
            &buffers.to_string(),
            phase_word(server.phase()),
            &abbreviate(server.root()),
        ));
        let item = Item::new(ItemKind::Entry).with_payload(Arc::new(server));
        items.push((start..text.len() - 1, item));
    }
    // A failed lookup or a missing program on the target host leaves no server for the row to act on.
    for (missing, buffers) in attach::missing_all(ed) {
        text.push_str(&row(
            &missing.programs.join(", "),
            &buffers.to_string(),
            missing.lookup_error.as_deref().unwrap_or("not installed"),
            &missing.place,
        ));
    }
    replace_provider_text(cx, buf, &text)?;
    let ed = cx.editor();
    crate::diagnostics_ui::list::keep_rows(ed, buf, points);
    let buffer = ed
        .buffers
        .get_mut(buf)
        .ok_or_else(|| CmdError::user("The server list was killed"))?;
    buffer.items.replace_all(items);
    Ok(())
}

struct ListProvider;

impl BufferProvider for ListProvider {
    fn refresh(
        &self,
        cx: AsyncCx,
        buf: BufferId,
        _why: Refresh,
    ) -> LocalBoxFuture<'static, Result<(), CmdError>> {
        Box::pin(async move { cx.update(|cx| render(cx, buf))? })
    }

    fn describe(&self) -> Cow<'static, str> {
        Cow::Borrowed("the language servers")
    }
}

struct ServersBehavior;

impl ListBehavior for ServersBehavior {
    fn visit(
        &self,
        cx: AsyncCx,
        buf: BufferId,
        item: ItemKey,
        how: Visit,
    ) -> LocalBoxFuture<'static, CmdResult> {
        Box::pin(async move {
            cx.update(|cx| {
                let server = item_server(cx.editor(), buf, item).ok_or_else(no_server_here)?;
                let log = log_buffer::log_buffer(cx, &server)?;
                let view = list::target::show(cx, log, how)?;
                let ed = cx.editor();
                let end = ed.buffers.get(log).map_or(0, |b| b.text().len());
                if let Some(v) = ed.views.get_mut(view) {
                    v.sels = SelectionSet::new(end);
                }
                Ok(())
            })?
        })
    }
}

fn no_server_here() -> CmdError {
    CmdError::user("No server on this line")
}

fn item_server(ed: &Editor, buf: BufferId, item: ItemKey) -> Option<ServerHandle> {
    let item = ed.buffers.get(buf)?.items.get(item)?;
    item.payload.as_ref()?.downcast_ref::<ServerHandle>().cloned()
}

fn server_at(ed: &Editor, view: ViewId, buf: BufferId) -> Option<ServerHandle> {
    let head = ed.views.get(view)?.sels.primary().head;
    let item = ed.buffers.get(buf)?.items.at(head)?;
    item_server(ed, buf, item)
}

fn list_buffer(cx: &mut Cx<'_>) -> Result<BufferId, CmdError> {
    let ed = cx.editor();
    if let Some(b) = ed.singleton(LIST_KIND) {
        return Ok(b);
    }
    let b = ed.create_singleton(BufferSpec {
        history: HistoryPolicy::None,
        ..BufferSpec::new(LIST_BUFFER, BufferKind::Special).tool(LIST_KIND)
    });
    if let Some(buffer) = ed.buffers.get_mut(b) {
        buffer.provider = Some(Rc::new(ListProvider));
    }
    let mode = ned_core::mode::named(ed, LIST_MODE)
        .ok_or_else(|| CmdError::user("The language-server-list mode is not defined"))?;
    activate::set_major(cx, b, mode)?;
    Ok(b)
}

fn show_list(cx: &mut Cx<'_>, _inv: &Invocation, _args: &Args) -> CmdResult {
    let b = list_buffer(cx)?;
    render(cx, b)?;
    let params = DisplayParams {
        select: true,
        ..DisplayParams::PLAIN
    };
    let view = display_buffer(cx, b, DisplayAction::Other, params)
        .ok_or_else(|| CmdError::user("No window to show the language servers in"))?;
    let ed = cx.editor();
    let first = titles()
        .len()
        .min(ed.buffers.get(b).map_or(0, |b| b.text().len()));
    if let Some(v) = ed.views.get_mut(view) {
        v.sels = SelectionSet::new(first);
    }
    Ok(())
}

fn list_stop(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    cx.editor().flush(inv.buffer);
    let server = server_at(cx.editor(), inv.view, inv.buffer).ok_or_else(no_server_here)?;
    stop_server(cx, &server);
    Ok(())
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    ned_core::session::restore::register_singleton(reg, LIST_KIND);
    let list_mode = ned_core::mode::named(reg.editor(), "list")
        .ok_or_else(|| RegisterError::Invalid(Arc::from("the list mode is not defined")))?;
    let owner = reg.unit();
    let mode: ModeId = reg.mode(ModeDef {
        id: ModeId(0),
        name: Arc::from(LIST_MODE),
        kind: ModeKind::Major,
        parent: Some(list_mode),
        extra_parents: SmallVec::new(),
        lighter: Some(Arc::from("LSP servers")),
        keymap: ned_base::KeymapId(0),
        options: Vec::new(),
        detect: Detect::default(),
        language: None,
        initial_state: None,
        setup: None,
        teardown: None,
        globalize: None,
        owner,
        doc: Arc::from("The language servers that run (`lsp servers`)."),
    })?;
    list::define_behavior(reg, mode, Rc::new(ServersBehavior));
    reg.command(CommandDef::anywhere(
        "lsp.start",
        "Start the language server of this buffer's project now, even with lsp.enable off. The mode line spins until the server is ready.",
        Handler::Async(|core, inv, _args| Box::pin(start(core, inv))),
    ))?;
    reg.command(CommandDef::anywhere(
        "lsp.stop",
        "Stop this buffer's language server or its lookup. Outside a managed buffer, choose a server to stop.",
        Handler::Async(|core, inv, _args| Box::pin(stop(core, inv))),
    ))?;
    reg.command(CommandDef::anywhere(
        "lsp.stop_all",
        "Stop every language server.",
        Handler::Sync(stop_all),
    ))?;
    reg.command(CommandDef::anywhere(
        "lsp.enable",
        "Turn language servers on: set lsp.enable on and start the servers of the open buffers.",
        Handler::Async(|core, inv, _args| Box::pin(enable(core, inv))),
    ))?;
    reg.command(CommandDef::anywhere(
        "lsp.disable",
        "Turn language servers off: set lsp.enable off and stop every server, as lsp.stop_all does.",
        Handler::Async(|core, _inv, _args| Box::pin(disable(core))),
    ))?;
    reg.command(CommandDef::anywhere(
        "lsp.list",
        "List the language servers that run, and those open buffers lack because they are not installed.",
        Handler::Sync(show_list),
    ))?;
    reg.command(CommandDef::at(
        StaticPlace::Modes(&["language-server-list"]),
        "lsp.list_stop",
        "In the language server list (`lsp.list`): stop the server on this line.",
        Handler::Sync(list_stop),
    ))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_command_lines_keep_their_backslashes() {
        let words = |line| command_words(line, true).expect("balanced");
        assert_eq!(
            words(r"C:\tools\ned-test-lsp.exe --encoding utf-32"),
            [r"C:\tools\ned-test-lsp.exe", "--encoding", "utf-32"]
        );
        assert_eq!(words(r"\\server\share\x.exe"), [r"\\server\share\x.exe"]);
        assert_eq!(
            words(r#""C:\Program Files\x" a\"b"#),
            [r"C:\Program Files\x", r#"a"b"#]
        );
        assert_eq!(
            command_words(r#""C:\x\" y"#, true),
            None,
            r#"`\"` is a quote: the group never closes"#
        );
        assert_eq!(words(r"C:\Users\O'Brien\x.exe"), [r"C:\Users\O'Brien\x.exe"]);
        let spec = ServerSpec::new(r"C:\Program Files\x\").with_args([r"C:\a b\", "say \"hi\"", r"C:\plain"]);
        let line = command_line(&spec, true);
        assert_eq!(line, r#""C:\Program Files\x\\" "C:\a b\\" "say \"hi\"" C:\plain"#);
        assert_eq!(
            words(&line),
            [r"C:\Program Files\x\", r"C:\a b\", "say \"hi\"", r"C:\plain"]
        );
    }
}
