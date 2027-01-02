// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Resume sessions from saved commands or agent transcripts. Always validate a saved command
//! before launch so a session file cannot start an arbitrary program.

use std::ffi::OsString;
use std::io::{BufRead as _, BufReader, Read, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::SystemTime;

use ned_base::{BufferId, CancelToken, Prio, SessionId, ViewId};
use ned_complete::session::{self as picker, Choice, SessionSpec, SortOrder};
use ned_complete::source::{
    Candidate, CandidateBatch, CandidateSink, Category, SourceRequest, StreamingSource,
};
use ned_core::buffer::name;
use ned_core::command::args::cancellable;
use ned_core::command::def::{CmdResult, CommandDef, Handler};
use ned_core::command::invocation::Invocation;
use ned_core::list::Target;
use ned_core::option::opt;
use ned_core::prompt::Asker;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::session::RESUME_AGENTS;
use ned_core::session::recipe::{self, BufferRecipe, RestoreFuture, Restoring, Saver, text_field};
use ned_core::shell::ShellKind;
use ned_core::{AsyncCx, CmdError, Cx, Editor};
use ned_git::checkpoint::CheckpointRef;
use ned_platform::dirs::Dirs;
use ned_term::manager::Placement;
use serde_json::{Value as Json, json};

use crate::acp::{buffer, launch, preferences, sessions};
use crate::git::Place;
use crate::hub::{self, AgentSpec, Request};
use crate::session::{ResumeSpec, Surface};

const MAX_ID: usize = 128;

const FORMS: [(&str, &[&str]); 2] = [("claude", &["--resume"]), ("codex", &["resume"])];

/// A leading `-` would let a session id pass as an option.
pub(crate) fn plain(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_ID
        && !id.starts_with('-')
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub fn spec(kind: &str, native_id: &str, cwd: Option<&Path>) -> Option<ResumeSpec> {
    let (_, args) = FORMS.iter().find(|(agent, _)| *agent == kind)?;
    if !plain(native_id) {
        return None;
    }
    let mut argv = vec![OsString::from(crate::detect::executable(kind))];
    argv.extend(args.iter().map(OsString::from));
    argv.push(OsString::from(native_id));
    Some(ResumeSpec {
        argv,
        cwd: cwd?.to_path_buf(),
    })
}

pub fn validate(spec: &ResumeSpec) -> Option<&'static str> {
    validated_session(spec).map(|(kind, _)| kind)
}

fn validated_session(spec: &ResumeSpec) -> Option<(&'static str, &str)> {
    let words: Vec<&str> = spec.argv.iter().map(|w| w.to_str()).collect::<Option<_>>()?;
    let (program, rest) = words.split_first()?;
    let (id, args) = rest.split_last()?;
    let (kind, _) = FORMS
        .iter()
        .find(|(kind, form)| crate::detect::executable(kind) == *program && *form == args)?;
    (plain(id) && spec.cwd.is_absolute()).then_some((*kind, *id))
}

pub fn restore(cx: &mut Cx<'_>, spec: &ResumeSpec, placement: Placement) -> Result<SessionId, CmdError> {
    restore_with_names(cx, spec, placement, None)
}

fn review_key(kind: &str, native: &str, cwd: &Path) -> String {
    let cwd = ned_platform::fs::rescue_format::path_field(cwd);
    format!("terminal/{kind}/{native}/{cwd}")
}

pub(crate) fn remember_review(cx: &mut Cx<'_>, id: SessionId, at: &CheckpointRef) {
    let Some(session) = hub::session_ref(cx.editor(), id) else {
        return;
    };
    if let Some(spec) = &session.resume
        && session.cli_session_id() == Some(&at.session)
    {
        let key = review_key(&session.kind, &at.session, &spec.cwd);
        preferences::remember_review(&cx.services().store, key, at);
    }
}

fn restore_with_names(
    cx: &mut Cx<'_>,
    spec: &ResumeSpec,
    placement: Placement,
    saved: Option<&Restoring>,
) -> Result<SessionId, CmdError> {
    let (kind, native) =
        validated_session(spec).ok_or_else(|| CmdError::user("Not an agent's resume command"))?;
    // A hook can identify a running conversation while the picker is open.
    if let Some((id, b)) = running(cx.editor(), kind, native) {
        if placement != Placement::Hidden {
            ned_term::placement::show(cx, b, placement)
                .ok_or_else(|| CmdError::user("No window to show the agent in"))?;
        }
        return Ok(id);
    }
    hub::start_with_names(
        cx,
        AgentSpec {
            kind: kind.into(),
            argv: spec.argv.clone(),
            cwd: spec.cwd.clone(),
            project: saved
                .and_then(|what| text_field(&what.data, "project"))
                .map(PathBuf::from),
            placement,
        },
        saved,
    )
}

/// Restart reuses the buffer and the resolved executable, even if the override
/// or the active conversation changed since launch.
struct LaunchSession(Arc<str>);

pub(crate) fn remember_command(ed: &mut Editor, b: BufferId, kind: &str, spec: &ResumeSpec) {
    if let Some((agent, native)) = validated_session(spec)
        && agent == kind
        && let Some(buffer) = ed.buffers.get_mut(b)
    {
        buffer.ext.insert(LaunchSession(native.into()));
    }
}

pub(crate) fn restore_review(cx: &mut Cx<'_>, id: SessionId, native: &str) {
    let ed = cx.editor();
    let key = hub::session_ref(ed, id).and_then(|s| {
        let cwd = hub::cwd(ed, id).or(s.project.as_deref())?;
        Some(review_key(&s.kind, native, cwd))
    });
    let base = key
        .and_then(|key| preferences::review_base(&cx.services().store, &key))
        .filter(|at| at.session.as_ref() == native);
    hub::restore_review_base(cx.editor(), id, base);
}

/// A direct launch or restart can be saved or reviewed before the agent's first event.
pub(crate) fn link_command(cx: &mut Cx<'_>, id: SessionId, b: BufferId) {
    if let Some(native) = cx
        .editor()
        .buffers
        .get(b)
        .and_then(|buffer| buffer.ext.get::<LaunchSession>())
        .map(|session| Arc::clone(&session.0))
    {
        restore_review(cx, id, &native);
        hub::link_native(cx, id, &native);
    }
}

pub fn command_line(spec: &ResumeSpec, kind: ShellKind) -> String {
    let mut argv = spec.argv.iter();
    let program = argv
        .next()
        .map_or_else(String::new, |w| kind.command_word(&w.to_string_lossy()));
    let words = std::iter::once(program)
        .chain(argv.map(|w| kind.quote(&w.to_string_lossy())))
        .collect::<Vec<_>>();
    ned_term::api::command_line(kind, &words.join(" "), Some(&spec.cwd), false)
}

const CACHED_TRANSCRIPTS: usize = 200;

const HEAD_BYTES: u64 = 64 * 1024;

const TAIL_BYTES: u64 = 1024 * 1024;

const TITLE_CHARS: usize = 60;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resumable {
    pub acp: bool,
    pub kind: Arc<str>,
    pub native_id: String,
    pub cwd: PathBuf,
    /// Its first prompt, cut short; empty when unknown.
    pub title: String,
    pub modified: Option<SystemTime>,
    pub name: Option<String>,
    pub outside: bool,
}

impl Resumable {
    fn line(&self, project: &str) -> String {
        let short: String = if self.acp {
            let start = self.native_id.char_indices().rev().nth(7).map_or(0, |(i, _)| i);
            self.native_id[start..].to_owned()
        } else {
            self.native_id.chars().take(8).collect()
        };
        let outside = if self.outside { ", outside ned" } else { "" };
        let name = self
            .name
            .clone()
            .unwrap_or_else(|| format!("{project}/{}", self.kind));
        if self.acp {
            format!("{name}  ({short}, ACP)  {}", self.title)
        } else {
            format!("{name}  {}  ({short}{outside})", self.title)
        }
    }
}

pub fn transcript_head(head: &str) -> Option<(PathBuf, String)> {
    read_head(head.as_bytes())
}

fn read_head(reader: impl Read) -> Option<(PathBuf, String)> {
    let mut reader = BufReader::new(reader.take(HEAD_BYTES));
    let mut head = Head::default();
    let mut line = Vec::new();
    loop {
        line.clear();
        if !matches!(reader.read_until(b'\n', &mut line), Ok(n) if n > 0) || head.line(&line) {
            break;
        }
        if line.last() != Some(&b'\n') {
            // A large pasted prompt can exceed the budget but still include the directory.
            head.cut(&line);
            break;
        }
    }
    Some((head.cwd?, head.title.unwrap_or_default()))
}

#[derive(Default)]
struct Head {
    cwd: Option<PathBuf>,
    title: Option<String>,
}

impl Head {
    fn line(&mut self, line: &[u8]) -> bool {
        if let Ok(entry) = serde_json::from_slice::<Json>(line) {
            if self.cwd.is_none() {
                self.cwd = entry
                    .get("cwd")
                    .and_then(Json::as_str)
                    .map(PathBuf::from)
                    .filter(|d| d.is_absolute());
            }
            if self.title.is_none() && entry.get("type").and_then(Json::as_str) == Some("user") {
                self.title = prompt_text(entry.get("message").and_then(|m| m.get("content")));
            }
        }
        self.cwd.is_some() && self.title.is_some()
    }

    fn cut(&mut self, line: &[u8]) {
        const KEY: &[u8] = b"\"cwd\":";
        if self.cwd.is_some() {
            return;
        }
        let Some(at) = line.windows(KEY.len()).position(|w| w == KEY) else {
            return;
        };
        let value = &line[at + KEY.len()..];
        let mut escaped = false;
        let close = value.iter().skip(1).position(|&c| {
            let ends = c == b'"' && !escaped;
            escaped = c == b'\\' && !escaped;
            ends
        });
        if let (Some(b'"'), Some(close)) = (value.first(), close) {
            self.cwd = serde_json::from_slice::<String>(&value[..close + 2])
                .ok()
                .map(PathBuf::from)
                .filter(|d| d.is_absolute());
        }
    }
}

fn prompt_text(content: Option<&Json>) -> Option<String> {
    let text = match content? {
        Json::String(s) => s.as_str(),
        Json::Array(blocks) => blocks
            .iter()
            .find(|b| b.get("type").and_then(Json::as_str) == Some("text"))?
            .get("text")?
            .as_str()?,
        _ => return None,
    };
    let short = short_title(text);
    (!short.is_empty()).then_some(short)
}

/// A single line of a conversation title for the picker.
pub(crate) fn short_title(text: &str) -> String {
    let mut line = text
        .split_whitespace()
        .flat_map(|word| std::iter::once(' ').chain(word.chars()))
        .skip(1);
    let mut short: String = line.by_ref().take(TITLE_CHARS).collect();
    if line.next().is_some() {
        short.push('…');
    }
    short
}

#[expect(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "runs on the CPU pool's I/O class, never on the core"
)]
fn transcripts(
    config: &Path,
    cancel: &CancelToken,
    cache: &TranscriptCache,
    rows: Option<&tokio::sync::mpsc::Sender<Resumable>>,
) {
    let mut files = std::collections::BTreeMap::new();
    let mut order = 0usize;
    for project in std::fs::read_dir(config.join("projects"))
        .into_iter()
        .flatten()
        .flatten()
    {
        if cancel.is_cancelled() {
            return;
        }
        for entry in std::fs::read_dir(project.path()).into_iter().flatten().flatten() {
            if cancel.is_cancelled() {
                return;
            }
            let path = entry.path();
            let Some(id) = path
                .file_stem()
                .and_then(|s| s.to_str())
                .filter(|_| path.extension().is_some_and(|x| x == "jsonl"))
                .filter(|id| plain(id))
                .map(str::to_owned)
            else {
                continue;
            };
            // Claude stores per-session directories beside the transcripts.
            if let Ok(modified) = entry.metadata().and_then(|m| m.modified()) {
                files.insert((std::cmp::Reverse(modified), order), (modified, id, path));
                order += 1;
                // Background warming reads only the cache. A picker searches the entire history.
                if rows.is_none() && files.len() > CACHED_TRANSCRIPTS {
                    files.pop_last();
                }
            }
        }
    }
    if cancel.is_cancelled() {
        return;
    }
    {
        let paths: rustc_hash::FxHashSet<_> = files
            .values()
            .take(CACHED_TRANSCRIPTS)
            .map(|f| f.2.as_path())
            .collect();
        cache.0.lock().retain(|path, _| paths.contains(path.as_path()));
    }
    for (index, (modified, native_id, path)) in files.into_values().enumerate() {
        if cancel.is_cancelled() {
            return;
        }
        let cached = cache
            .0
            .lock()
            .get(&path)
            .filter(|r| r.modified == Some(modified))
            .cloned();
        let row = match cached {
            Some(row) => row,
            None => {
                let Some((cwd, title)) = std::fs::File::open(&path).ok().and_then(read_head) else {
                    continue;
                };
                let row = Resumable {
                    acp: false,
                    kind: Arc::from("claude"),
                    native_id,
                    cwd,
                    title,
                    modified: Some(modified),
                    name: None,
                    outside: false,
                };
                if index < CACHED_TRANSCRIPTS {
                    cache.0.lock().insert(path, row.clone());
                }
                row
            }
        };
        if let Some(rows) = rows
            && rows.blocking_send(row).is_err()
        {
            return;
        }
    }
}

