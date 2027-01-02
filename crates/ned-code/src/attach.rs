// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Attach file buffers to language servers shared by workspace root and configuration.
//! Batch edits against the text the server has. Flush before requests and saves, and reopen
//! each document on a new connection.

use std::borrow::Cow;
use std::collections::{BTreeMap, VecDeque};
use std::ffi::{OsStr, OsString};
use std::future::Future;
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::future::BoxFuture;
use ned_base::{
    BufferId, CancelToken, ColumnUnit, FrameId, Pos, Prio, ServerId, SubId, TimerId, UnitId, Version,
};
use ned_core::buffer::{BufferFlags, Role};
use ned_core::command::args::{Args, cancellable};
use ned_core::diagnostics::map::{self, claim};
use ned_core::diagnostics::{DiagSource, LspReport, ServerLookup};
use ned_core::event::bus::{Scope, SubOptions, subscribe_with};
use ned_core::event::kinds::EventKind;
use ned_core::files::visit::{RENAMED, VISITED};
use ned_core::list::LocPos;
use ned_core::mode::def::derived_p;
use ned_core::option::opt;
use ned_core::project::ask::{self, Ready, Use};
use ned_core::project::config::{self, LOADED_EVENT, Table};
use ned_core::project::root::{cached_root, find_root, marked_root};
use ned_core::project::trust::Changed;
use ned_core::redisplay::modeline::WorkerActivity;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::syntax::languages::language_def;
use ned_core::{AsyncCx, Callback, CmdError, CmdResult, CommandDef, Cx, Editor, Handler, Invocation, Value};
use ned_lsp::lsp_types::{
    self, ApplyWorkspaceEditParams, ApplyWorkspaceEditResponse, Position, ShowDocumentParams,
    ShowDocumentResult,
};
use ned_lsp::{
    ClientDelegate, DocSync, LspConfig, LspError, LspService, PositionEncoding, ProgressKind, Registry,
    ServerEvent, ServerHandle, ServerPhase, ServerSpec, SyncBatch, Uri,
};
use ned_platform::dirs::Dirs;
use ned_platform::fs::ssh::RemoteName;
use ned_proc::ChildContext;
use ned_text::Text;
use rustc_hash::{FxHashMap, FxHashSet};
use slotmap::SlotMap;
use smallvec::SmallVec;
use tokio::sync::Notify;

use crate::semantic;
use crate::util::{Hook, event_buffer, subscription, trust_command};

const DEBOUNCE: Duration = Duration::from_millis(500);

/// Keep a workspace server warm across a quick close and reopen.
const SERVER_IDLE: Duration = Duration::from_secs(2);

/// About four seconds of typing at the debounce rate for mapping late diagnostics.
const SYNCED_KEPT: usize = 8;

pub const ATTACHED: &str = "lsp.attached";

pub const DETACHED: &str = "lsp.detached";

ned_core::declare_options! {
    /// Whether to start a file's language server when visiting it. The mode line spins during lookup
    /// and names the server until it is ready. Turning this off shuts every server down.
    /// `lsp.start` starts a buffer's server by hand. `\[lsp.enable]` and `lsp.disable` set it for the session.
    pub ENABLE: bool = "lsp.enable", default false, scopes GLOBAL, flags PERSIST, apply apply_enable;
    /// How many milliseconds to wait for a language server request.
    /// On timeout `\[symbol.definition]` tries the symbol index. Use `\[keyboard.quit_dwim]` to cancel sooner.
    pub REQUEST_TIMEOUT_MS: u64 = "lsp.request_timeout_ms", default 3000, scopes GLOBAL, flags PERSIST,
        apply apply_request_timeout;
    /// The language server of a major mode or a language, by its name, in place of ned's built-in servers for
    /// it. Each entry is a list: the program, then its arguments (flags), as in
    /// `cpp = { "/opt/llvm/bin/clangd", "--header-insertion=never", "--completion-style=detailed" }`. The
    /// program is a path, where `~` is your home directory, or a name looked up in `PATH`,
    /// `env.path_prepend` included. The built-in ones are `rust-analyzer` for `rust`, `clangd
    /// --header-insertion=never --completion-style=detailed` for `c` and `cpp`, …; a clangd of your own wants
    /// `--completion-style=detailed` for one completion per overload. A server's settings, which are not
    /// flags (rust-analyzer's `check.command`), go in `ned.lsp.register`'s `settings`. A mode's entry comes
    /// before its language's; a server `ned.lsp.register` registered comes first. Its root is the buffer's
    /// project root. A project's value applies to its buffers. Changes apply to new servers and to
    /// automatically started servers on `lsp.restart`.
    /// A server started with `lsp.start` keeps its command line on restart.
    pub SERVER_PROGRAMS: BTreeMap<Arc<str>, Vec<Arc<str>>> = "lsp.server_programs", default BTreeMap::new(),
        scopes GLOBAL | PROJECT,
        example BTreeMap::from([(
            Arc::from("cpp"),
            vec![
                Arc::from("/opt/llvm/bin/clangd"),
                Arc::from("--header-insertion=never"),
                Arc::from("--completion-style=detailed"),
            ],
        )]);
    /// Whether language-server completions insert as snippets, fields you `\<snippet-fields>\[snippet.next_field]` through (`snippetSupport`).
    /// On, servers are told they may send snippets, and a function's completion inserts its arguments as
    /// fields. Off by default, they are told not to, a function's completion inserts its name alone (`emplace_back`),
    /// as a server told of no snippets answers, and servers' own templates (`for`, `if`) are not offered.
    /// Turning it off takes effect at once. Turning it on reaches a server already running only through
    /// `lsp.restart`, which restarts it told of snippets; until then a project's buffers share that
    /// server, whatever their value (on for `cpp` alone, a clangd a `c` buffer started first keeps `c`'s
    /// value until `lsp.restart`). For one mode: `ned.mode.opt("cpp").lsp.snippets = true`.
    pub SNIPPETS: bool = "lsp.snippets", default false, scopes GLOBAL | MODE | PROJECT, flags PERSIST | SAFE,
        example true, apply crate::completion::apply_snippets;
    /// Whether a language server's semantic tokens refine syntax colours.
    /// On by default. A server can identify names such as functions declared through macros.
    /// Set `ned.opt.lsp.semantic_tokens = false` in init.lua to keep tree-sitter's colours alone.
    /// A `semantic_tokens` boolean in `ned.lsp.register` overrides this setting for that server.
    pub SEMANTIC_TOKENS: bool = "lsp.semantic_tokens", default true, scopes GLOBAL, flags PERSIST,
        apply semantic::apply_enable;
}

#[derive(Clone, Debug)]
pub(crate) struct UserServer {
    pub(crate) name: Arc<str>,
    pub(crate) modes: Vec<Arc<str>>,
    pub(crate) spec: Arc<ServerSpec>,
    pub(crate) root_markers: Vec<Arc<str>>,
}

/// Which positions we can associate with the text held by a server.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Revision {
    /// Both the protocol version and the buffer revision identify the text.
    Numbered,
    /// A save replaced the server text without assigning a protocol version.
    Unnumbered,
    /// The save changed lines or columns without a corresponding buffer revision.
    Unmapped,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Synced {
    pub(crate) connection: (u64, u64),
    pub(crate) uri: Uri,
    /// The last protocol version sent.
    pub(crate) sent: i32,
    pub(crate) revision: Revision,
    pub(crate) version: Version,
    pub(crate) text: Text,
}

impl Synced {
    fn open(
        server: &ServerHandle,
        uri: Uri,
        language: &str,
        sent: i32,
        version: Version,
        text: Text,
    ) -> Self {
        let connection = server.did_open(uri.clone(), language, sent, text.clone());
        Self {
            connection,
            uri,
            sent,
            revision: Revision::Numbered,
            version,
            text,
        }
    }

    /// The change log addresses only revisions that actually appeared in the buffer.
    pub(crate) fn buffer_version(&self) -> Option<Version> {
        (self.revision != Revision::Unmapped).then_some(self.version)
    }

    pub(crate) fn is_open(&self, server: &ServerHandle) -> bool {
        server.open_connection(&self.uri) == Some(self.connection)
    }
}

/// The version written to disk and the text of that write, even if the buffer changed meanwhile.
struct Saved {
    version: Version,
    disk: Text,
    /// Same line and column positions as the server, with the draft's byte offsets.
    source: Option<Text>,
}

struct Doc {
    serial: u64,
    current: Synced,
    /// Earlier versions sent on this connection, oldest first.
    older: VecDeque<Synced>,
    /// The buffer version the recorded changes lead to, and its text.
    version: Version,
    text: Text,
    sync: DocSync,
    /// Send the whole text if the encoding was unknown or the change log no longer covers the edit.
    whole: bool,
    /// The newest text accepted for each kind of [`Report`].
    reported: [i32; 3],
    timer: Option<TimerId>,
    /// A save during startup must wait for the server to negotiate sync and open the document.
    unsent_save: Option<Saved>,
}

impl Doc {
    fn texts(&self) -> impl DoubleEndedIterator<Item = &Synced> {
        self.older.iter().chain([&self.current])
    }
}

pub(crate) struct Attached {
    pub(crate) server: ServerHandle,
    language_id: Arc<str>,
    doc: Doc,
    pub(crate) tokens: Option<semantic::Tracked>,
    subs: SmallVec<[SubId; 4]>,
}

#[derive(Default)]
pub(crate) struct Lsp {
    service: Option<LspService>,
    lua_libraries: Vec<PathBuf>,
    /// Automatic attachment stays at its previous setting until the configuration finishes reloading.
    auto_attach: bool,
    registry: Registry,
    /// The user's servers, the latest registration first.
    user: Vec<UserServer>,
    manual: Vec<Manual>,
    attached: FxHashMap<BufferId, Attached>,
    opened: u64,
    by_uri: FxHashMap<Uri, BufferId>,
    shutdown_timers: FxHashMap<u64, (Instant, TimerId)>,
    /// A buffer can have several lookups. Only a visit's lookup blocks another visit's lookup.
    pending: FxHashMap<u64, PendingLookup>,
    next_lookup: u64,
    /// A late project.loaded must not undo an explicit stop. A fresh visit or start clears it.
    stopped: FxHashSet<BufferId>,
    /// Buffers waiting for project trust.
    asking: FxHashSet<BufferId>,
    /// Woken when a lookup or its trust question settles.
    idle: Rc<Notify>,
    ids: SlotMap<ServerId, ()>,
    by_handle: FxHashMap<u64, ServerId>,
    /// The feature's unit: the owner of the subscriptions made at run time.
    unit: UnitId,
    missing: FxHashMap<BufferId, Arc<Missing>>,
    /// Report a missing server only once per language and location.
    said: FxHashSet<(Arc<str>, String)>,
    /// Keep the save until the new document opens after a rename.
    saved_unopened: FxHashMap<BufferId, Saved>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Missing {
    pub(crate) language: Arc<str>,
    pub(crate) programs: Vec<String>,
    pub(crate) lookup_error: Option<String>,
    pub(crate) place: String,
}

impl Missing {
    fn of(c: &Candidate, alternatives: &[Alternative]) -> Missing {
        let mut programs: Vec<String> = Vec::new();
        for a in alternatives {
            let program = a.spec.program.to_string_lossy().into_owned();
            if !programs.contains(&program) {
                programs.push(program);
            }
        }
        Missing {
            language: Arc::clone(&c.language),
            programs,
            lookup_error: None,
            place: place_of(&c.dir),
        }
    }

    pub(crate) fn text(&self) -> String {
        if let Some(error) = &self.lookup_error {
            // The echo area and mode line expand `\[command]` to the current key.
            return format!(
                "[lsp] Lookup for {} {} failed: {error}; \\[lsp.retry_lookup] retries it, as the menu of a click \
                 on the bar's server mark does",
                self.language, self.place
            );
        }
        let place = if self.place == LOCAL {
            "on PATH"
        } else {
            "installed there"
        };
        let what = match self.programs.as_slice() {
            [one] => format!("{one} is not {place}"),
            many => format!("none of {} is {place}", many.join(", ")),
        };
        format!(
            "[lsp] No language server for {} {}: {what}",
            self.language, self.place
        )
    }
}

const LOCAL: &str = "on this machine";

fn place_of(dir: &Path) -> String {
    let job_dir = ned_platform::remote::wsl::job_dir(ned_platform::remote::wsl::Feature::Lsp, dir);
    let Some(name) = RemoteName::parse(&job_dir) else {
        return LOCAL.to_owned();
    };
    let hop = name.last_hop();
    if name.hops().len() == 1 && hop.method() == ned_platform::remote::wsl::WSL {
        format!("in WSL {}", hop.host())
    } else {
        format!("on {}", hop.label())
    }
}

pub(crate) fn missing_for(ed: &Editor, b: BufferId) -> Option<Arc<Missing>> {
    ed.ext.get::<Lsp>()?.missing.get(&b).cloned()
}

pub(crate) struct PendingLookup {
    buffer: BufferId,
    cancel: CancelToken,
    name: Option<Arc<str>>,
    visit: bool,
    /// The project or server choices changed during a visit's lookup.
    stale: bool,
    echo: Option<(FrameId, Arc<str>)>,
}

impl PendingLookup {
    pub(crate) fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    pub(crate) fn label(&self) -> String {
        self.name.as_ref().map_or_else(
            || "Looking for a language server".to_owned(),
            |name| format!("{name} starting"),
        )
    }
}

pub(crate) fn looking_up(ed: &Editor, b: BufferId) -> bool {
    ed.ext.get::<Lsp>().is_some_and(|state| looking_up_in(state, b))
}

fn looking_up_in(state: &Lsp, b: BufferId) -> bool {
    state.pending.values().any(|l| l.buffer == b) || state.asking.contains(&b)
}

pub(crate) fn lookup_for(ed: &Editor, b: BufferId) -> Option<&PendingLookup> {
    ed.ext
        .get::<Lsp>()?
        .pending
        .values()
        .filter(|l| l.buffer == b)
        .max_by_key(|l| l.name.is_some())
}

fn visit_lookup(state: &mut Lsp, b: BufferId) -> Option<&mut PendingLookup> {
    state.pending.values_mut().find(|l| l.visit && l.buffer == b)
}

fn no_visit_lookup(state: &Lsp) -> bool {
    !state.pending.values().any(|l| l.visit)
}

fn finish_lookup(ed: &mut Editor, id: u64) -> Option<bool> {
    let pending = lsp(ed).pending.remove(&id)?;
    pending.cancel.cancel();
    clear_wait(ed, pending.echo);
    settle(lsp(ed));
    Some(pending.stale)
}

fn clear_wait(ed: &mut Editor, shown: Option<(FrameId, Arc<str>)>) {
    if let Some((frame, echo)) = shown
        && let Some(frame) = ed.frames.get_mut(frame)
        && frame
            .echo
            .message
            .as_ref()
            .is_some_and(|shown| Arc::ptr_eq(shown, &echo))
    {
        frame.echo.message = None;
    }
}

pub(crate) struct Probe {
    core: AsyncCx,
    id: u64,
    cancel: CancelToken,
}

impl Probe {
    pub(crate) fn begin(cx: &mut Cx<'_>, buffer: BufferId, name: Option<Arc<str>>, visit: bool) -> Self {
        let state = lsp(cx.editor());
        state.next_lookup += 1;
        let id = state.next_lookup;
        let cancel = CancelToken::detached();
        state.pending.insert(
            id,
            PendingLookup {
                buffer,
                cancel: cancel.clone(),
                name,
                visit,
                stale: false,
                echo: None,
            },
        );
        Self {
            core: cx.core(),
            id,
            cancel,
        }
    }

    /// The boolean flags a stale lookup.
    pub(crate) async fn run<T>(self, work: impl Future<Output = T>) -> Result<(T, bool), CmdError> {
        let id = self.id;
        let wait = async {
            let mut work = std::pin::pin!(work);
            tokio::select! {
                biased;
                result = &mut work => return result,
                () = self.core.services().clock.sleep(Duration::from_millis(200)) => {}
            }
            let _ = self.core.update(|cx| announce_lookup(cx.editor(), id));
            work.await
        };
        tokio::select! {
            biased;
            () = self.cancel.cancelled() => Err(CmdError::Cancelled),
            result = wait => {
                self.cancel.check()?;
                let stale = self.core.update(|cx| finish_lookup(cx.editor(), id))?
                    .ok_or(CmdError::Cancelled)?;
                Ok((result, stale))
            }
        }
    }

    fn found(core: &AsyncCx, id: u64, name: &Arc<str>) {
        let _ = core.update(|cx| {
            if let Some(lookup) = lsp(cx.editor()).pending.get_mut(&id) {
                lookup.name = Some(Arc::clone(name));
            }
        });
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        if self.cancel.is_cancelled() {
            return;
        }
        let id = self.id;
        // A cancelled task can drop its probe while the editor is borrowed.
        self.core.services().core.apply("lsp.lookup_end", move |cx| {
            finish_lookup(cx.editor(), id);
        });
    }
}

/// A restart can trigger many lookups. Announce only the focused one, outside prompts.
fn announce_lookup(ed: &mut Editor, id: u64) {
    let Some(label) = lsp(ed).pending.get(&id).map(PendingLookup::label) else {
        return;
    };
    let b = lsp(ed).pending[&id].buffer;
    let Some(frame) = ed.focused_frame() else { return };
    let view = ed.focused_view(frame).and_then(|v| ed.views.get(v));
    if view.is_none_or(|v| v.buffer != b) || !ed.frames[frame].echo.prompts.is_empty() {
        return;
    }
    ed.message(format!(r"[lsp] {label} (\[lsp.stop] to cancel)"));
    let echo = ed.frames[frame].echo.message.clone();
    if let Some(pending) = lsp(ed).pending.get_mut(&id) {
        pending.echo = echo.map(|line| (frame, line));
    }
}

pub(crate) fn awaiting_trust(ed: &Editor, b: BufferId) -> bool {
    ed.ext.get::<Lsp>().is_some_and(|state| state.asking.contains(&b))
}

fn cancel_lookup(ed: &mut Editor, b: BufferId) -> bool {
    let asking = lsp(ed).asking.remove(&b);
    if asking {
        settle(lsp(ed));
    }
    let ids: Vec<u64> = lsp(ed)
        .pending
        .iter()
        .filter(|(_, l)| l.buffer == b)
        .map(|(&id, _)| id)
        .collect();
    let found = !ids.is_empty();
    for id in ids {
        finish_lookup(ed, id);
    }
    found || asking
}

pub(crate) fn missing_all(ed: &Editor) -> Vec<(Arc<Missing>, usize)> {
    let Some(lsp) = ed.ext.get::<Lsp>() else {
        return Vec::new();
    };
    let mut out: Vec<(Arc<Missing>, usize)> = Vec::new();
    let mut buffers: Vec<_> = lsp
        .missing
        .iter()
        .filter(|(b, _)| ed.buffers.get(**b).is_some() && !lsp.attached.contains_key(*b))
        .collect();
    buffers.sort_by_key(|(b, _)| **b);
    for (_, missing) in buffers {
        match out.iter_mut().find(|(m, _)| m == missing) {
            Some((_, count)) => *count += 1,
            None => out.push((Arc::clone(missing), 1)),
        }
    }
    out
}

fn report_missing(cx: &mut Cx<'_>, b: BufferId, missing: Missing) {
    let ed = cx.editor();
    let gone: Vec<BufferId> = ed.ext.get::<Lsp>().map_or_else(Vec::new, |state| {
        state
            .missing
            .keys()
            .copied()
            .filter(|kept| ed.buffers.get(*kept).is_none())
            .collect()
    });
    for b in gone {
        lsp(ed).missing.remove(&b);
    }
    let key = (Arc::clone(&missing.language), missing.place.clone());
    let text = missing.text();
    let state = lsp(ed);
    state.missing.insert(b, Arc::new(missing));
    if state.said.insert(key) {
        ed.message(text);
    }
}

pub(crate) fn lsp(ed: &mut Editor) -> &mut Lsp {
    ed.ext.get_or_default::<Lsp>()
}

pub fn server_for(ed: &Editor, buffer: BufferId) -> Option<ServerHandle> {
    let lsp = ed.ext.get::<Lsp>()?;
    lsp.attached.get(&buffer).map(|a| a.server.clone())
}

pub(crate) fn attached_mut(ed: &mut Editor, b: BufferId) -> Option<&mut Attached> {
    lsp(ed).attached.get_mut(&b)
}

pub(crate) fn started_service(ed: &Editor) -> Option<&LspService> {
    ed.ext.get::<Lsp>()?.service.as_ref()
}

pub(crate) fn servers(ed: &Editor) -> Vec<ServerHandle> {
    started_service(ed).map_or_else(Vec::new, LspService::servers)
}

pub(crate) fn buffer_of(ed: &Editor, uri: &Uri) -> Option<BufferId> {
    ed.ext.get::<Lsp>()?.by_uri.get(uri).copied()
}

pub(crate) fn buffers_of(ed: &Editor, server: &ServerHandle) -> Vec<BufferId> {
    documents_of(ed, server.id()).map(|(b, ..)| b).collect()
}

pub(crate) fn server_id(ed: &mut Editor, server: &ServerHandle) -> ServerId {
    let lsp = lsp(ed);
    let id = server.id();
    match lsp.by_handle.get(&id) {
        Some(key) => *key,
        None => {
            let key = lsp.ids.insert(());
            lsp.by_handle.insert(id, key);
            key
        }
    }
}

fn release_diagnostics(ed: &mut Editor, b: BufferId, id: ServerId) {
    ed.diagnostics.release(b);
    for report in [LspReport::Push, LspReport::Pull] {
        let source = DiagSource::Lsp(id, report);
        if ed.diagnostics.sources(b).any(|s| *s == source) {
            ed.diagnostics.replace(b, source, None, Vec::new());
        }
    }
}

pub(crate) fn synced(ed: &Editor, b: BufferId) -> Option<&Synced> {
    let a = ed.ext.get::<Lsp>()?.attached.get(&b)?;
    let current = &a.doc.current;
    (current.revision != Revision::Unmapped && current.is_open(&a.server)).then_some(current)
}

/// A push with no version or one above the last sent refers to the last text. An explicit
/// version that was discarded or no longer identifies one text has no safe placement.
fn kept<'a>(mut texts: impl DoubleEndedIterator<Item = &'a Synced>, sent: Option<i32>) -> Option<&'a Synced> {
    let last = texts.next_back()?;
    match sent {
        Some(n) if n < last.sent => texts
            .rev()
            .find(|s| s.sent == n && s.revision == Revision::Numbered),
        Some(n) if n == last.sent && last.revision != Revision::Numbered => None,
        _ if last.revision == Revision::Unmapped => None,
        _ => Some(last),
    }
}

pub(crate) fn pushed(
    ed: &Editor,
    server: &ServerHandle,
    uri: &Uri,
    sent: Option<i32>,
) -> Option<(BufferId, Synced)> {
    let b = buffer_of(ed, uri)?;
    let text = kept(sent_texts(ed, b), sent)?;
    text.is_open(server).then(|| (b, text.clone()))
}

#[derive(Clone, Copy)]
pub(crate) enum Report {
    Diagnostics(LspReport),
    InactiveRegions,
}