#[derive(Clone, Default)]
struct TranscriptCache(Arc<parking_lot::Mutex<rustc_hash::FxHashMap<PathBuf, Resumable>>>);

/// The hook may have truncated the reply, or a restart may have lost it.
pub(crate) async fn last_reply(core: &AsyncCx, native_id: Arc<str>) -> Result<Option<String>, CmdError> {
    let Some(config) = claude_config(core)?.filter(|_| plain(&native_id)) else {
        return Ok(None);
    };
    core.services()
        .cpu
        .run(Prio::Io, CancelToken::detached(), move |_| {
            transcript_reply(&config, &native_id)
        })
        .await
        .map_err(|_| CmdError::Cancelled)
}

#[expect(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "runs on the CPU pool's I/O class, never on the core"
)]
fn transcript_reply(config: &Path, native_id: &str) -> Option<String> {
    let name = format!("{native_id}.jsonl");
    let mut file = std::fs::read_dir(config.join("projects"))
        .ok()?
        .flatten()
        .find_map(|project| std::fs::File::open(project.path().join(&name)).ok())?;
    let len = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(TAIL_BYTES))).ok()?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail).ok()?;
    // The tail may start mid-line. `last_assistant_text` skips lines that fail to parse.
    last_assistant_text(&String::from_utf8_lossy(&tail))
}