/// Each report can replace its own results for the same version, never a newer one.
pub(crate) fn accept_report(ed: &mut Editor, b: BufferId, report: Report, text: &Synced) -> bool {
    let Some(a) = attached_mut(ed, b) else {
        return false;
    };
    if !text.is_open(&a.server) || !a.doc.texts().any(|s| s == text) {
        return false;
    }
    let slot = match report {
        Report::Diagnostics(LspReport::Push) => 0,
        Report::Diagnostics(LspReport::Pull) => 1,
        Report::InactiveRegions => 2,
    };
    let newest = &mut a.doc.reported[slot];
    if text.sent < *newest {
        return false;
    }
    *newest = text.sent;
    true
}

pub(crate) fn text_at(ed: &Editor, b: BufferId, at: Version) -> Option<Text> {
    let doc = &ed.ext.get::<Lsp>()?.attached.get(&b)?.doc;
    if doc.version == at {
        return Some(doc.text.clone());
    }
    doc.texts()
        .find(|s| s.buffer_version() == Some(at))
        .map(|s| s.text.clone())
}

/// The opening serial prevents a stale reply from applying to a reopened document.
pub(crate) fn attachment(ed: &Editor, b: BufferId) -> Option<(u64, u64)> {
    let a = ed.ext.get::<Lsp>()?.attached.get(&b)?;
    Some((a.server.id(), a.doc.serial))
}

pub(crate) fn documents_of(ed: &Editor, id: u64) -> impl Iterator<Item = (BufferId, u64, &Synced)> {
    ed.ext
        .get::<Lsp>()
        .into_iter()
        .flat_map(|lsp| &lsp.attached)
        .filter(move |(_, a)| a.server.id() == id)
        .map(|(b, a)| (*b, a.doc.serial, &a.doc.current))
}

/// Oldest first, with the current text last as `kept` expects.
pub(crate) fn sent_texts(ed: &Editor, b: BufferId) -> impl DoubleEndedIterator<Item = &Synced> {
    let attached = ed.ext.get::<Lsp>().and_then(|lsp| lsp.attached.get(&b));
    attached.into_iter().flat_map(|a| a.doc.texts())
}

pub(crate) fn flush_documents(cx: &mut Cx<'_>, server: &ServerHandle) {
    ned_core::edit::commit::commit_current(cx);
    for b in buffers_of(cx.editor(), server) {
        flush(cx.editor(), b);
        crate::diagnostics_ui::pull_changed(cx, b);
    }
}

/// Texts sent since `asked`, oldest first. A new opening or a gap leaves no sequence to follow.
pub(crate) fn sent_since(ed: &Editor, asked: &Prepared) -> Option<Vec<(Version, Text)>> {
    if !asked.same_document(ed) {
        return None;
    }
    let mut texts = sent_texts(ed, asked.buffer);
    texts.find(|s| **s == asked.synced)?;
    texts
        .map(|s| Some((s.buffer_version()?, s.text.clone())))
        .collect()
}

pub(crate) fn enabled(ed: &Editor) -> bool {
    ed.ext.get::<Lsp>().is_some_and(|state| state.auto_attach)
}

pub(crate) fn register_user(cx: &mut Cx<'_>, unit: UnitId, server: UserServer) {
    let spec = Arc::clone(&server.spec);
    let ed = cx.editor();
    lsp(ed).user.insert(0, server);
    ed.units.record(
        unit,
        Box::new(move |cx| {
            lsp(cx.editor()).user.retain(|s| !Arc::ptr_eq(&s.spec, &spec));
            registrations_changed(cx);
        }),
    );
    registrations_changed(cx);
}

fn registrations_changed(cx: &mut Cx<'_>) {
    // A visit already looking for a program holds a copy of the old choices.
    for lookup in lsp(cx.editor()).pending.values_mut().filter(|p| p.visit) {
        lookup.stale = true;
    }
    ned_lua::unit::apply_after_reload(cx, "lsp.register", reconsider_all);
}

#[derive(Clone, Debug)]
pub(crate) struct Candidate {
    path: PathBuf,
    pub(crate) dir: PathBuf,
    pub(crate) language: Arc<str>,
    pub(crate) mode: Arc<str>,
    code: bool,
    configured: Option<Vec<Arc<str>>>,
    project: Option<Alternative>,
    env: Vec<(OsString, Option<OsString>)>,
    snippets: bool,
}

impl Candidate {
    fn same_target(&self, other: &Self) -> bool {
        self.path == other.path && self.mode == other.mode && self.language == other.language
    }

    pub(crate) fn shares_lookup(&self, other: &Self) -> bool {
        self.dir == other.dir && self.mode == other.mode && self.language == other.language
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Alternative {
    pub(crate) spec: Arc<ServerSpec>,
    pub(crate) markers: Vec<Arc<str>>,
    serves: Vec<Arc<str>>,
}

impl Alternative {
    fn shares_modes(&self, other: &Alternative) -> bool {
        self.serves.iter().any(|s| other.serves.contains(s))
    }
}

#[derive(Clone, Debug)]
struct Manual {
    server: u64,
    alternative: Alternative,
    root: PathBuf,
}

impl Manual {
    fn may_serve(&self, c: &Candidate) -> bool {
        c.dir.starts_with(&self.root)
            && self
                .alternative
                .serves
                .iter()
                .any(|s| *s == c.mode || *s == c.language)
    }
}

fn is_manual(state: &Lsp, server: &ServerHandle) -> bool {
    state.manual.iter().any(|m| m.server == server.id())
}

fn candidate(ed: &Editor, b: BufferId) -> Option<Candidate> {
    let lsp = ed.ext.get::<Lsp>()?;
    let on = enabled(ed);
    if (!on && lsp.manual.is_empty())
        || lsp.attached.contains_key(&b)
        || lsp.pending.values().any(|l| l.visit && l.buffer == b)
        || lsp.asking.contains(&b)
    {
        return None;
    }
    // A streaming file gets its mode early. Wait for `file.visited` to send the whole file.
    if ed.buffers.get(b)?.flags.contains(BufferFlags::LOADING) {
        return None;
    }
    let c = target(ed, b)?;
    (on || lsp.manual.iter().any(|m| m.may_serve(&c))).then_some(c)
}

pub(crate) fn offer(ed: &Editor, b: BufferId) -> Option<(Candidate, Vec<Alternative>)> {
    let mut c = target(ed, b)?;
    // A manual start can offer a built-in server outside programming modes.
    c.code = true;
    let alternatives = alternatives(ed.ext.get::<Lsp>()?, &c);
    Some((c, alternatives))
}

/// Resolve a remote name against the host's home. Keep the visited spelling on the buffer.
fn document_path<'a>(ed: &Editor, path: &'a Path) -> Cow<'a, Path> {
    ned_core::files::remote::hosts(ed)
        .and_then(|hosts| hosts.absolute(path))
        .map_or(Cow::Borrowed(path), Cow::Owned)
}

fn target(ed: &Editor, b: BufferId) -> Option<Candidate> {
    let buffer = ed.buffers.get(b)?;
    if buffer.props.role == Role::Internal {
        return None;
    }
    let path = document_path(ed, &buffer.file.as_ref()?.path).into_owned();
    let dir = path
        .parent()
        .map_or_else(|| buffer.dir.clone(), Path::to_path_buf);
    let mode = Arc::clone(&ed.reg.modes.get(buffer.major)?.name);
    let code =
        ned_core::mode::named(ed, "code").is_some_and(|code| derived_p(&ed.reg.modes, buffer.major, code));
    let language = language_def(ed, b).map_or_else(|| Arc::clone(&mode), |def| Arc::clone(&def.name));
    let programs = opt(ed, SERVER_PROGRAMS, b, Default::default());
    let configured = [&mode, &language].into_iter().find_map(|name| {
        programs
            .get(name)
            .filter(|argv| argv.first().is_some_and(|p| !p.is_empty()))
            .cloned()
    });
    let trusted = config::trusted(ed, &dir);
    let serves = [Arc::clone(&mode), Arc::clone(&language)];
    let project = trusted
        .as_ref()
        .and_then(|part| part.program(Table::Lsp, &serves))
        .and_then(|(_, entry)| project_server(entry, &serves));
    Some(Candidate {
        path,
        dir,
        language,
        mode,
        code,
        configured,
        project,
        env: trusted.map_or_else(Vec::new, |part| part.variables()),
        snippets: opt(ed, SNIPPETS, b, Default::default()),
    })
}

fn project_server(entry: &serde_json::Value, serves: &[Arc<str>]) -> Option<Alternative> {
    let argv = config::argv(entry)?;
    let (program, args) = argv.split_first()?;
    let mut spec = ServerSpec::new(*program).with_args(args.iter().copied());
    for (name, value) in entry.get("env").and_then(|e| e.as_object()).into_iter().flatten() {
        let value = value.as_str().map_or_else(|| value.to_string(), str::to_owned);
        spec = spec.with_env(name, Some(OsString::from(value)));
    }
    if let Some(options) = entry.get("init_options") {
        spec = spec.with_initialization_options(options.clone());
    }
    if let Some(settings) = entry.get("settings") {
        spec = spec.with_settings(settings.clone());
    }
    spec.semantic_tokens = entry.get("semantic_tokens").and_then(serde_json::Value::as_bool);
    let markers = entry
        .get("root_markers")
        .and_then(|m| m.as_array())
        .map(|m| m.iter().filter_map(|m| m.as_str()).map(Arc::from).collect())
        .unwrap_or_default();
    Some(Alternative {
        spec: Arc::new(spec),
        markers,
        serves: serves.to_vec(),
    })
}

/// Put project variables first so server-specific settings take precedence.
fn with_env(mut alternative: Alternative, env: &[(OsString, Option<OsString>)]) -> Alternative {
    if !env.is_empty() {
        let spec = Arc::make_mut(&mut alternative.spec);
        spec.env.splice(0..0, env.iter().cloned());
    }
    alternative
}

fn with_snippets(mut alternative: Alternative, snippets: bool) -> Alternative {
    if alternative.spec.snippets != snippets {
        Arc::make_mut(&mut alternative.spec).snippets = snippets;
    }
    alternative
}

fn alternatives(lsp: &Lsp, c: &Candidate) -> Vec<Alternative> {
    let found = match &c.project {
        Some(project) => vec![project.clone()],
        None => alternatives_of(lsp, c),
    };
    found
        .into_iter()
        .map(|a| with_snippets(with_env(a, &c.env), c.snippets))
        .collect()
}

fn alternatives_of(lsp: &Lsp, c: &Candidate) -> Vec<Alternative> {
    // A replacement can change which modes its name serves.
    let mut seen = FxHashSet::default();
    let registered: Vec<_> = lsp
        .user
        .iter()
        .filter(|s| seen.insert(&s.name))
        .filter(|s| s.modes.iter().any(|m| *m == c.mode || *m == c.language))
        .map(|s| Alternative {
            spec: Arc::clone(&s.spec),
            markers: s.root_markers.clone(),
            serves: s.modes.clone(),
        })
        .collect();
    if !registered.is_empty() {
        return registered;
    }
    if let Some(argv) = &c.configured {
        return by_command(argv, c).into_iter().collect();
    }
    if !c.code {
        return registered;
    }
    let serves = lsp.registry.languages(&c.language);
    lsp.registry
        .alternatives(&c.language)
        .iter()
        .map(|spec| Alternative {
            spec: Arc::clone(spec),
            markers: Vec::new(),
            serves: serves.to_vec(),
        })
        .collect()
}

pub(crate) fn by_command<S: AsRef<str>>(argv: &[S], c: &Candidate) -> Option<Alternative> {
    let (program, args) = argv.split_first()?;
    let spec = ServerSpec::new(program.as_ref())
        .with_args(args.iter().map(AsRef::as_ref))
        .with_snippets(c.snippets);
    Some(Alternative {
        spec: Arc::new(spec),
        markers: Vec::new(),
        serves: vec![Arc::clone(&c.mode), Arc::clone(&c.language)],
    })
}

pub(crate) fn consider(cx: &mut Cx<'_>, b: BufferId) {
    let ed = cx.editor();
    lsp(ed).stopped.remove(&b);
    let Some(c) = candidate(ed, b) else {
        return;
    };
    let on = enabled(ed);
    let state = lsp(ed);
    let manual: Vec<Manual> = state.manual.iter().filter(|m| m.may_serve(&c)).cloned().collect();
    let choices: Vec<_> = manual.iter().map(|m| m.server).collect();
    let alternatives = if on { alternatives(state, &c) } else { Vec::new() };
    if manual.is_empty() && alternatives.is_empty() {
        return;
    }
    if let Some(first) = alternatives.first()
        && let Ready::Asking(asking) = ready(cx, &c, first)
    {
        lsp(cx.editor()).asking.insert(b);
        asking.then_or(
            cx,
            move |cx| {
                if lsp(cx.editor()).asking.remove(&b) {
                    consider(cx, b);
                }
                settle(lsp(cx.editor()));
            },
            move |cx| {
                let state = lsp(cx.editor());
                state.asking.remove(&b);
                settle(state);
            },
        );
        return;
    }
    let lookup = Probe::begin(cx, b, None, true);
    let id = lookup.id;
    lsp(cx.editor()).missing.remove(&b);
    cx.spawn(ned_core::TaskScope::Detached, "lsp.attach", move |core| {
        Box::pin(async move {
            let probe = async {
                if let Some(found) = started_by_hand(&core, &c, manual).await {
                    return Ok(Some(found));
                }
                locate(&core, Some(id), &c, alternatives.clone()).await
            };
            let Ok((found, stale)) = lookup.run(probe).await else {
                return;
            };
            let attached = core.update(|cx| {
                // A pending visit blocks another lookup, so recheck after a rename, mode
                // change or late project load.
                let now = candidate(cx.editor(), b);
                let changed = lsp(cx.editor())
                    .manual
                    .iter()
                    .filter(|m| m.may_serve(&c))
                    .map(|m| m.server)
                    .ne(choices);
                if stale || changed || !now.as_ref().is_some_and(|now| now.same_target(&c)) {
                    consider(cx, b);
                } else {
                    match found {
                        Ok(Some((alternative, root))) => attach(cx, b, &c, alternative.spec, root),
                        Ok(None) if !alternatives.is_empty() && enabled(cx.editor()) => {
                            report_missing(cx, b, Missing::of(&c, &alternatives));
                        }
                        // An unreachable host doesn't mean the executable is missing.
                        Err(err) if !alternatives.is_empty() && enabled(cx.editor()) => {
                            let mut status = Missing::of(&c, &alternatives);
                            status.lookup_error = Some(err.to_string());
                            report_missing(cx, b, status);
                        }
                        _ => {}
                    }
                }
            });
            if let Err(err) = attached {
                tracing::error!(target: "ned_code", %err, "attaching a language server");
            }
        })
    });
}

fn settle(state: &Lsp) {
    state.idle.notify_waiters();
}

/// Wait for all visit lookups and project trust questions.
pub(crate) async fn looked_up(core: &AsyncCx, cancel: &CancelToken) -> Result<(), CmdError> {
    wait_for_lookup(core, None, cancel).await
}

async fn wait_for_lookup(
    core: &AsyncCx,
    buffer: Option<BufferId>,
    cancel: &CancelToken,
) -> Result<(), CmdError> {
    loop {
        let idle = core.update(|cx| {
            let state = lsp(cx.editor());
            let pending = buffer.map_or_else(
                || !no_visit_lookup(state) || !state.asking.is_empty(),
                |b| looking_up_in(state, b),
            );
            pending.then(|| Rc::clone(&state.idle))
        })?;
        let Some(idle) = idle else {
            return Ok(());
        };
        // The first poll must register the waiter before the core can finish the last lookup.
        cancellable(cancel, idle.notified()).await?;
    }
}

/// A project's `[env]` alone can require trust even when the server command is unchanged.
fn ready(cx: &mut Cx<'_>, c: &Candidate, alternative: &Alternative) -> Ready {
    let command = trust_command(&alternative.spec.program, &alternative.spec.args);
    let keys = [Arc::clone(&c.mode), Arc::clone(&c.language)];
    let wants = Use::Program {
        table: Table::Lsp,
        keys: &keys,
        command: &command,
    };
    ask::ready(cx, &c.dir, &wants)
}

/// Project settings may arrive after the first file visit.
fn on_project_loaded(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    // The event is about no buffer: its first argument is `nil`, the root comes after it.
    let Some(root) = args.iter().find_map(Value::as_str).map(PathBuf::from) else {
        return Ok(Value::Nil);
    };
    let ed = cx.editor();
    let buffers: Vec<BufferId> = ed
        .buffers
        .iter()
        .filter(|(_, buffer)| buffer.file.is_some())
        .filter(|(_, buffer)| {
            cached_root(ed, &buffer.dir)
                .flatten()
                .is_some_and(|project| project.dir == root)
        })
        .map(|(id, _)| id)
        .collect();
    for b in buffers {
        reconsider(cx, b);
    }
    Ok(Value::Nil)
}

/// Keep manual servers and explicit stops. When trusted programs or environment settings
/// change, keep the running configuration and ask for trust at the next start.
fn reconsider(cx: &mut Cx<'_>, b: BufferId) {
    let ed = cx.editor();
    if !enabled(ed) || lsp(ed).stopped.contains(&b) {
        return;
    }
    let Some(c) = target(ed, b) else {
        return;
    };
    let programs_changed = config::changed(ed, &c.dir) == Some(Changed::Programs);
    let state = lsp(ed);
    if let Some(lookup) = visit_lookup(state, b) {
        lookup.stale = true;
        return;
    }
    let Some(server) = state.attached.get(&b).map(|a| a.server.clone()) else {
        consider(cx, b);
        return;
    };
    if programs_changed {
        return;
    }
    if is_manual(state, &server) {
        return;
    }
    let alternatives = alternatives(state, &c);
    let Some(running) = alternatives
        .into_iter()
        .find(|a| serves_as(cx.editor(), &server, a))
    else {
        replace_attachment(cx, b, &server);
        return;
    };
    if let Ready::Asking(asking) = ready(cx, &c, &running) {
        asking.then(cx, move |cx| reconsider(cx, b));
        return;
    }
    // The launch configuration can be identical for two different workspaces.
    // Without server markers the project that just loaded is the workspace.
    if running.markers.is_empty()
        && let Some(project) = cached_root(cx.editor(), &c.dir)
    {
        let root = project.as_ref().map_or(c.dir.as_path(), |p| &p.dir);
        if root != server.root() {
            replace_attachment(cx, b, &server);
        }
        return;
    }
    let lookup = Probe::begin(cx, b, None, true);
    cx.spawn(ned_core::TaskScope::Detached, "lsp.workspace", move |core| {
        Box::pin(async move {
            let Ok((root, stale)) = lookup.run(root_of(&core, &c.dir, &running.markers)).await else {
                return;
            };
            let _ = core.update(|cx| {
                let Some(current) = server_for(cx.editor(), b) else {
                    // The file may have been renamed while the lookup held its visit.
                    reconsider(cx, b);
                    return;
                };
                if current.id() != server.id() {
                    return;
                }
                if stale {
                    reconsider(cx, b);
                } else if root.is_ok_and(|root| root != server.root()) {
                    replace_attachment(cx, b, &server);
                }
            });
        })
    });
}

fn replace_attachment(cx: &mut Cx<'_>, b: BufferId, server: &ServerHandle) {
    detach(cx, b);
    if buffers_of(cx.editor(), server).is_empty() {
        server.shutdown();
    }
    consider(cx, b);
}

async fn started_by_hand(
    core: &AsyncCx,
    c: &Candidate,
    manual: Vec<Manual>,
) -> Option<(Alternative, PathBuf)> {
    for m in manual {
        if root_of(core, &c.dir, &m.alternative.markers).await.ok()? == m.root {
            return Some((m.alternative, m.root));
        }
    }
    None
}

/// `Ok(None)` means no program was found. A failed host or root lookup is an error.
async fn locate(
    core: &AsyncCx,
    lookup: Option<u64>,
    c: &Candidate,
    alternatives: Vec<Alternative>,
) -> io::Result<Option<(Alternative, PathBuf)>> {
    let Some(found) = installed(core, &c.dir, alternatives, 1).await?.into_iter().next() else {
        return Ok(None);
    };
    if let Some(lookup) = lookup {
        Probe::found(core, lookup, &found.spec.name);
    }
    let root = workspace(core, &c.dir, &found).await.map_err(io::Error::other)?;
    Ok(Some((found, root)))
}

pub(crate) async fn installed(
    core: &AsyncCx,
    dir: &Path,
    alternatives: Vec<Alternative>,
    limit: usize,
) -> io::Result<Vec<Alternative>> {
    // A server for a remote file runs on the host, with its program found on the host's login `PATH`.
    // When `wsl.run_inside` leaves lsp out and the WSL folder maps to Windows, lookup is local.
    let windows = ned_platform::remote::wsl::job_dir(ned_platform::remote::wsl::Feature::Lsp, dir);
    if ned_platform::fs::ssh::is_remote(&windows) {
        let mut found = Vec::new();
        for a in alternatives {
            if found.len() == limit {
                break;
            }
            if ned_lsp::remote::installed_on_host(dir, &a.spec.program)
                .await?
                .is_some()
            {
                found.push(a);
            }
        }
        return Ok(found);
    }
    let services = core.services();
    // A server looks its program up in its own `PATH`, the project's `[env]` included.
    let paths: Vec<Option<OsString>> = alternatives
        .iter()
        .map(|a| {
            ned_proc::env::var(&services.env.build(ChildContext::Lsp, &a.spec.env), "PATH")
                .map(OsStr::to_owned)
        })
        .collect();
    // Relative programs and `PATH` entries resolve from the workspace root.
    let mut places = Vec::with_capacity(alternatives.len());
    for (a, path) in alternatives.iter().zip(paths) {
        let at = if ned_proc::depends_on_cwd(&a.spec.program, path.as_deref()) {
            let root = root_of(core, dir, &a.markers).await.map_err(io::Error::other)?;
            ned_platform::remote::wsl::job_dir(ned_platform::remote::wsl::Feature::Lsp, &root).into_owned()
        } else {
            windows.to_path_buf()
        };
        places.push((path, at));
    }
    services
        .cpu
        .run(Prio::Io, CancelToken::detached(), move |_| {
            alternatives
                .into_iter()
                .zip(places)
                .filter(|(a, (path, at))| {
                    ned_lsp::registry::find_executable(&a.spec.program, path.as_deref(), at).is_some()
                })
                .map(|(a, _)| a)
                .take(limit)
                .collect()
        })
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::Interrupted, "the look for servers was cancelled"))
}

/// Prepare the library before LuaLS receives the workspace settings.
pub(crate) async fn workspace(core: &AsyncCx, dir: &Path, server: &Alternative) -> Result<PathBuf, CmdError> {
    let root = root_of(core, dir, &server.markers).await?;
    if &*server.spec.name == ned_lsp::registry::LUA_LS
        && let Some(data) = core.read(|r| {
            let ed = r.editor();
            let dirs = ed.ext.get::<Dirs>()?;
            (root.starts_with(dirs.config()) && ed.ext.get::<Lsp>()?.lua_libraries.is_empty())
                .then(|| dirs.data().to_path_buf())
        })?
    {
        let libraries = ned_core::help::lua_libraries(&*core.services().vfs, &data).await?;
        core.update(|cx| lsp(cx.editor()).lua_libraries = libraries)?;
    }
    Ok(root)
}