pub fn last_assistant_text(tail: &str) -> Option<String> {
    tail.lines()
        .rev()
        .filter(|line| line.contains("\"assistant\""))
        .filter_map(|line| serde_json::from_str::<Json>(line).ok())
        .filter(|entry| entry.get("type").and_then(Json::as_str) == Some("assistant"))
        .find_map(|entry| reply_text(entry.get("message")?.get("content")?))
}

fn reply_text(content: &Json) -> Option<String> {
    let text = match content {
        Json::String(s) => s.clone(),
        Json::Array(blocks) => blocks
            .iter()
            .filter(|b| b.get("type").and_then(Json::as_str) == Some("text"))
            .filter_map(|b| b.get("text")?.as_str())
            .collect::<Vec<_>>()
            .join("\n\n"),
        _ => return None,
    };
    (!text.trim().is_empty()).then_some(text)
}

fn claude_config(core: &AsyncCx) -> Result<Option<PathBuf>, CmdError> {
    let env = Arc::clone(&core.services().env);
    Ok(core.read(|r| {
        r.editor()
            .ext
            .get::<Dirs>()
            .and_then(|dirs| crate::claude::config_dir_for(dirs, env.base()))
    })?)
}

pub(crate) fn running(ed: &Editor, kind: &str, native: &str) -> Option<(SessionId, BufferId)> {
    if let Some(id) = hub::find_native(ed, kind, native)
        && let Some(surface) = hub::surface_of(ed, id)
        && let Some(b) = surface.buffer()
        && (!matches!(surface, Surface::Acp(_)) || sessions::running(ed, b))
    {
        return Some((id, b));
    }
    // An adapter id can identify a running conversation here even when a CLI hook uses another id.
    hub::each(ed).find_map(|s| match s.surface {
        Surface::Acp(b)
            if &*s.kind == kind && s.native_id.as_deref() == Some(native) && sessions::running(ed, b) =>
        {
            Some((s.id, b))
        }
        _ => None,
    })
}