async fn root_of(core: &AsyncCx, dir: &Path, markers: &[Arc<str>]) -> Result<PathBuf, CmdError> {
    Ok(match marked_root(core, dir, markers).await? {
        Some(root) => root,
        None => find_root(core, dir)
            .await?
            .map_or_else(|| dir.to_path_buf(), |root| root.dir),
    })
}

fn service(cx: &mut Cx<'_>) -> LspService {
    if let Some(service) = started_service(cx.editor()) {
        return service.clone();
    }
    let sv = cx.services();
    let delegate = Arc::new(Delegate {
        core: sv.core.clone(),
    });
    let config = LspConfig::new(sv.rt.clone(), sv.jobs.clone(), sv.cpu.clone()).with_delegate(delegate);
    let service = LspService::new(config);
    service.set_request_timeout_ms(request_timeout_ms(cx.editor()));
    lsp(cx.editor()).service = Some(service.clone());
    service
}

pub(crate) fn request_timeout_ms(ed: &Editor) -> u64 {
    opt(ed, REQUEST_TIMEOUT_MS, BufferId::default(), Default::default()).max(1)
}

fn apply_request_timeout(cx: &mut Cx<'_>, _: &[Value]) -> Result<Value, CmdError> {
    let ms = request_timeout_ms(cx.editor());
    if let Some(service) = started_service(cx.editor()) {
        service.set_request_timeout_ms(ms);
    }
    Ok(Value::Nil)
}

fn attach(cx: &mut Cx<'_>, b: BufferId, c: &Candidate, spec: Arc<ServerSpec>, root: PathBuf) {
    lsp(cx.editor()).missing.remove(&b);
    if cx.editor().buffers.get(b).is_some() && Uri::from_file_path(&c.path).is_ok() {
        let server = serving(cx, spec, root);
        open(cx, b, c, server);
    }
}

/// Buffers share the running server's snippet setting until `lsp.restart`, even if their
/// own settings differ.
fn serving(cx: &mut Cx<'_>, spec: Arc<ServerSpec>, root: PathBuf) -> ServerHandle {
    let spec = for_root(cx.editor(), spec, &root);
    let service = service(cx);
    let running = |spec: &ServerSpec| {
        service.get(spec, &root).filter(|server| {
            let phase = server.phase();
            !phase.is_down() && phase != ServerPhase::ShuttingDown
        })
    };
    if running(&spec).is_none()
        && let Some(server) = running(&ServerSpec::clone(&spec).with_snippets(!spec.snippets))
    {
        return server;
    }
    service.ensure(spec, root)
}

fn for_root(ed: &Editor, spec: Arc<ServerSpec>, root: &Path) -> Arc<ServerSpec> {
    match (ed.ext.get::<Dirs>(), ed.ext.get::<Lsp>()) {
        (Some(dirs), Some(lsp)) => {
            ned_lsp::registry::for_workspace(spec, root, dirs.config(), &lsp.lua_libraries)
        }
        _ => spec,
    }
}

fn serves_as(ed: &Editor, server: &ServerHandle, alternative: &Alternative) -> bool {
    let spec = for_root(ed, Arc::clone(&alternative.spec), server.root());
    let hash = server.spec().config_hash();
    spec.config_hash() == hash
        || ServerSpec::clone(&spec)
            .with_snippets(!spec.snippets)
            .config_hash()
            == hash
}

fn open(cx: &mut Cx<'_>, b: BufferId, c: &Candidate, server: ServerHandle) {
    let Ok(uri) = Uri::from_file_path(&c.path) else {
        return;
    };
    let ed = cx.editor();
    ed.flush(b);
    let Some(buffer) = ed.buffers.get(b) else {
        return;
    };
    let (version, text) = (buffer.version(), buffer.text().clone());
    let language_id: Arc<str> = Arc::from(ned_lsp::registry::language_id(&c.language));
    lsp(ed).opened += 1;
    let doc = Doc {
        serial: lsp(ed).opened,
        current: Synced::open(&server, uri.clone(), &language_id, 1, version, text.clone()),
        older: VecDeque::new(),
        version,
        text,
        sync: server.doc_sync(),
        whole: false,
        reported: [0; 3],
        timer: None,
        unsent_save: lsp(ed).saved_unopened.remove(&b),
    };
    if let Some((_, timer)) = lsp(ed).shutdown_timers.remove(&server.id()) {
        ed.timers.cancel(timer);
    }
    // A new visit can reuse a handle that has exhausted its restart attempts.
    if server.phase() != ServerPhase::Failed {
        let id = server_id(ed, &server);
        claim(cx, b, DiagSource::Lsp(id, LspReport::Push));
    }
    let ed = cx.editor();
    let subs = subscribe_buffer(ed, b);
    let lsp = lsp(ed);
    lsp.by_uri.insert(uri, b);
    lsp.attached.insert(
        b,
        Attached {
            server,
            language_id,
            doc,
            tokens: None,
            subs,
        },
    );
    flush(ed, b);
    crate::diagnostics_ui::pull_changed(cx, b);
    semantic::start(cx, b);
    cx.emit(EventKind::Feature(Arc::from(ATTACHED)), Some(b), Vec::new());
}

fn subscribe_buffer(ed: &mut Editor, b: BufferId) -> SmallVec<[SubId; 4]> {
    let hooks: [(EventKind, Hook); 2] = [
        (EventKind::BufferChanged, on_changed),
        (EventKind::BufferSaved, on_saved),
    ];
    let mut subs: SmallVec<[SubId; 4]> = hooks
        .into_iter()
        .map(|(kind, callback)| subscribe(ed, b, kind, callback))
        .collect();
    let unit = lsp(ed).unit;
    subs.push(crate::format::subscribe_pre_save(ed, b, unit));
    subs
}

pub(crate) fn subscribe(ed: &mut Editor, b: BufferId, kind: EventKind, callback: Hook) -> SubId {
    let unit = lsp(ed).unit;
    ed.subscribe(subscription(unit, Scope::Buffer(b), kind, callback))
}

pub(crate) fn on_attachment(reg: &mut Registrar<'_>, on_attached: Hook, on_detached: Hook) {
    for (event, callback) in [(ATTACHED, on_attached), (DETACHED, on_detached)] {
        let kind = EventKind::Feature(Arc::from(event));
        reg.on(subscription(reg.unit(), Scope::Global, kind, callback));
    }
}

pub(crate) fn detach(cx: &mut Cx<'_>, b: BufferId) {
    let ed = cx.editor();
    lsp(ed).missing.remove(&b);
    lsp(ed).saved_unopened.remove(&b);
    let Some(attached) = lsp(ed).attached.remove(&b) else {
        return;
    };
    lsp(ed).by_uri.remove(&attached.doc.current.uri);
    semantic::stop(ed, b, attached.tokens);
    if let Some(timer) = attached.doc.timer {
        ed.timers.cancel(timer);
    }
    for sub in attached.subs {
        ed.reg.subscriptions.remove(sub);
    }
    if attached.doc.current.is_open(&attached.server) {
        attached.server.did_close(&attached.doc.current.uri);
    }
    let id = server_id(ed, &attached.server);
    crate::diagnostics_ui::forget_raw(ed, b);
    crate::inactive::detached(ed, b);
    release_diagnostics(ed, b, id);
    let server = attached.server;
    if !lsp(ed).attached.values().any(|a| a.server.id() == server.id()) {
        let due = cx.services().clock.now() + SERVER_IDLE;
        let ed = cx.editor();
        let id = server.id();
        let timer = ed.timers.add(
            due,
            None,
            Callback::Rust(Rc::new(move |cx: &mut Cx<'_>, _: &[Value]| {
                if lsp(cx.editor())
                    .shutdown_timers
                    .get(&id)
                    .is_some_and(|(when, _)| *when == due)
                {
                    lsp(cx.editor()).shutdown_timers.remove(&id);
                    if buffers_of(cx.editor(), &server).is_empty() {
                        server.shutdown();
                    }
                }
                Ok(Value::Nil)
            })),
        );
        lsp(ed).shutdown_timers.insert(id, (due, timer));
    }
    cx.emit(ned_core::diagnostics::map::changed_kind(), Some(b), Vec::new());
    cx.emit(EventKind::Feature(Arc::from(DETACHED)), Some(b), Vec::new());
}

fn reattach(cx: &mut Cx<'_>, b: BufferId) {
    detach(cx, b);
    consider(cx, b);
}

/// A manual start takes precedence for matching buffers in this workspace, including future
/// visits with `lsp.enable` off.
pub(crate) fn start_by_hand(
    cx: &mut Cx<'_>,
    b: BufferId,
    c: &Candidate,
    mut alternative: Alternative,
    root: PathBuf,
) -> Option<ServerHandle> {
    if !alternative.serves.contains(&c.language) {
        alternative.serves.push(Arc::clone(&c.language));
    }
    lsp(cx.editor()).stopped.remove(&b);
    detach(cx, b);
    attach(cx, b, c, Arc::clone(&alternative.spec), root.clone());
    let server = server_for(cx.editor(), b)?;
    let manual = &mut lsp(cx.editor()).manual;
    manual.retain(|m| m.root != root || !m.alternative.shares_modes(&alternative));
    manual.push(Manual {
        server: server.id(),
        alternative,
        root,
    });
    reconsider_all(cx);
    Some(server)
}

pub(crate) fn stop_buffer(cx: &mut Cx<'_>, b: BufferId) -> bool {
    let cancelled = cancel_lookup(cx.editor(), b);
    if cancelled || lsp(cx.editor()).attached.contains_key(&b) {
        lsp(cx.editor()).stopped.insert(b);
        detach(cx, b);
    }
    cancelled
}

pub(crate) fn stop(cx: &mut Cx<'_>, server: &ServerHandle) {
    lsp(cx.editor()).manual.retain(|m| m.server != server.id());
    for b in buffers_of(cx.editor(), server) {
        stop_buffer(cx, b);
    }
    server.shutdown();
}

pub(crate) fn detach_all(cx: &mut Cx<'_>) {
    let state = lsp(cx.editor());
    state.manual.clear();
    state.missing.clear();
    let buffers: FxHashSet<_> = state
        .attached
        .keys()
        .chain(state.pending.values().map(|l| &l.buffer))
        .chain(&state.asking)
        .copied()
        .collect();
    for b in buffers {
        stop_buffer(cx, b);
    }
    if let Some(service) = started_service(cx.editor()) {
        service.shutdown_all();
    }
}

pub(crate) fn reconsider_all(cx: &mut Cx<'_>) {
    let buffers: Vec<BufferId> = cx
        .editor()
        .buffers
        .iter()
        .filter(|(_, b)| b.file.is_some())
        .map(|(id, _)| id)
        .collect();
    for b in buffers {
        consider(cx, b);
    }
}

/// Rolling back init.lua can briefly turn LSP off. Closing documents then would lose server reports.
fn apply_enable(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    ned_lua::unit::apply_after_reload(cx, ENABLE.name, sync_enable);
    Ok(Value::Nil)
}

fn sync_enable(cx: &mut Cx<'_>) {
    let ed = cx.editor();
    let on = opt(ed, ENABLE, BufferId::default(), Default::default());
    if std::mem::replace(&mut lsp(ed).auto_attach, on) == on {
        return;
    }
    if on {
        reconsider_all(cx);
    } else {
        detach_all(cx);
    }
}

fn on_visited(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(b) = event_buffer(args) {
        consider(cx, b);
    }
    Ok(Value::Nil)
}

fn on_renamed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(b) = event_buffer(args) {
        reattach(cx, b);
    }
    Ok(Value::Nil)
}

/// Server selection includes the workspace even when the executable stays the same.
/// An explicit stop lasts for this visit, including a change of project.
fn on_root_changed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(b) = event_buffer(args) {
        let state = lsp(cx.editor());
        if let Some(lookup) = visit_lookup(state, b) {
            lookup.stale = true;
        } else if !state.stopped.contains(&b) {
            reattach(cx, b);
        }
    }
    Ok(Value::Nil)
}