/// External sessions to offer before reading transcripts.
fn outside_sessions(ed: &Editor) -> Vec<Resumable> {
    let mut outside = Vec::new();
    for s in hub::sessions(ed) {
        if s.surface != Surface::External {
            continue;
        }
        let (Some(native), Some(spec)) = (s.native_id.as_deref(), s.resume.as_ref()) else {
            continue;
        };
        if running(ed, &s.kind, native).is_none() {
            outside.push(Resumable {
                acp: false,
                kind: Arc::clone(&s.kind),
                native_id: native.to_owned(),
                cwd: spec.cwd.clone(),
                title: String::new(),
                modified: None,
                name: Some(s.name(ed)),
                outside: true,
            });
        }
    }
    outside
}

pub(crate) fn candidate(ed: &Editor, row: Resumable) -> Candidate {
    let project = ned_core::project::root::display_name(ed, &row.cwd);
    let key = if row.acp {
        format!("acp/{:?}", (&row.kind, &row.native_id, &row.cwd))
    } else {
        format!("{}/{}", row.kind, row.native_id)
    };
    let mut item = Candidate::new(buffer::shown(&row.line(&project))).with_key(key);
    if row.acp {
        item = item.with_dir(buffer::shown(&ned_core::files::visit::abbreviate(&row.cwd)));
    }
    if let Some(modified) = row.modified {
        item = item.with_annotation(crate::list::row::age_text(modified.elapsed().unwrap_or_default()));
    }
    item.with_target(Target::Custom(Arc::new(row)))
}

async fn transcript_rows(
    core: &AsyncCx,
    config: Option<PathBuf>,
    cache: TranscriptCache,
    token: &CancelToken,
    sink: &CandidateSink,
    outside: &[Resumable],
) -> bool {
    let mut any = false;
    if let Some(config) = config {
        let (send, mut rows) = tokio::sync::mpsc::channel(32);
        let read = core.services().cpu.run(Prio::Io, token.clone(), move |cancel| {
            transcripts(&config, cancel, &cache, Some(&send));
        });
        while let Ok(Some(mut row)) = cancellable(token, rows.recv()).await {
            if token.is_cancelled() {
                return any;
            }
            if let Some(known) = outside
                .iter()
                .find(|r| r.kind == row.kind && r.native_id == row.native_id)
            {
                row.cwd.clone_from(&known.cwd);
                row.name.clone_from(&known.name);
                row.outside = true;
            }
            let Ok(item) = core.read(|r| {
                running(r.editor(), &row.kind, &row.native_id)
                    .is_none()
                    .then(|| candidate(r.editor(), row))
            }) else {
                return any;
            };
            let Some(item) = item else { continue };
            any = true;
            if sink.push(CandidateBatch(vec![item])).await.is_err() {
                return any;
            }
        }
        let _ = read.await;
    }
    any
}

async fn pick_session(
    core: &AsyncCx,
    inv: &Invocation,
    page: Option<sessions::More>,
) -> Result<ned_base::Payload, CmdError> {
    let config = claude_config(core)?;
    let kinds = core.read(|r| {
        let ed = r.editor();
        if ned_core::view::directory_of(ed, inv.view, inv.buffer)
            .is_some_and(ned_platform::fs::ssh::is_remote)
        {
            return Vec::new();
        }
        opt(ed, launch::USE_ACP, inv.buffer, inv.view)
    })?;
    let cache = core.update(|cx| cx.editor().ext.get_or_default::<TranscriptCache>().clone())?;
    let source = StreamingSource::new(
        "agents.resume",
        "Reading agent conversations…",
        Category::Text,
        move |req: SourceRequest, sink: CandidateSink, core: AsyncCx| {
            let (cache, config, kinds) = (cache.clone(), config.clone(), kinds.clone());
            let page = page.clone();
            async move {
                if let Some(page) = page {
                    sessions::list(&core, vec![page.kind], Some(page.next), &sink, &req.cancel).await;
                    return;
                }
                let Ok((outside, known)) = core.read(|r| {
                    let outside = outside_sessions(r.editor());
                    let cached = cache.0.lock();
                    let known = outside
                        .iter()
                        .cloned()
                        .map(|mut row| {
                            if let Some(header) = cached
                                .values()
                                .find(|c| c.kind == row.kind && c.native_id == row.native_id)
                            {
                                row.title.clone_from(&header.title);
                            }
                            candidate(r.editor(), row)
                        })
                        .collect::<Vec<_>>();
                    (outside, known)
                }) else {
                    return;
                };
                let any = !known.is_empty();
                if any && sink.push(CandidateBatch(known)).await.is_err() {
                    return;
                }
                let token = req.cancel.clone();
                let (terminal, acp) = futures_util::future::join(
                    transcript_rows(&core, config, cache, &token, &sink, &outside),
                    sessions::list(&core, kinds, None, &sink, &token),
                )
                .await;
                if !any && !terminal && !acp && !token.is_cancelled() {
                    picker::report(
                        &core.services().core,
                        &token,
                        picker::SearchReport::Failed("No agent sessions to resume".into()),
                    );
                }
            }
        },
    );
    let spec = SessionSpec {
        sort: SortOrder::Store,
        require_match: true,
        ..SessionSpec::new("Resume agent session: ", Rc::new(source))
    };
    let Choice::Candidate(picked) = picker::pick(core, Asker::of(inv), spec).await? else {
        return Err(CmdError::Quit);
    };
    let Some(Target::Custom(payload)) = picked.target else {
        return Err(CmdError::user("No session selected"));
    };
    Ok(payload)
}

async fn resume_command(core: AsyncCx, inv: Invocation) -> CmdResult {
    let mut more = None;
    let r = loop {
        let payload = pick_session(&core, &inv, more).await?;
        if let Some(page) = payload.downcast_ref::<sessions::More>() {
            more = Some(page.clone());
            continue;
        }
        break payload
            .downcast_ref::<Resumable>()
            .cloned()
            .ok_or_else(|| CmdError::user("No session selected"))?;
    };
    if r.acp {
        return sessions::pick(&core, &inv, &r).await;
    }
    let resume = spec_of(&r)?;
    let (origin, place) = core.update(|cx| (Place::source(cx.editor(), &inv), Place::now(cx.editor())))?;
    core.interruptible(&inv, preferences::load(&core.services().store))
        .await?;
    let id = core.update(|cx| {
        let request = Request {
            kind: Some(Arc::clone(&r.kind)),
            argv: Vec::new(),
            cwd: Some(resume.cwd.clone()),
            project: None,
            placement: None,
        };
        let placement = if origin.is_some()
            && place.undisturbed(cx.editor())
            && Place::source(cx.editor(), &inv) == origin
        {
            hub::spec_for(cx.editor(), request)?.placement
        } else {
            Placement::Hidden
        };
        let back = (placement != Placement::Hidden)
            .then(|| crate::context::start_origin(cx.editor(), inv.view, inv.buffer))
            .transpose()?;
        let id = restore(cx, &resume, placement)?;
        if let Some(back) = back {
            crate::context::show_recipient(cx, crate::live::VisitFrom::Saved(back), id)?;
        }
        Ok::<_, CmdError>(id)
    })??;
    let label = core.read(|r| hub::name_of(r.editor(), id))?.unwrap_or_default();
    core.update(|cx| cx.editor().message_literal(format!("→ {label}: resumed")))?;
    Ok(())
}