fn on_mode_changed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let Some(b) = event_buffer(args) else {
        return Ok(Value::Nil);
    };
    let ed = cx.editor();
    let language = language_def(ed, b).map(|def| Arc::clone(&def.name));
    let same = lsp(ed).attached.get(&b).is_some_and(|a| {
        language
            .as_deref()
            .is_some_and(|l| ned_lsp::registry::language_id(l) == &*a.language_id)
    });
    if !same {
        detach(cx, b);
        consider(cx, b);
    }
    Ok(Value::Nil)
}

fn on_changed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(b) = event_buffer(args) {
        record(cx.editor(), b);
        semantic::changed(cx.editor(), b);
        arm(cx, b);
    }
    Ok(Value::Nil)
}

/// A save under a new name must reattach before sending `didSave`.
fn on_saved(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(b) = event_buffer(args) {
        cx.editor().flush(b);
        // Typing during Save As can leave the new binding without a saved revision.
        if moved_away(cx.editor(), b) {
            reattach(cx, b);
        }
        let ed = cx.editor();
        let Some(sync) = ned_core::files::sync::state(ed, b) else {
            return Ok(Value::Nil);
        };
        let Some(buffer) = ed.buffers.get(b) else {
            return Ok(Value::Nil);
        };
        let Some((version, source)) = sync.saved_source(buffer) else {
            return Ok(Value::Nil);
        };
        // Unpublished cleanup has no saved version. EOL conversion preserves
        // columns unless adjacent CR and LF breaks collapsed into one.
        let mapped = buffer.saved_version() == Some(version)
            && (source.stamp() == sync.base().stamp()
                || source.with_cr_lines().line_count() == sync.base().with_cr_lines().line_count());
        let saved = Saved {
            version,
            disk: sync.base().clone(),
            source: mapped.then(|| source.clone()),
        };
        let state = lsp(ed);
        let Some(a) = state.attached.get_mut(&b) else {
            state.saved_unopened.insert(b, saved);
            return Ok(Value::Nil);
        };
        a.doc.unsent_save = Some(saved);
        flush(cx.editor(), b);
        crate::diagnostics_ui::pull(cx, b);
    }
    Ok(Value::Nil)
}

fn moved_away(ed: &Editor, b: BufferId) -> bool {
    let Some(a) = ed.ext.get::<Lsp>().and_then(|lsp| lsp.attached.get(&b)) else {
        return false;
    };
    let path = ed
        .buffers
        .get(b)
        .and_then(|buffer| buffer.file.as_ref())
        .map(|f| document_path(ed, &f.path));
    path.is_some_and(|path| Uri::from_file_path(&path).is_ok_and(|uri| uri != a.doc.current.uri))
}

fn on_killed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(b) = event_buffer(args) {
        lsp(cx.editor()).stopped.remove(&b);
        cancel_lookup(cx.editor(), b);
        detach(cx, b);
    }
    Ok(Value::Nil)
}

fn record(ed: &mut Editor, b: BufferId) {
    let Some(buffer) = ed.buffers.get(b) else {
        return;
    };
    let Some(lsp) = ed.ext.get_mut::<Lsp>() else {
        return;
    };
    let Some(a) = lsp.attached.get_mut(&b) else {
        return;
    };
    let doc = &mut a.doc;
    let now = buffer.version();
    if now == doc.version {
        return;
    }
    match (a.server.encoding(), buffer.changes().since(doc.version)) {
        (Some(encoding), Some(changes)) if !doc.whole => doc.sync.record(&doc.text, &changes, encoding),
        _ => doc.whole = true,
    }
    doc.version = now;
    doc.text = buffer.text().clone();
}

fn arm(cx: &mut Cx<'_>, b: BufferId) {
    let due = cx.services().clock.now() + DEBOUNCE;
    let ed = cx.editor();
    let Some(previous) = lsp(ed).attached.get(&b).map(|a| a.doc.timer) else {
        return;
    };
    if let Some(previous) = previous {
        ed.timers.cancel(previous);
    }
    let timer = ed.timers.add(
        due,
        None,
        Callback::Rust(Rc::new(move |cx: &mut Cx<'_>, _: &[Value]| {
            if let Some(a) = lsp(cx.editor()).attached.get_mut(&b) {
                a.doc.timer = None;
            }
            // A save or a foreground request may already have sent this change.
            flush(cx.editor(), b);
            crate::diagnostics_ui::pull_changed(cx, b);
            crate::inlay::refresh(cx, b);
            crate::lens::refresh(cx, b);
            semantic::debounced(cx, b);
            Ok(Value::Nil)
        })),
    );
    if let Some(a) = lsp(ed).attached.get_mut(&b) {
        a.doc.timer = Some(timer);
    }
}

/// A request can reach a new connection before its start event reaches the core.
/// Open the document once, then send any changes and save that waited for startup.
pub(crate) fn flush(ed: &mut Editor, b: BufferId) {
    ed.flush(b);
    let Some(a) = attached_mut(ed, b) else { return };
    if a.server.encoding().is_none() {
        return;
    }
    if !a.doc.current.is_open(&a.server) {
        let Some(buffer) = ed.buffers.get(b) else { return };
        let (version, text) = (buffer.version(), buffer.text().clone());
        forget_reports(ed, b);
        let Some(a) = attached_mut(ed, b) else { return };
        let doc = &mut a.doc;
        doc.current = Synced::open(
            &a.server,
            doc.current.uri.clone(),
            &a.language_id,
            doc.current.sent + 1,
            version,
            text.clone(),
        );
        doc.older.clear();
        doc.reported = [0; 3];
        doc.version = version;
        doc.text = text;
        doc.sync = a.server.doc_sync();
        doc.whole = false;
    } else if a.doc.sync.is_clean() {
        a.doc.sync = a.server.doc_sync();
    }
    record(ed, b);
    let Some(a) = attached_mut(ed, b) else { return };
    let doc = &mut a.doc;
    send_changes(&a.server, doc);
    // A save carries no protocol version. Only the text in the notice can replace
    // the open text on a server that takes no changes.
    if let Some(saved) = doc.unsent_save.take() {
        let current = &mut doc.current;
        if a.server.did_save(&current.uri, Some(saved.disk.clone())) {
            current.revision = if saved.source.is_none() {
                Revision::Unmapped
            } else if current.revision == Revision::Numbered && saved.disk.stamp() == current.text.stamp() {
                Revision::Numbered
            } else {
                Revision::Unnumbered
            };
            current.version = saved.version;
            current.text = saved.source.unwrap_or(saved.disk);
        }
    }
}

/// Advance the protocol version only for a change the connection accepted.
fn send_changes(server: &ServerHandle, doc: &mut Doc) {
    let batch = if doc.whole {
        doc.whole = false;
        doc.sync = server.doc_sync();
        Some(SyncBatch::Full(doc.text.clone()))
    } else {
        doc.sync.take(&doc.text)
    };
    let Some(batch) = batch else {
        return;
    };
    let sent = doc.current.sent + 1;
    if !server.did_change(&doc.current.uri, sent, batch) {
        return;
    }
    let next = Synced {
        connection: doc.current.connection,
        uri: doc.current.uri.clone(),
        sent,
        revision: Revision::Numbered,
        version: doc.version,
        text: doc.text.clone(),
    };
    if doc.older.len() == SYNCED_KEPT - 1 {
        doc.older.pop_front();
    }
    doc.older.push_back(std::mem::replace(&mut doc.current, next));
}

fn refresh_of(method: &str) -> Option<fn(&mut Cx<'_>, &ServerHandle)> {
    fn diagnostics(cx: &mut Cx<'_>, server: &ServerHandle) {
        for b in buffers_of(cx.editor(), server) {
            crate::diagnostics_ui::pull(cx, b);
        }
    }
    fn tokens(cx: &mut Cx<'_>, server: &ServerHandle) {
        for b in buffers_of(cx.editor(), server) {
            semantic::refresh(cx, b);
        }
    }
    match method {
        "workspace/diagnostic/refresh" => Some(diagnostics),
        "workspace/inlayHint/refresh" => Some(crate::inlay::server_refreshed),
        "workspace/semanticTokens/refresh" => Some(tokens),
        "workspace/codeLens/refresh" => Some(crate::lens::server_refreshed),
        _ => None,
    }
}

/// Keep the displayed ranges until the new connection answers. The old connection's
/// pending work and diagnostic data belong to that process alone.
fn forget_reports(ed: &mut Editor, b: BufferId) {
    crate::diagnostics_ui::forget_raw(ed, b);
    crate::inactive::forget_pending(ed, b);
}

fn on_event(cx: &mut Cx<'_>, server: &ServerHandle, event: ServerEvent) {
    match event {
        ServerEvent::Status(status) => {
            if status.phase == ServerPhase::Running && server.status() == status {
                for b in buffers_of(cx.editor(), server) {
                    if cx.editor().diagnostics.claimed(b).is_none() {
                        let id = server_id(cx.editor(), server);
                        claim(cx, b, DiagSource::Lsp(id, LspReport::Push));
                    }
                    flush(cx.editor(), b);
                    crate::diagnostics_ui::pull_changed(cx, b);
                    semantic::start(cx, b);
                }
                crate::inlay::server_started(cx, server, status.generation);
                crate::lens::server_started(cx, server, status.generation);
            } else if status.phase != ServerPhase::Running {
                let failed = status.phase == ServerPhase::Failed && server.status() == status;
                for b in buffers_of(cx.editor(), server) {
                    if synced(cx.editor(), b).is_none() {
                        forget_reports(cx.editor(), b);
                    }
                    if failed {
                        let ed = cx.editor();
                        let id = server_id(ed, server);
                        if ed.diagnostics.claimed(b) == Some(&DiagSource::Lsp(id, LspReport::Push)) {
                            release_diagnostics(ed, b, id);
                            cx.emit(map::changed_kind(), Some(b), Vec::new());
                            cx.emit(EventKind::Feature(Arc::from(map::RELEASED)), Some(b), Vec::new());
                        }
                    }
                }
                if failed && let Some(err) = &status.error {
                    cx.editor()
                        .message(format!("[lsp] {} failed: {err}", server.name()));
                }
            }
        }
        ServerEvent::Diagnostics(params) => crate::diagnostics_ui::published(cx, server, params),
        ServerEvent::InactiveRegions(params) => crate::inactive::reported(cx, server, params),
        ServerEvent::Message(params) => {
            cx.editor()
                .message(format!("[lsp] {}: {}", server.name(), params.message));
        }
        ServerEvent::Refresh(method) => {
            if let Some(refresh) = refresh_of(&method) {
                refresh(cx, server);
            }
        }
        // Delegate::event filters these before they reach the core.
        ServerEvent::Log(_)
        | ServerEvent::Progress(_)
        | ServerEvent::Registered(_)
        | ServerEvent::Unregistered(_)
        | ServerEvent::Notification { .. } => {}
    }
}

struct Delegate {
    core: ned_core::CoreSender,
}

impl ClientDelegate for Delegate {
    fn event(&self, server: &ServerHandle, event: ServerEvent) {
        match &event {
            // Begin and end change the spinner. Its timer and pointer hover read the latest
            // details directly, so a stream of reports need not keep the core awake.
            ServerEvent::Progress(progress) => {
                if progress.kind != ProgressKind::Report {
                    self.core.wake(ned_core::runtime::WakeKey::Redisplay);
                }
                return;
            }
            // The core queue is unbounded. Leave these messages in the server log and handle.
            ServerEvent::Log(_)
            | ServerEvent::Registered(_)
            | ServerEvent::Unregistered(_)
            | ServerEvent::Notification { .. } => return,
            ServerEvent::Refresh(method) if refresh_of(method).is_none() => return,
            _ => {}
        }
        let ended = matches!(
            event,
            ServerEvent::Diagnostics(_) | ServerEvent::InactiveRegions(_)
        )
        .then(|| server.connection_ended());
        let server = server.clone();
        self.core.apply("lsp", move |cx| {
            if !ended.is_some_and(|end| end.is_cancelled()) {
                on_event(cx, &server, event);
            }
        });
    }