fn spec_of(r: &Resumable) -> Result<ResumeSpec, CmdError> {
    spec(&r.kind, &r.native_id, Some(&r.cwd))
        .ok_or_else(|| CmdError::user(format!("{} sessions cannot be resumed", r.kind)))
}

fn resume_of(ed: &Editor, b: BufferId) -> Option<&ResumeSpec> {
    hub::for_buffer(ed, b)?.resume.as_ref()
}

/// Only a terminal records a command, even when a hook also named the ACP agent's session.
fn save(ed: &Editor, b: BufferId) -> Option<Json> {
    if buffer::thread(ed, b).is_some() {
        return sessions::save(ed, b);
    }
    let spec = resume_of(ed, b)?;
    let argv: Vec<String> = spec
        .argv
        .iter()
        .map(|w| w.to_string_lossy().into_owned())
        .collect();
    let name = ed.buffers.get(b).map(|buffer| buffer.name().to_string());
    Some(json!({
        "argv": argv,
        "cwd": spec.cwd.to_string_lossy(),
        "name": name,
        "project": hub::for_buffer(ed, b).and_then(|s| s.project.as_deref()).map(|p| p.to_string_lossy()),
        "task": hub::session_in(ed, b).and_then(|id| crate::list::prompted(ed, id)).as_deref(),
        "program": "agent",
    }))
}

fn recorded_argv(data: &Json) -> Option<Vec<String>> {
    data.get("argv")?
        .as_array()?
        .iter()
        .map(|w| w.as_str().map(str::to_owned))
        .collect()
}

pub fn resumes(wanted: bool, argv: &[String], cwd: &Path) -> Option<ResumeSpec> {
    let spec = ResumeSpec {
        argv: argv.iter().map(OsString::from).collect(),
        cwd: cwd.to_path_buf(),
    };
    (wanted && recipe::validate_argv(argv).is_ok() && validate(&spec).is_some()).then_some(spec)
}

/// A shell may offer the saved command as input. Only a validated resume may run automatically.
fn restore_buffer(core: AsyncCx, mut what: Restoring) -> RestoreFuture {
    Box::pin(async move {
        let wanted = core
            .read(|r| opt(r.editor(), RESUME_AGENTS, BufferId::default(), ViewId::default()))
            .map_err(|err| err.to_string())?;
        if what.data.get("acp").is_some() {
            return sessions::restore(&core, &what, wanted)
                .await
                .map_err(|err| err.to_string());
        }
        let argv = recorded_argv(&what.data).unwrap_or_default();
        let cwd = text_field(&what.data, "cwd")
            .map(PathBuf::from)
            .unwrap_or_default();
        if let Some(spec) = resumes(wanted, &argv, &cwd) {
            preferences::load(&core.services().store).await;
            let session = core
                .update(|cx| restore_with_names(cx, &spec, Placement::Hidden, Some(&what)))
                .map_err(|err| err.to_string())?
                .map_err(|err| err.to_string())?;
            if let Some(task) = text_field(&what.data, "task") {
                core.update(|cx| crate::list::note_prompt(cx, session, task))
                    .map_err(|err| err.to_string())?;
            }
            return core
                .read(|r| hub::surface_of(r.editor(), session).and_then(Surface::buffer))
                .map_err(|err| err.to_string())?
                .ok_or_else(|| "the agent's terminal is gone".to_owned());
        }
        let name = text_field(&what.data, "name")
            .map_or("agent", terminal_name)
            .to_owned();
        what.data = json!({ "cwd": cwd.to_string_lossy(), "argv": argv, "name": name, "program": "agent", "project": what.data.get("project") });
        ned_term::session::restore(core, what).await
    })
}

/// Terminal restore adds the project prefix and disambiguating suffix again.
fn terminal_name(title: &str) -> &str {
    name::without_suffix(title.rsplit('/').next().unwrap_or(title))
}