    fn apply_edit(
        &self,
        server: &ServerHandle,
        params: ApplyWorkspaceEditParams,
    ) -> BoxFuture<'static, ApplyWorkspaceEditResponse> {
        let server = server.clone();
        let encoding = server.encoding().unwrap_or_default();
        // Capture the connection now so a restart before the edit runs cancels it.
        let ended = server.connection_ended();
        let call = self
            .core
            .spawn_call(ned_core::edit::Origin::Provider, move |core| {
                Box::pin(async move {
                    crate::rename::apply_requested(&core, &server, encoding, params, ended).await
                })
            });
        Box::pin(async move {
            call.await.unwrap_or_else(|_| ApplyWorkspaceEditResponse {
                applied: false,
                failure_reason: Some("the editor is closing".to_owned()),
                failed_change: None,
            })
        })
    }

    fn show_document(
        &self,
        server: &ServerHandle,
        params: ShowDocumentParams,
    ) -> BoxFuture<'static, ShowDocumentResult> {
        let encoding = server.encoding();
        let call = self
            .core
            .spawn_call(ned_core::edit::Origin::Provider, move |core| {
                Box::pin(async move { crate::definitions::show_document(&core, params, encoding).await })
            });
        Box::pin(async move {
            ShowDocumentResult {
                success: call.await.unwrap_or(false),
            }
        })
    }
}

/// Request positions must use the text and encoding from the same connection.
#[derive(Clone)]
pub(crate) struct Prepared {
    pub(crate) buffer: BufferId,
    pub(crate) server: ServerHandle,
    pub(crate) serial: u64,
    pub(crate) synced: Synced,
    pub(crate) encoding: PositionEncoding,
}

impl Prepared {
    /// A mode change can close and reopen a URI on the same connection.
    pub(crate) fn same_document(&self, ed: &Editor) -> bool {
        attachment(ed, self.buffer) == Some((self.server.id(), self.serial))
            && synced(ed, self.buffer)
                .is_some_and(|now| now.connection == self.synced.connection && now.uri == self.synced.uri)
    }

    /// The generation that has this document, while that connection is still open.
    pub(crate) fn opened_on(&self) -> Option<u64> {
        self.synced
            .is_open(&self.server)
            .then_some(self.synced.connection.1)
    }

    pub(crate) fn document(&self) -> lsp_types::TextDocumentIdentifier {
        lsp_types::TextDocumentIdentifier {
            uri: self.synced.uri.to_lsp(),
        }
    }

    pub(crate) fn position(&self, p: Pos) -> Position {
        self.encoding
            .position(&self.synced.text, p.min(self.synced.text.len()))
    }

    pub(crate) fn at(&self, p: Pos) -> lsp_types::TextDocumentPositionParams {
        lsp_types::TextDocumentPositionParams {
            text_document: self.document(),
            position: self.position(p),
        }
    }

    pub(crate) fn range(&self, r: Range<Pos>) -> lsp_types::Range {
        let len = self.synced.text.len();
        self.encoding
            .range(&self.synced.text, r.start.min(len)..r.end.min(len))
    }

    pub(crate) fn bytes(&self, r: lsp_types::Range) -> Range<Pos> {
        self.encoding.byte_range(&self.synced.text, r)
    }
}

pub(crate) fn column_unit(encoding: PositionEncoding) -> ColumnUnit {
    match encoding {
        PositionEncoding::Utf8 => ColumnUnit::Byte,
        PositionEncoding::Utf16 => ColumnUnit::Utf16,
        PositionEncoding::Utf32 => ColumnUnit::Char,
    }
}

/// List lines start at one. Columns stay zero-based in the server's encoding.
pub(crate) fn loc_pos(p: Position, encoding: PositionEncoding) -> LocPos {
    LocPos::Server {
        line: p.line.saturating_add(1),
        col: p.character,
        unit: column_unit(encoding),
    }
}

pub(crate) fn prepared_now(ed: &mut Editor, b: BufferId) -> Option<Prepared> {
    flush(ed, b);
    let a = ed.ext.get::<Lsp>()?.attached.get(&b)?;
    Some(Prepared {
        buffer: b,
        server: a.server.clone(),
        serial: a.doc.serial,
        synced: synced(ed, b)?.clone(),
        encoding: a.server.encoding()?,
    })
}

/// Keeps a foreground request interruptible when the input gate opens. A later command
/// can replace its echo before the reply arrives or the request is cancelled.
pub(crate) struct RequestActivity {
    _worker: WorkerActivity,
}

impl RequestActivity {
    pub(crate) fn begin(cx: &mut Cx<'_>, text: String) -> Self {
        Self {
            _worker: WorkerActivity::begin(cx, text, Some("keyboard.quit_dwim")),
        }
    }
}

pub(crate) fn waiting(
    core: &AsyncCx,
    server: &ServerHandle,
    what: &str,
) -> Result<Option<RequestActivity>, CmdError> {
    Ok(core.update(|cx| {
        cx.core().invocation()?;
        Some(RequestActivity::begin(
            cx,
            format!("Waiting for {} ({what})", server.name()),
        ))
    })?)
}

/// Wait for startup and flush pending changes, including the current command's edits.
pub(crate) async fn prepare(core: &AsyncCx, b: BufferId, cancel: &CancelToken) -> Result<Prepared, CmdError> {
    let _activity = core.update(|cx| {
        ned_core::edit::commit::commit_current(cx);
        cx.core().invocation()?;
        let ed = cx.editor();
        let subject = if looking_up(ed, b) {
            let (c, alternatives) = offer(ed, b)?;
            let manual = ed.ext.get::<Lsp>()?.manual.iter().find(|m| m.may_serve(&c));
            let server = manual
                .map(|m| &m.alternative)
                .or_else(|| alternatives.first())
                .map_or(c.language.as_ref(), |a| a.spec.name.as_ref());
            format!("Looking for {server} {}", place_of(&c.dir))
        } else {
            let server = server_for(ed, b)?;
            if server.phase() == ServerPhase::Running {
                return None;
            }
            format!("Waiting for {}", server.name())
        };
        Some(RequestActivity::begin(cx, subject))
    })?;
    wait_for_lookup(core, Some(b), cancel).await?;
    let server = core.read(|r| {
        server_for(r.editor(), b)
            .ok_or_else(|| missing_for(r.editor(), b).map_or_else(no_server, |m| CmdError::user(m.text())))
    })??;
    server.ready(cancel).await.map_err(|err| lsp_error(&err))?;
    core.update(|cx| {
        let ed = cx.editor();
        prepared_now(ed, b).ok_or_else(|| {
            if ed
                .ext
                .get::<Lsp>()
                .and_then(|lsp| lsp.attached.get(&b))
                .is_some_and(|a| a.doc.current.revision == Revision::Unmapped)
            {
                return CmdError::user(
                    "Save the buffer again or run lsp.restart to synchronize the language server",
                );
            }
            CmdError::user(format!("{} is not running", server.name()))
        })
    })?
}

pub(crate) fn no_server() -> CmdError {
    CmdError::user("No language server manages this buffer (lsp.start)")
}

pub(crate) fn lsp_error(err: &LspError) -> CmdError {
    match err {
        LspError::Cancelled => CmdError::Cancelled,
        LspError::Remote(remote) => CmdError::user(remote.message.clone()),
        LspError::Timeout { .. } => CmdError::failed(ned_base::ErrorKind::Timeout, err),
        other => CmdError::user(other.to_string()),
    }
}

pub(crate) fn lookup_unsuccessful(ed: &Editor, b: BufferId) -> bool {
    missing_for(ed, b).is_some()
}

fn retry_lookup(cx: &mut Cx<'_>, inv: &Invocation, _: &Args) -> CmdResult {
    if !lookup_unsuccessful(cx.editor(), inv.buffer) {
        return Err(CmdError::user("This buffer has no failed language server lookup"));
    }
    consider(cx, inv.buffer);
    Ok(())
}

fn restart(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let server = server_for(cx.editor(), inv.buffer).ok_or_else(no_server)?;
    restart_as_configured(cx, inv.buffer, &server);
    Ok(())
}

/// Recheck the configuration before stopping the server so cancelling a trust prompt
/// leaves it running. Restart unchanged and manual servers in place.
fn restart_as_configured(cx: &mut Cx<'_>, b: BufferId, server: &ServerHandle) {
    let Some((c, now)) = picked_anew(cx.editor(), b, server) else {
        let work = restarting(cx, server);
        restart_in_place(cx, b, server, work);
        return;
    };
    if let Some(first) = now.first()
        && !serves_as(cx.editor(), server, first)
        && let Ready::Asking(asking) = ready(cx, &c, first)
    {
        let old = server.clone();
        asking.then(cx, move |cx| {
            // Granting trust reapplies the project, which may have moved the buffers already.
            if server_for(cx.editor(), b).is_some_and(|s| s.id() == old.id()) {
                restart_as_configured(cx, b, &old);
            } else {
                let work = restarting(cx, &old);
                wait_for_replacement(cx, b, old, c, work);
            }
        });
        return;
    }
    let work = restarting(cx, server);
    if now.is_empty() {
        moved(cx, server);
        let line = restarted_as(server.spec(), None, &c);
        report_stopped(cx, server.clone(), line, work);
        return;
    }
    let old = server.clone();
    let lookup = Probe::begin(cx, b, None, false);
    cx.spawn(ned_core::TaskScope::Detached, "lsp.restart", move |core| {
        Box::pin(async move {
            let probe = locate(&core, None, &c, now.clone());
            let Ok((found, _)) = lookup.run(probe).await else {
                return;
            };
            let _ = core.update(|cx| {
                // A project load, mode change or another restart may have moved `b`.
                if !server_for(cx.editor(), b).is_some_and(|s| s.id() == old.id()) {
                    wait_for_replacement(cx, b, old, c, work);
                    return;
                }
                let found = match found {
                    Err(err) => {
                        cx.editor().message(format!(
                            "[lsp] {} keeps running: could not look for its programs: {err}",
                            old.spec().name
                        ));
                        return;
                    }
                    Ok(found) => found,
                };
                if let Some((first, root)) = &found
                    && root == old.root()
                    && serves_as(cx.editor(), &old, first)
                {
                    restart_in_place(cx, b, &old, work);
                    return;
                }
                moved(cx, &old);
                if found.is_none() {
                    let line = not_installed(old.spec(), &now);
                    report_stopped(cx, old, line, work);
                } else {
                    wait_for_replacement(cx, b, old, c, work);
                }
            });
        })
    });
}

fn restart_in_place(cx: &mut Cx<'_>, b: BufferId, server: &ServerHandle, work: WorkerActivity) {
    let request = restart_server(cx, server, b);
    if let Some(new) = server_for(cx.editor(), b) {
        let line = format!("[lsp] restarted {}", described(new.spec()));
        report_restart(cx, b, new, request, line, work);
    }
}

fn restarting(cx: &mut Cx<'_>, server: &ServerHandle) -> WorkerActivity {
    WorkerActivity::begin(
        cx,
        format!("[lsp] Restarting {}", server.name()),
        Some("lsp.stop"),
    )
}

/// Wait for this generation to end. Another language can restart the server before it stops.
fn report_stopped(cx: &mut Cx<'_>, server: ServerHandle, line: String, work: WorkerActivity) {
    let connection = server.status().generation;
    cx.spawn(ned_core::TaskScope::Detached, "lsp.restart", move |core| {
        Box::pin(async move {
            let mut status = server.subscribe();
            let _ = status
                .wait_for(|now| now.phase.is_down() || now.generation != connection)
                .await;
            let _ = core.update(|cx| work.finish(cx, &line));
        })
    });
}