pub(crate) fn warm(cx: &mut Cx<'_>, config: PathBuf) {
    let cache = cx.editor().ext.get_or_default::<TranscriptCache>().clone();
    let job = cx
        .services()
        .cpu
        .run(Prio::Io, CancelToken::detached(), move |cancel| {
            transcripts(&config, cancel, &cache, None)
        });
    cx.spawn(
        ned_core::runtime::TaskScope::Detached,
        "agents.transcripts",
        move |_| {
            Box::pin(async move {
                let _ = job.await;
            })
        },
    );
}

/// Outrank the terminal recipe (priority 0) so a resumable agent keeps its session.
pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    recipe::define(
        reg,
        BufferRecipe {
            kind: Arc::from("agent"),
            priority: 10,
            claims: Rc::new(|ed, b| buffer::thread(ed, b.id).is_some() || resume_of(ed, b.id).is_some()),
            save: Saver::Rust(Rc::new(save)),
            restore: Rc::new(restore_buffer),
        },
    );
    reg.command(CommandDef::anywhere(
        "agents.resume",
        "Choose an earlier ACP conversation or terminal agent session to resume.",
        Handler::Async(|core, inv, _| Box::pin(resume_command(core, inv))),
    ))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use ned_platform::test_tools::abs;

    #[test]
    fn a_live_adapter_owns_its_transcript_even_if_the_picker_was_already_open() {
        use crate::acp::{prompt, session};

        let Some((mut h, id)) = session::tests::connected("options") else {
            return;
        };
        h.update(|cx| {
            let b = session::buffer_of(cx.editor(), id).expect("conversation");
            let spec = spec("codex", "process", hub::cwd(cx.editor(), id)).expect("resume command");
            hub::link_native(cx, id, "process");
            assert_eq!(running(cx.editor(), "codex", "process"), Some((id, b)));
            assert_eq!(running(cx.editor(), "codex", "fake-session-1"), Some((id, b)));
            assert_eq!(
                restore(cx, &spec, Placement::Hidden).expect("existing session"),
                id
            );
            assert_eq!(hub::each(cx.editor()).count(), 1);
            prompt::send(cx, id, "/script exit-mid-prompt", CancelToken::never(), None).expect("sent");
        });
        session::tests::wait_for_phase(&mut h, id, session::Phase::Ended);
        h.update(|cx| {
            assert_eq!(running(cx.editor(), "codex", "process"), None);
            assert_eq!(running(cx.editor(), "codex", "fake-session-1"), None);
        });
    }

    #[test]
    fn a_direct_codex_resume_can_be_saved_before_the_first_report() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        let cwd = h.fixture().dir().to_owned();
        h.update(|cx| {
            let id = hub::start(
                cx,
                AgentSpec {
                    kind: "codex".into(),
                    argv: ["codex", "resume", "abc"].map(OsString::from).into(),
                    cwd,
                    project: None,
                    placement: Placement::Hidden,
                },
            )
            .expect("terminal");
            let session = hub::session_ref(cx.editor(), id).expect("session");
            assert_eq!(session.native_id.as_deref(), Some("abc"));
            let b = session.surface.buffer().expect("terminal buffer");
            assert_eq!(
                save(cx.editor(), b).expect("resume recipe")["argv"],
                json!(["codex", "resume", "abc"])
            );
            hub::link_native(cx, id, "actual");
            assert_eq!(
                save(cx.editor(), b).expect("updated recipe")["argv"],
                json!(["codex", "resume", "actual"])
            );
        });
    }

    #[test]
    fn switching_terminal_conversations_isolates_checkpoints_and_restores_the_saved_base() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        let spec = spec("claude", "first", Some(h.fixture().dir())).expect("resume command");
        h.update(|cx| {
            let id = restore(cx, &spec, Placement::Hidden).expect("resumed terminal");
            let at = CheckpointRef {
                worktree: "side".into(),
                session: hub::checkpoint_key(cx.editor(), id).expect("first key"),
                n: 1,
            };
            hub::remember_worktree(cx.editor(), id, &at, &spec.cwd);
            hub::record_checkpoint(cx, id, at.clone());
            hub::set_review_base(cx, id, &at);
            remember_review(cx, id, &at);
            let pending = CancelToken::detached();
            hub::begin_prompt(cx.editor(), id, pending.clone());
            let turn = hub::review_turn(cx.editor(), id);
            hub::link_native(cx, id, "first");
            assert!(!pending.is_cancelled());
            assert_eq!(hub::review_base(cx.editor(), id).unwrap(), at);

            hub::link_native(cx, id, "second");
            assert!(pending.is_cancelled());
            assert_ne!(hub::review_turn(cx.editor(), id), turn);
            assert_eq!(hub::checkpoint_key(cx.editor(), id).as_deref(), Some("second"));
            assert!(hub::review_base(cx.editor(), id).is_err());
            assert!(hub::needs_review_base(cx.editor(), id));
            assert!(!crate::review::checkpoint::owns(cx.editor(), id, &at));

            // A Git write for the first conversation completed after the switch.
            hub::remember_worktree(cx.editor(), id, &at, &spec.cwd);
            hub::record_checkpoint(cx, id, at.clone());
            hub::set_review_base(cx, id, &at);
            assert!(hub::checkpoint_root(cx.editor(), id, &at).is_none());
            assert!(hub::session_ref(cx.editor(), id).unwrap().checkpoints.is_empty());
            assert!(hub::review_base(cx.editor(), id).is_err());

            hub::link_native(cx, id, "first");
            assert_eq!(hub::review_base(cx.editor(), id).unwrap(), at);
            assert!(!hub::needs_review_base(cx.editor(), id));
        });
    }

    #[test]
    fn a_resumed_terminal_looks_in_its_directory_until_the_first_capture() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        let spec = spec("claude", "turns", Some(h.fixture().dir())).expect("resume command");
        h.update(|cx| {
            let id = restore(cx, &spec, Placement::Hidden).expect("resumed terminal");
            let first = CheckpointRef {
                worktree: "side".into(),
                session: "turns".into(),
                n: 1,
            };
            assert!(crate::review::checkpoint::owns(cx.editor(), id, &first));
            assert!(hub::needs_review_base(cx.editor(), id));
            assert_eq!(
                hub::checkpoint_roots(cx.editor(), id, false),
                Some(vec![spec.cwd.clone()])
            );

            let side = spec.cwd.with_file_name("side");
            hub::link_native(cx, id, "turns");
            hub::begin_prompt(cx.editor(), id, CancelToken::detached());
            hub::remember_worktree(cx.editor(), id, &first, &side);
            hub::record_checkpoint(cx, id, CheckpointRef { n: 2, ..first });
            assert!(hub::needs_review_base(cx.editor(), id));
            assert_eq!(
                hub::checkpoint_roots(cx.editor(), id, false),
                Some(vec![side.clone()])
            );
            assert_eq!(
                hub::checkpoint_roots(cx.editor(), id, true),
                Some(vec![side, spec.cwd.clone()])
            );
        });
    }

    #[test]
    fn a_restore_resumes_only_a_valid_argv_when_asked() {
        let argv = |words: &[&str]| words.iter().map(|w| (*w).to_owned()).collect::<Vec<_>>();
        let p = abs("/p");
        let cwd = Path::new(&p);
        assert!(resumes(true, &argv(&["claude", "--resume", "abc"]), cwd).is_some());
        assert!(
            resumes(false, &argv(&["claude", "--resume", "abc"]), cwd).is_none(),
            "the option is off"
        );
        assert!(resumes(true, &argv(&["claude", "--resume", "a'b"]), cwd).is_none());
        assert!(resumes(true, &argv(&["bash", "-c", "x"]), cwd).is_none());
        assert!(resumes(true, &argv(&["claude", "--resume", "abc"]), Path::new("rel")).is_none());
    }

    #[test]
    fn only_resume_forms_ned_makes_validate() {
        let form = |argv: &[&str], cwd: &str| ResumeSpec {
            argv: argv.iter().map(OsString::from).collect(),
            cwd: PathBuf::from(if cwd.starts_with('/') {
                abs(cwd)
            } else {
                cwd.to_owned()
            }),
        };
        assert_eq!(
            validate(&form(&["claude", "--resume", "x"], "/p")),
            Some("claude")
        );
        assert_eq!(validate(&form(&["sh", "-c", "x"], "/p")), None);
        assert_eq!(validate(&form(&["claude", "--resume", "x;y"], "/p")), None);
        assert_eq!(validate(&form(&["claude", "--resume", "x"], "relative")), None);
        assert_eq!(
            validate(&form(&["claude", "--dangerously-skip-permissions", "x"], "/p")),
            None
        );
        assert_eq!(validate(&form(&["claude"], "/p")), None);
        for argv in [
            ["claude", "--resume", "--dangerously-skip-permissions"],
            ["codex", "resume", "--dangerously-bypass-approvals-and-sandbox"],
            ["codex", "resume", "--last"],
            ["codex", "resume", "-x"],
        ] {
            assert_eq!(validate(&form(&argv, "/p")), None, "{argv:?}");
            assert_eq!(
                spec(argv[0], argv[2], Some(Path::new(&abs("/p")))),
                None,
                "{argv:?}"
            );
        }
    }
}