fn report_restart(
    cx: &mut Cx<'_>,
    b: BufferId,
    server: ServerHandle,
    request: Option<u64>,
    line: String,
    work: WorkerActivity,
) {
    cx.spawn(ned_core::TaskScope::Detached, "lsp.restart", move |core| {
        Box::pin(async move {
            let mut changes = server.subscribe();
            let Ok(status) = changes
                .wait_for(|s| {
                    s.phase.is_down()
                        || (request.is_none_or(|r| s.restart_request >= r) && s.phase == ServerPhase::Running)
                })
                .await
                .map(|s| s.clone())
            else {
                return;
            };
            let _ = core.update(|cx| {
                if request.is_some_and(|r| status.restart_request > r) {
                    return;
                }
                if status.phase == ServerPhase::Running
                    && server_for(cx.editor(), b).is_some_and(|s| s.id() == server.id())
                {
                    work.finish(cx, &line);
                } else if let Some(error) = status.error {
                    work.finish(cx, &format!("[lsp] {} restart failed: {error}", server.name()));
                } else {
                    work.finish(cx, &format!("[lsp] {} restart stopped", server.name()));
                }
            });
        })
    });
}

fn wait_for_replacement(cx: &mut Cx<'_>, b: BufferId, old: ServerHandle, c: Candidate, work: WorkerActivity) {
    cx.spawn(ned_core::TaskScope::Detached, "lsp.restart", move |core| {
        Box::pin(async move {
            if wait_for_lookup(&core, Some(b), &CancelToken::detached())
                .await
                .is_err()
            {
                return;
            }
            let _ = core.update(|cx| {
                if let Some(new) = server_for(cx.editor(), b)
                    && new.id() != old.id()
                {
                    let line = restarted_as(old.spec(), Some(new.spec()), &c);
                    report_restart(cx, b, new, None, line, work);
                } else {
                    work.finish(cx, "[lsp] No replacement server attached");
                }
            });
        })
    });
}

fn moved(cx: &mut Cx<'_>, server: &ServerHandle) {
    let buffers = buffers_of(cx.editor(), server);
    for &x in &buffers {
        detach(cx, x);
    }
    server.shutdown();
    for x in buffers {
        consider(cx, x);
    }
}

fn not_installed(old: &ServerSpec, alternatives: &[Alternative]) -> String {
    let programs: Vec<_> = alternatives
        .iter()
        .map(|a| a.spec.program.to_string_lossy())
        .collect();
    match programs.as_slice() {
        [one] => format!("[lsp] stopped {}: {one} is not installed", old.name),
        more => format!(
            "[lsp] stopped {}: none of {} is installed",
            old.name,
            more.join(", ")
        ),
    }
}

/// A manual start or `lsp.enable` off preserves the current command line.
fn picked_anew(ed: &Editor, b: BufferId, server: &ServerHandle) -> Option<(Candidate, Vec<Alternative>)> {
    if !enabled(ed) {
        return None;
    }
    let state = ed.ext.get::<Lsp>()?;
    if is_manual(state, server) {
        return None;
    }
    let c = target(ed, b)?;
    let now = alternatives(state, &c);
    Some((c, now))
}

fn described(spec: &ServerSpec) -> String {
    if spec.args.is_empty() {
        return spec.name.to_string();
    }
    let args: Vec<_> = spec.args.iter().map(|a| a.to_string_lossy()).collect();
    format!("{} with {}", spec.name, args.join(" "))
}

fn restarted_as(old: &ServerSpec, new: Option<&ServerSpec>, c: &Candidate) -> String {
    let Some(new) = new else {
        return format!(
            "[lsp] stopped {}: no server is configured for {} now",
            old.name, c.mode
        );
    };
    if new.program != old.program {
        return format!("[lsp] stopped {}, started {}", old.name, described(new));
    }
    let changed: Vec<&str> = [
        ("settings", old.settings != new.settings),
        (
            "init_options",
            old.initialization_options != new.initialization_options,
        ),
        ("env", old.env != new.env),
    ]
    .into_iter()
    .filter_map(|(what, changed)| changed.then_some(what))
    .collect();
    let mut line = format!("[lsp] restarted {}", described(new));
    if !changed.is_empty() {
        line.push_str(if new.args.is_empty() {
            " with new "
        } else {
            " and new "
        });
        line.push_str(&changed.join(", "));
    }
    line
}

pub(crate) fn restart_server(cx: &mut Cx<'_>, server: &ServerHandle, buffer: BufferId) -> Option<u64> {
    let snippets = opt(cx.editor(), SNIPPETS, buffer, Default::default());
    if server.spec().snippets == snippets {
        Some(server.restart())
    } else {
        let spec = Arc::new(ServerSpec::clone(server.spec()).with_snippets(snippets));
        replace(cx, server, spec);
        None
    }
}

fn replace(cx: &mut Cx<'_>, server: &ServerHandle, spec: Arc<ServerSpec>) {
    let root = server.root().to_path_buf();
    let buffers = buffers_of(cx.editor(), server);
    for &b in &buffers {
        detach(cx, b);
    }
    server.shutdown();
    // `attach` would return the old server while it shuts down.
    let new = service(cx).ensure(Arc::clone(&spec), root);
    for manual in &mut lsp(cx.editor()).manual {
        if manual.server == server.id() {
            manual.server = new.id();
            manual.alternative.spec = Arc::clone(&spec);
        }
    }
    for b in buffers {
        if let Some(c) = target(cx.editor(), b) {
            open(cx, b, &c, new.clone());
        }
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    let unit = reg.unit();
    reg.extension(Lsp {
        registry: Registry::builtin(),
        unit,
        ..Lsp::default()
    });
    reg.extension(ServerLookup(|core, b| {
        Box::pin(async move {
            let _ = wait_for_lookup(&core, Some(b), &CancelToken::detached()).await;
        })
    }));
    let global = |kind, callback: Hook| subscription(unit, Scope::Global, kind, callback);
    subscribe_with(
        reg,
        global(EventKind::Feature(Arc::from(VISITED)), on_visited),
        SubOptions::default(),
    );
    subscribe_with(
        reg,
        global(EventKind::Feature(Arc::from(RENAMED)), on_renamed),
        SubOptions::default(),
    );
    reg.on(global(
        EventKind::Feature(ned_core::project::root::CHANGED.into()),
        on_root_changed,
    ));
    reg.on(global(EventKind::BufferKilled, on_killed));
    reg.on(global(EventKind::BufferModeChanged, on_mode_changed));
    reg.on(global(
        EventKind::Feature(Arc::from(LOADED_EVENT)),
        on_project_loaded,
    ));
    const FAILED_LOOKUP: &str = "lsp.lookup_unsuccessful";
    ned_core::keymap::map::define_predicate(
        reg,
        FAILED_LOOKUP,
        ned_core::keymap::map::Predicate::Key(|ctx| lookup_unsuccessful(ctx.editor(), ctx.buffer())),
    )?;
    reg.command(CommandDef::at(
        ned_core::command::StaticPlace::States(&[FAILED_LOOKUP]),
        "lsp.retry_lookup",
        "After an unsuccessful language server lookup: look for this buffer's server again.",
        Handler::Sync(retry_lookup),
    ))?;
    reg.command(CommandDef::anywhere(
        "lsp.restart",
        "Restart the language server of this buffer. The mode line shows lookup and startup until it is ready.",
        Handler::Sync(restart),
    ))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookup_ends_on_result_stop_kill_and_task_drop() {
        use ned_app::headless::{Harness, HarnessOpts};
        use ned_core::Handle;

        let mut h = Harness::new(HarnessOpts::default()).expect("headless editor");
        let b = h.update(|cx| {
            let ed = cx.editor();
            let frame = ed.focused_frame().expect("frame");
            ed.views[ed.focused_view(frame).expect("view")].buffer
        });
        let begin = |h: &mut Harness| h.update(|cx| Probe::begin(cx, b, None, true));
        let active = |h: &Harness| h.core().read(|r| lookup_for(r.editor(), b).is_some()).unwrap();

        for found in [true, false] {
            let probe = begin(&mut h);
            let result = h.run("lookup", move |_| probe.run(std::future::ready(found)));
            assert_eq!(result.unwrap().unwrap(), (found, false));
            assert!(!active(&h));
        }

        let slow = begin(&mut h);
        let cancel = slow.cancel.clone();
        let completion = h.run("slow lookup", move |_| slow.run(std::future::pending::<()>()));
        assert!(completion.is_none());
        let announced = |h: &Harness| {
            h.core()
                .read(|r| {
                    r.editor()
                        .messages
                        .lines()
                        .any(|line| line.starts_with("[lsp] Looking for a language server"))
                })
                .unwrap()
        };
        h.advance(Duration::from_millis(199));
        assert!(!announced(&h));
        h.advance(Duration::from_millis(1));
        assert!(announced(&h));
        h.update(|cx| {
            cancel_lookup(cx.editor(), b);
        });
        assert!(cancel.is_cancelled() && !active(&h));

        let stopped = begin(&mut h);
        h.update(|cx| assert!(stop_buffer(cx, b)));
        assert!(!active(&h));
        let next = begin(&mut h);
        let result = h.run("stopped lookup", move |_| stopped.run(std::future::ready(())));
        assert!(matches!(result, Some(Err(CmdError::Cancelled))));
        assert!(active(&h), "a stopped probe cannot take down its replacement");

        h.update(|cx| {
            on_killed(cx, &[Value::Handle(Handle::Buffer(b))]).unwrap();
        });
        assert!(!active(&h));
        assert!(next.cancel.is_cancelled());
        h.update(|cx| drop(Probe::begin(cx, b, None, true)));
        assert!(!active(&h));
    }

    #[test]
    fn requests_join_only_their_buffers_lookup_and_can_leave_independently() {
        use futures_util::{FutureExt, poll};
        use ned_app::headless::{Harness, HarnessOpts};

        let mut h = Harness::new(HarnessOpts::default()).unwrap();
        h.run("lookup waiters", |core| async move {
            let b = BufferId::default();
            let (other, [probe, _other_probe]) = core
                .update(|cx| {
                    let other = cx
                        .editor()
                        .buffers
                        .iter()
                        .map(|(id, _)| id)
                        .find(|id| *id != b)
                        .unwrap();
                    let probes = [b, other].map(|id| Probe::begin(cx, id, None, true));
                    (other, probes)
                })
                .unwrap();
            let cancel = CancelToken::detached();
            let mut request = Box::pin(prepare(&core, b, &cancel));
            assert!(poll!(&mut request).is_pending());
            cancel.cancel();
            assert!(matches!(request.await, Err(CmdError::Cancelled)));
            assert!(core.read(|r| looking_up(r.editor(), b)).unwrap());
            let keep = CancelToken::never();
            let mut waiting = Box::pin(wait_for_lookup(&core, Some(b), &keep));
            assert!(poll!(&mut waiting).is_pending());
            core.update(|cx| finish_lookup(cx.editor(), probe.id)).unwrap();
            drop(probe);
            assert!(waiting.now_or_never().unwrap().is_ok());
            assert!(core.read(|r| looking_up(r.editor(), other)).unwrap());
        })
        .unwrap();
    }

    #[test]
    fn the_largest_server_line_leads_to_the_end_of_the_file() {
        let text = Text::from("one\ntwo");
        let at = loc_pos(Position::new(u32::MAX, 0), PositionEncoding::Utf16);
        assert!(matches!(at, LocPos::Server { line: u32::MAX, .. }));
        assert_eq!(ned_core::list::target::byte_of(&text, at), text.len());
    }
}
