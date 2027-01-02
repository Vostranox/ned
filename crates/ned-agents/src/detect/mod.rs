// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Identify terminal agents and evaluate their screens. Only one pass runs per terminal.
//! A running command can silently exec another program, so keep probing until it finishes.
//! An idle shell needs no timer.

pub mod explain;
pub mod gates;
pub mod hysteresis;
pub mod identify;
pub mod manifest;
pub mod regions;
pub mod reply;

use std::hash::{Hash, Hasher};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ned_base::{BufferId, CancelToken, Prio, SessionId, TimerId, UnitId};
use ned_core::event::bus::BufferKinds;
use ned_core::event::kinds::EventKind;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::TaskScope;
use ned_core::value::{Callback, Handle, Value};
use ned_core::{AsyncCx, CmdError, Cx, Editor};
use ned_display::TermSource;
use ned_platform::proc::Group;
use ned_proc::ExitInfo;
use ned_term::manager::{self, Foreground, HintedForeground};
use ned_term::record::{OUTPUT_INTERVAL, TermEvent, TerminalShared};
use ned_vt::{PAGE_ROWS, Screen, TerminalBackend};
use rustc_hash::{FxHashMap, FxHasher};

use self::explain::Explain;
use self::hysteresis::{Decision, Hysteresis};
use self::manifest::{Detection, Manifest, Source};
use self::regions::Input;
use self::reply::{LastReply, ReplyCut};
use crate::api::AgentError;
use crate::arbiter::View;
use crate::session::{AgentState, StateSource, Surface};
use crate::{first_prompt, hub};

pub const PROBE_INTERVAL: Duration = Duration::from_secs(1);

pub const IDENTIFIED_PROBE_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Want {
    content: bool,
    probe: bool,
    /// Evaluate even if the screen did not change (a recheck, a hook).
    force: bool,
}

impl Want {
    fn merge(self, other: Want) -> Want {
        Want {
            content: self.content || other.content,
            probe: self.probe || other.probe,
            force: self.force || other.force,
        }
    }

    fn any(self) -> bool {
        self.content || self.probe || self.force
    }
}

#[derive(Default)]
struct Tracker {
    kind: Option<Arc<str>>,
    session: Option<SessionId>,
    /// ned launched this agent directly, so the foreground job cannot change its identity.
    fixed: bool,
    pid: Option<u32>,
    /// Its process start token distinguishes a reused foreground PID.
    start_token: Option<u64>,
    /// Ignore activity from an earlier PTY occupant or conversation.
    reports_since: u64,
    /// Last feed confirmed to belong to this process by a foreground probe.
    confirmed: u64,
    scanned: Option<u64>,
    digest: Option<u64>,
    hysteresis: Hysteresis,
    running: bool,
    wanted: Want,
    timer: Option<Check>,
    probed: Option<Instant>,
    passed: Option<Instant>,
}

#[derive(Default)]
pub(crate) struct Detector {
    trackers: FxHashMap<BufferId, Tracker>,
    user: FxHashMap<Arc<str>, Arc<Manifest>>,
    owners: ned_lua::unit::SlotOwners<Arc<str>, Option<Arc<Manifest>>>,
    revision: u64,
}

fn detector(ed: &mut Editor) -> &mut Detector {
    ed.ext.get_or_default::<Detector>()
}

fn tracker(ed: &mut Editor, b: BufferId) -> Option<&mut Tracker> {
    ed.ext.get_mut::<Detector>()?.trackers.get_mut(&b)
}

/// Only a visible prompt counts. An unknown screen can also yield idle.
pub(crate) fn idle_in_sight(ed: &Editor, b: BufferId) -> bool {
    ed.ext
        .get::<Detector>()
        .and_then(|d| d.trackers.get(&b)?.hysteresis.published())
        .is_some_and(|p| p.visible_idle && p.state == crate::session::AgentState::Idle)
}

pub fn label(ed: &Editor, name: &str) -> Option<Arc<str>> {
    if let Some(agent) = identify::agent(name) {
        return Some(Arc::from(agent.label));
    }
    user_manifest(ed, name).map(|m| Arc::clone(&m.id))
}

pub(crate) fn unknown_agent(kind: &str) -> CmdError {
    CmdError::UserLiteral(format!(
        "No agent called {kind}. Use a label from ned.agents.kinds() or register it with ned.agents.manifest()."
    ).into())
}

pub fn labels(ed: &Editor) -> Vec<Arc<str>> {
    let mut all: Vec<Arc<str>> = identify::AGENTS.iter().map(|a| Arc::from(a.label)).collect();
    if let Some(d) = ed.ext.get::<Detector>() {
        all.extend(d.user.keys().filter(|id| identify::agent(id).is_none()).cloned());
    }
    all.sort();
    all
}

pub fn executable(kind: &str) -> &str {
    identify::agent(kind).map_or(kind, |a| a.executable)
}

pub fn user_manifest(ed: &Editor, kind: &str) -> Option<Arc<Manifest>> {
    let user = &ed.ext.get::<Detector>()?.user;
    user.get(kind)
        .or_else(|| user.values().find(|m| m.names(kind)))
        .cloned()
}

/// First use compiles patterns, so call off the core.
fn manifest_of(user: Option<Arc<Manifest>>, kind: &str) -> Option<Arc<Manifest>> {
    user.or_else(|| manifest::bundled(kind))
}

pub async fn add_manifest(core: &AsyncCx, source: String) -> Result<Arc<str>, CmdError> {
    register_manifest(core, source, None, CancelToken::detached()).await
}

pub(crate) async fn register_manifest(
    core: &AsyncCx,
    source: String,
    unit: Option<UnitId>,
    cancel: CancelToken,
) -> Result<Arc<str>, CmdError> {
    let compiled = core
        .services()
        .cpu
        .run(Prio::Background, cancel.clone(), move |_| {
            Manifest::parse(&source, Source::User)
        })
        .await
        .map_err(|_| CmdError::Cancelled)?
        .map_err(|err| CmdError::user(format!("Invalid agent manifest: {err}")))?;
    let id = Arc::clone(&compiled.id);
    core.update(|cx| {
        let ed = cx.editor();
        if cancel.is_cancelled() || unit.is_some_and(|unit| !ed.units.is_open(unit)) {
            return Err(CmdError::Cancelled);
        }
        let d = detector(ed);
        let taken = d.user.values().filter(|m| m.id != id).find_map(|other| {
            let alias = compiled.aliases.iter().find(|a| other.aliases.contains(a))?;
            Some((Arc::clone(alias), Arc::clone(&other.id)))
        });
        if let Some((alias, other)) = taken {
            return Err(CmdError::user(format!(
                "Invalid agent manifest: alias {alias} is already an alias of agent {other}"
            )));
        }
        let previous = d.user.insert(Arc::clone(&id), Arc::new(compiled));
        if let Some(unit) = unit {
            d.owners.record(Arc::clone(&id), unit, previous);
            let id = Arc::clone(&id);
            ed.units.record(
                unit,
                Box::new(move |cx| {
                    let d = detector(cx.editor());
                    if let Some(previous) = d.owners.restore(&id, unit) {
                        if let Some(previous) = previous {
                            d.user.insert(id, previous);
                        } else {
                            d.user.remove(&id);
                        }
                        manifests_changed(cx);
                    }
                }),
            );
        } else {
            d.owners.forget(&id);
        }
        manifests_changed(cx);
        Ok(())
    })??;
    Ok(id)
}

fn manifests_changed(cx: &mut Cx<'_>) {
    let d = detector(cx.editor());
    d.revision += 1;
    // A changed alias can also identify a previously unknown process.
    let buffers = d.trackers.keys().copied().collect::<Vec<_>>();
    for b in buffers {
        recheck(cx, b);
    }
}

pub async fn explain_text(
    core: &AsyncCx,
    kind: &str,
    screen: String,
    title: String,
    progress: String,
) -> Result<Explain, CmdError> {
    let (label, user) = core.read(|r| {
        let ed = r.editor();
        (label(ed, kind), user_manifest(ed, kind))
    })?;
    let label = label.ok_or_else(|| unknown_agent(kind))?;
    core.services()
        .cpu
        .run(Prio::Background, CancelToken::detached(), move |_| {
            let manifest = manifest_of(user, &label)?;
            Some(explain::explain(
                &manifest,
                Input {
                    screen: &screen,
                    title: &title,
                    progress: &progress,
                },
            ))
        })
        .await
        .map_err(|_| CmdError::Cancelled)?
        .ok_or_else(|| CmdError::user(format!("No manifest for {kind}")))
}

pub async fn explain_session(core: &AsyncCx, id: SessionId) -> Result<Explain, CmdError> {
    let (shared, kind, since, user) = core
        .read(|r| {
            let ed = r.editor();
            let session = hub::session(ed, id)?;
            let b = session.surface.buffer()?;
            Some((
                manager::terminal(ed, b)?,
                Arc::clone(&session.kind),
                reports_since(ed, b),
                user_manifest(ed, &session.kind),
            ))
        })?
        .ok_or_else(no_terminal)?;
    core.services()
        .cpu
        .run(Prio::Io, CancelToken::detached(), move |_| {
            let manifest =
                manifest_of(user, &kind).ok_or_else(|| CmdError::user("No manifest for this agent"))?;
            let frame = read_frame(&shared, since, None, true)?;
            Ok(explain::explain(&manifest, frame.input()))
        })
        .await
        .map_err(|_| CmdError::Cancelled)?
}

fn reports_since(ed: &Editor, b: BufferId) -> u64 {
    ed.ext
        .get::<Detector>()
        .and_then(|d| d.trackers.get(&b))
        .map_or(0, |t| t.reports_since)
}

pub(crate) fn no_terminal() -> CmdError {
    CmdError::user("The agent does not run in a terminal of ned")
}

const REPLY_ROWS: [u32; 3] = [200, 2_000, 20_000];

pub(crate) struct Reading {
    pub(crate) text: String,
    buffer: BufferId,
    seq: u64,
}

impl Reading {
    pub(crate) fn holds(&self, ed: &Editor) -> bool {
        manager::terminal(ed, self.buffer).is_some_and(|shared| shared.content_seq() == self.seq)
    }
}

/// `None` means the terminal is still changing.
pub(crate) async fn read_reply(
    core: &AsyncCx,
    id: SessionId,
    cancel: &CancelToken,
) -> Result<Option<Reading>, CmdError> {
    let source = core
        .read(|r| {
            let ed = r.editor();
            let session = hub::session_ref(ed, id)?;
            let b = session.surface.buffer()?;
            Some(Arc::new(ReplySource {
                buffer: b,
                shared: manager::terminal(ed, b)?,
                kind: Arc::clone(&session.kind),
                name: session.name(ed),
                user: user_manifest(ed, &session.kind),
                since: reports_since(ed, b),
                own_terminal: hub::has_own_terminal(ed, id),
                reported: (session.source != Some(StateSource::Screen)).then_some(session.state),
            }))
        })?
        .ok_or_else(no_terminal)?;
    let read = Arc::clone(&source);
    let reading = core
        .services()
        .cpu
        .run(Prio::Io, cancel.clone(), move |_| read.read())
        .await??;
    // Another program can have taken the alternate screen since detection last ran.
    if reading.is_some() && !source.own_terminal && !source.in_front(core).await? {
        return Err(source.copy_in_terminal());
    }
    Ok(reading)
}

pub(crate) fn check_idle(state: AgentState, name: &str) -> Result<(), CmdError> {
    match state {
        AgentState::Working => Err(CmdError::user(format!(
            "{name} is working: insert its reply when it is done"
        ))),
        AgentState::Blocked => Err(CmdError::user(format!("{name} is blocked: answer it first"))),
        _ => Ok(()),
    }
}

struct ReplySource {
    buffer: BufferId,
    shared: Arc<TerminalShared>,
    kind: Arc<str>,
    name: String,
    user: Option<Arc<Manifest>>,
    since: u64,
    own_terminal: bool,
    reported: Option<AgentState>,
}

impl ReplySource {
    async fn in_front(&self, core: &AsyncCx) -> Result<bool, CmdError> {
        let leader = leader(&self.shared).await;
        let Some(fg) = manager::foreground_with_hint(core, self.buffer).await? else {
            return Ok(false);
        };
        core.read(|r| {
            let known = |name: &str| user_manifest(r.editor(), name).map(|m| m.id.to_string());
            job_agent(&fg.job, fg.hint.as_deref(), Some(fg.job.pid) == leader, &known)
                .is_some_and(|(found, _)| found == self.kind.as_ref())
        })
        .map_err(Into::into)
    }

    fn read(&self) -> Result<Option<Reading>, CmdError> {
        let Some(mut screen) = self.frame(None)? else {
            return Ok(None);
        };
        // Check reports only after establishing whose screen this is. Read screen state afresh below.
        if let Some(state) = self.reported {
            check_idle(state, &self.name)?;
        }
        let bundled = manifest::bundled(&self.kind);
        let manifest = self.user.as_ref().or(bundled.as_ref());
        // A user's manifest that only changes the states keeps the bundled cut.
        let cut = [&self.user, &bundled]
            .into_iter()
            .flatten()
            .find_map(|m| m.reply.as_ref());
        let (Some(manifest), Some(cut)) = (manifest, cut) else {
            return Err(CmdError::user(format!(
                "ned cannot tell {}'s reply from the rest of its terminal: copy it there",
                self.name
            )));
        };
        let detection = manifest.evaluate(screen.input());
        self.check_idle(detection.state, cut, &screen.text)?;
        if detection.skip || !cut.shows_all(&screen.text, screen.full_screen) {
            return Err(self.incomplete());
        }
        for rows in REPLY_ROWS {
            if !screen.from_top {
                let Some(recent) = self.frame(Some(rows))?.filter(|recent| recent.seq == screen.seq) else {
                    return Ok(None);
                };
                screen = recent;
            }
            match cut.last(&screen.text) {
                LastReply::Whole { reply, rest } => {
                    // A status line can look like a reply and scroll above a short window.
                    let state = manifest
                        .evaluate(Input {
                            screen: &rest,
                            ..screen.input()
                        })
                        .state;
                    self.check_idle(state, cut, &rest)?;
                    return Ok(Some(Reading {
                        text: reply,
                        buffer: self.buffer,
                        seq: screen.seq,
                    }));
                }
                LastReply::Missing if !screen.from_top => {}
                LastReply::Missing | LastReply::Partial => break,
            }
        }
        Err(self.incomplete())
    }

    /// A command mark can cover several programs. Never search a shell's primary screen.
    fn frame(&self, recent: Option<u32>) -> Result<Option<Frame>, CmdError> {
        match read_frame(&self.shared, self.since, recent, true) {
            Ok(frame) if !self.own_terminal && !frame.full_screen => Err(self.copy_in_terminal()),
            Ok(frame) => Ok((!frame.unfinished).then_some(frame)),
            Err(ReadError::Redrawn) => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    fn check_idle(&self, state: AgentState, cut: &ReplyCut, text: &str) -> Result<(), CmdError> {
        check_idle(state, &self.name)?;
        if cut.is_working(text) {
            check_idle(AgentState::Working, &self.name)?;
        }
        Ok(())
    }

    fn incomplete(&self) -> CmdError {
        CmdError::user(format!(
            "{} shows no complete reply: scroll to its end, make the window taller or copy it there",
            self.name
        ))
    }

    fn copy_in_terminal(&self) -> CmdError {
        CmdError::user(format!("Copy {}'s reply in terminal copy mode", self.name))
    }
}

/// Bound retries because a terminal can stream without a pause.
pub(crate) fn read_settled<T>(mut read: impl FnMut() -> Result<T, ReadError>) -> Result<T, CmdError> {
    let mut retries = 3;
    loop {
        match read() {
            Err(ReadError::Redrawn) if retries > 0 => retries -= 1,
            result => return result.map_err(Into::into),
        }
    }
}

pub(crate) struct SubmissionScreen {
    pub terminal: Arc<TerminalShared>,
    pub seq: u64,
    pub can_submit: bool,
    pub text: String,
}

/// Check the draft and permission rules against the same frame the writer will validate.
pub(crate) async fn submission_screen(core: &AsyncCx, id: SessionId) -> Result<SubmissionScreen, AgentError> {
    let mut input = core
        .update(|cx| {
            let b = hub::surface_of(cx.editor(), id)?.buffer()?;
            scan_input(cx, b, true)
        })?
        .filter(|i| i.generation.0 == id)
        .ok_or(AgentError::NotRunning)?;
    input.check_submission = true;
    core.services()
        .cpu
        .run(Prio::Io, CancelToken::never(), move |_| {
            let frame = read_settled(|| input.frame())?;
            let (_, can_submit) = input.evaluate(&frame);
            Ok(SubmissionScreen {
                terminal: input.shared,
                seq: frame.seq,
                can_submit,
                text: frame.text,
            })
        })
        .await
        .map_err(|_| CmdError::Cancelled)?
}

/// Ignore viewport scroll. Read off the core because this locks the terminal engine.
pub fn read_screen(shared: &TerminalShared) -> Result<String, CmdError> {
    Ok(read_rows(shared, None, true)?)
}

pub(super) fn read_rows(
    shared: &TerminalShared,
    recent: Option<u32>,
    unwrap: bool,
) -> Result<String, ReadError> {
    Ok(read_frame(shared, 0, recent, unwrap)?.text)
}

struct Frame {
    seq: u64,
    /// A synchronized update can outlast the redraw delay after a clear.
    unfinished: bool,
    full_screen: bool,
    /// Whether the text starts at the terminal's oldest row.
    from_top: bool,
    text: String,
    title: Option<Arc<str>>,
    progress: String,
}

impl Frame {
    fn input(&self) -> Input<'_> {
        Input {
            screen: &self.text,
            title: self.title.as_deref().unwrap_or_default(),
            progress: &self.progress,
        }
    }
}

#[derive(Debug)]
pub(super) enum ReadError {
    Redrawn,
    Page,
}

impl From<ReadError> for CmdError {
    fn from(err: ReadError) -> Self {
        Self::user(match err {
            ReadError::Redrawn => "The terminal redrew during the screen read",
            ReadError::Page => "Could not read the terminal screen",
        })
    }
}

/// The grid and OSC status must come from the same feed across all pages.
fn read_frame(
    shared: &TerminalShared,
    since: u64,
    recent: Option<u32>,
    unwrap: bool,
) -> Result<Frame, ReadError> {
    let (mut frame, first, end) = shared.with_backend(|vt| {
        let total = vt.scrollbar().total;
        let rows = vt.size().rows;
        let end = u32::try_from(total).unwrap_or(u32::MAX);
        let row = end.saturating_sub(recent.unwrap_or(u32::from(rows)));
        let (title, progress) = shared.osc_since(since);
        let mut frame = Frame {
            seq: shared.content_seq(),
            unfinished: vt.update_open()
                || shared
                    .redraw_deadline()
                    .is_some_and(|until| until > Instant::now()),
            full_screen: vt.screen() == Screen::Alternate,
            from_top: row == 0,
            text: String::with_capacity(usize::from(rows) * 80),
            title,
            progress: progress.map(progress_payload).unwrap_or_default(),
        };
        let next = read_page(vt, row, end, unwrap, &mut frame.text);
        (frame, next, end)
    });
    let mut row = first?;
    while row < end {
        row = shared.with_backend(|vt| {
            if frame.seq != shared.content_seq() {
                return Err(ReadError::Redrawn);
            }
            read_page(vt, row, end, unwrap, &mut frame.text)
        })?;
    }
    Ok(frame)
}

fn read_page(
    vt: &ned_vt::Backend,
    row: u32,
    end: u32,
    unwrap: bool,
    text: &mut String,
) -> Result<u32, ReadError> {
    if row == end {
        return Ok(end);
    }
    let to = end.min(row.saturating_add(PAGE_ROWS));
    match vt.read_plain_rows(row..to, unwrap, text) {
        Ok(n) if n > 0 => Ok(row + n),
        _ => Err(ReadError::Page),
    }
}

fn progress_payload(progress: ned_vt::Progress) -> String {
    use ned_vt::ProgressState::*;
    let code = match progress.state {
        Remove => 0,
        Set => 1,
        Error => 2,
        Indeterminate => 3,
        Pause => 4,
    };
    match progress.percent {
        Some(n) => format!("4;{code};{n}"),
        None => format!("4;{code}"),
    }
}

/// OSC progress can change even when the text and title stay the same.
pub fn digest(screen: &str, title: Option<&str>, progress: &str) -> u64 {
    let mut h = FxHasher::default();
    (screen, title, progress).hash(&mut h);
    h.finish()
}

pub(crate) fn watch(cx: &mut Cx<'_>, b: BufferId, session: Option<SessionId>) {
    let ed = cx.editor();
    // A login belongs to the ACP session that asked for it, though its program may be an agent's own.
    if manager::terminal(ed, b).is_none()
        || manager::launch_spec(ed, b).is_some_and(|spec| spec.kind == manager::TermKind::Login)
    {
        return;
    }
    let now = cx.services().clock.now();
    let kind = session.and_then(|id| hub::session(cx.editor(), id).map(|s| s.kind));
    let known = cx
        .editor()
        .ext
        .get::<Detector>()
        .is_some_and(|d| d.trackers.contains_key(&b));
    if !known {
        let listener: manager::TermListener = Rc::new(on_event);
        if manager::subscribe(cx, b, listener).is_err() {
            return;
        }
        detector(cx.editor()).trackers.insert(b, Tracker::default());
    }
    if let (Some(id), Some(kind)) = (session, kind)
        && let Some(t) = tracker(cx.editor(), b)
    {
        t.kind = Some(kind);
        t.session = Some(id);
        t.fixed = true;
        t.hysteresis = Hysteresis::identified(now);
    } else if manager::activity(cx.editor(), b).is_none_or(|cmd| cmd.finished.is_some()) {
        return;
    }
    // A command terminal can start and exec without a single output event.
    recheck(cx, b);
}

pub(crate) fn session_changed(cx: &mut Cx<'_>, b: BufferId) {
    let now = cx.services().clock.now();
    let seq = manager::terminal(cx.editor(), b).map_or(0, |term| term.content_seq());
    if let Some(t) = tracker(cx.editor(), b) {
        t.reports_since = seq;
        t.hysteresis = Hysteresis::identified(now);
        recheck(cx, b);
    }
}

/// Force a fresh report even for an unchanged blocker. Returns whether the terminal is watched.
pub(crate) fn recheck(cx: &mut Cx<'_>, b: BufferId) -> bool {
    let watched = cx
        .editor()
        .ext
        .get::<Detector>()
        .is_some_and(|d| d.trackers.contains_key(&b));
    want(
        cx,
        b,
        Want {
            content: true,
            probe: true,
            force: true,
        },
    );
    watched
}

fn on_event(cx: &mut Cx<'_>, b: BufferId, event: &TermEvent) {
    match event {
        TermEvent::Output { .. } | TermEvent::Title(_) | TermEvent::Progress(_) => want(
            cx,
            b,
            Want {
                content: true,
                ..Want::default()
            },
        ),
        TermEvent::Prompt(_) => want(
            cx,
            b,
            Want {
                content: true,
                probe: true,
                force: false,
            },
        ),
        TermEvent::Exited(info) => exited(cx, b, *info),
        TermEvent::Cwd { dir, content_seq } => {
            if let Some(id) = hub::session_in(cx.editor(), b)
                && ned_platform::fs::ssh::is_absolute(dir)
            {
                hub::terminal_cwd(cx, id, dir, *content_seq);
            }
        }
        TermEvent::Bell | TermEvent::Notification { .. } => {}
    }
}

fn want(cx: &mut Cx<'_>, b: BufferId, w: Want) {
    let Some(t) = tracker(cx.editor(), b) else {
        return;
    };
    t.wanted = t.wanted.merge(w);
    if t.running || !due_now(cx, b) {
        return;
    }
    if let Some(t) = tracker(cx.editor(), b) {
        t.running = true;
    }
    cx.spawn(TaskScope::Detached, "agents.detect", move |core| {
        Box::pin(async move { passes(core, b).await })
    });
}

/// Limit output-triggered scans because a spinner can change the title many times a second.
fn due_now(cx: &mut Cx<'_>, b: BufferId) -> bool {
    let now = cx.services().clock.now();
    let Some(t) = tracker(cx.editor(), b) else {
        return false;
    };
    if !t.wanted.any() {
        return false;
    }
    let only_content = !t.wanted.probe && !t.wanted.force;
    let held = if !only_content {
        None
    } else if t.kind.is_none() && !t.fixed {
        t.probed.map(|at| at + PROBE_INTERVAL)
    } else {
        t.passed.map(|at| at + OUTPUT_INTERVAL)
    };
    match held.filter(|due| now < *due) {
        Some(due) => {
            t.wanted = Want::default();
            arm(cx, b, due);
            false
        }
        None => true,
    }
}

async fn passes(core: AsyncCx, b: BufferId) {
    while let Ok(Some(plan)) = core.update(|cx| plan(cx, b)) {
        let input = match plan.probe {
            Some(probe) => {
                let leader = leader(&probe.shared).await;
                let sampled = Instant::now();
                let fg = if probe.fixed {
                    None
                } else {
                    manager::foreground_with_hint(&core, b).await.ok().flatten()
                };
                let occupant_alive = if let Some((pid, token)) = probe
                    .occupant
                    .filter(|(pid, _)| !probe.fixed && fg.as_ref().is_none_or(|f| f.job.pid != *pid))
                {
                    let inspector = Arc::clone(&core.services().inspector);
                    core.services()
                        .cpu
                        .run(Prio::Io, CancelToken::detached(), move |_| {
                            if let Some(token) = token {
                                inspector.start_token(pid) == Some(token)
                            } else {
                                Group::led_by(pid).is_ok_and(|g| g.exists())
                            }
                        })
                        .await
                        .unwrap_or(true)
                } else {
                    true
                };
                let identified = core.update(|cx| {
                    if !manager::terminal(cx.editor(), b)
                        .is_some_and(|shared| Arc::ptr_eq(&shared, &probe.shared) && !shared.exited())
                    {
                        return None;
                    }
                    if manager::observed_foreground(cx, b, leader.zip(fg.as_ref()), sampled) {
                        let due = cx.services().clock.now() + PROBE_INTERVAL;
                        schedule(cx, b, due, true);
                    }
                    identified(cx, b, leader, fg, occupant_alive);
                    scan_input(cx, b, plan.force)
                });
                match identified {
                    Ok(input) => input,
                    Err(_) => return,
                }
            }
            None => plan.input,
        };
        let Some(input) = input else {
            if core.update(|cx| finish(cx, b)).unwrap_or(false) {
                continue;
            }
            return;
        };
        let generation = input.generation;
        let revision = input.revision;
        let since = input.reports_since;
        let scanned = core
            .services()
            .cpu
            .run(Prio::Io, CancelToken::detached(), move |_| scan(&input))
            .await;
        let again = core
            .update(|cx| {
                if detector(cx.editor()).revision != revision
                    || reports_since(cx.editor(), b) != since
                    || hub::for_buffer(cx.editor(), b).map(|s| (s.id, s.turn, s.request)) != Some(generation)
                {
                    return finish(cx, b);
                }
                let (in_sight, resume) = match scanned {
                    Ok(Ok(out)) => {
                        let resume = out.can_submit.then_some(out.scanned);
                        (apply(cx, b, generation.0, out, plan.force), resume)
                    }
                    Ok(Err(ReadError::Page)) => return finish(cx, b),
                    Ok(Err(ReadError::Redrawn)) => {
                        let due = cx.services().clock.now() + OUTPUT_INTERVAL;
                        arm(cx, b, due);
                        return finish(cx, b);
                    }
                    Err(_) => (true, None),
                };
                if plan.force {
                    read_again(cx, b, in_sight);
                }
                if let Some(seq) = resume
                    && let Some(term) = manager::terminal(cx.editor(), b).filter(|t| t.content_seq() == seq)
                {
                    first_prompt::resume_draft(cx.editor(), generation.0, &term);
                }
                finish(cx, b)
            })
            .unwrap_or(false);
        if !again {
            return;
        }
    }
}

struct Plan {
    probe: Option<Probe>,
    /// Defer the scan input until after a probe that might find a different agent.
    input: Option<ScanInput>,
    force: bool,
}

struct Probe {
    occupant: Option<(u32, Option<u64>)>,
    shared: Arc<TerminalShared>,
    fixed: bool,
}

/// A deferred probe must still run if the shell takes over and output stops.
fn plan(cx: &mut Cx<'_>, b: BufferId) -> Option<Plan> {
    let now = cx.services().clock.now();
    let shared = manager::terminal(cx.editor(), b);
    let t = tracker(cx.editor(), b)?;
    let w = std::mem::take(&mut t.wanted);
    let Some(shared) = shared.filter(|s| w.any() && !s.exited()) else {
        t.running = false;
        return None;
    };
    t.passed = Some(now);
    let interval = if t.kind.is_some() {
        IDENTIFIED_PROBE_INTERVAL
    } else {
        PROBE_INTERVAL
    };
    let due_at = t.probed.map(|at| at + interval);
    let probe = if t.fixed {
        t.pid.is_none()
    } else {
        w.probe || (w.content && due_at.is_none_or(|due| now >= due))
    };
    if probe {
        t.probed = Some(now);
    }
    let trailing = (!probe && !t.fixed && w.content).then_some(due_at).flatten();
    let fixed = t.fixed;
    let occupant = t.pid.map(|pid| (pid, t.start_token));
    if let Some(due) = trailing {
        arm(cx, b, due);
    }
    let (probe, input) = if probe {
        (
            Some(Probe {
                shared,
                fixed,
                occupant,
            }),
            None,
        )
    } else {
        (None, scan_input(cx, b, w.force))
    };
    Some(Plan {
        probe,
        input,
        force: w.force,
    })
}

fn finish(cx: &mut Cx<'_>, b: BufferId) -> bool {
    let again = due_now(cx, b);
    if let Some(t) = tracker(cx.editor(), b) {
        t.running = again;
    }
    again
}

fn read_again(cx: &mut Cx<'_>, b: BufferId, blocker_in_sight: bool) {
    if let Some(id) = tracker(cx.editor(), b).and_then(|t| t.session) {
        hub::screen_read(cx, id, blocker_in_sight);
    }
}

async fn leader(shared: &TerminalShared) -> Option<u32> {
    let job = shared.job_handle()?.clone();
    job.started().await.ok()
}

pub(crate) fn detected_terminal(ed: &Editor, id: SessionId) -> Option<BufferId> {
    match hub::surface_of(ed, id) {
        Some(Surface::Terminal(b)) if !hub::has_own_terminal(ed, id) => Some(b),
        _ => None,
    }
}

/// A shell can take the terminal back between detection passes, even between a paste and Enter.
pub(crate) async fn check_foreground(core: &AsyncCx, id: SessionId) -> Result<(), AgentError> {
    let Some(b) = core.read(|r| detected_terminal(r.editor(), id))? else {
        return Ok(());
    };
    let shared = core
        .read(|r| manager::terminal(r.editor(), b))?
        .ok_or(AgentError::NotRunning)?;
    let leader = leader(&shared).await.ok_or(AgentError::NotRunning)?;
    let Ok(Some(fg)) = manager::foreground_with_hint(core, b).await else {
        return Err(AgentError::NotRunning);
    };
    core.read(|r| {
        let ed = r.editor();
        let t = ed.ext.get::<Detector>()?.trackers.get(&b)?;
        let (kind, pid, token) = foreground_agent(ed, &fg, Some(leader))?;
        (t.session == Some(id)
            && t.kind.as_ref() == Some(&kind)
            && t.pid == Some(pid)
            && t.start_token.is_none_or(|start| Some(start) == token)
            && Arc::ptr_eq(&manager::terminal(ed, b)?, &shared))
        .then_some(())
    })?
    .ok_or(AgentError::NotRunning)
}

/// Detection and the check before sending input must agree on which process owns the terminal.
fn foreground_agent(
    ed: &Editor,
    fg: &HintedForeground,
    leader: Option<u32>,
) -> Option<(Arc<str>, u32, Option<u64>)> {
    let known = |name: &str| user_manifest(ed, name).map(|m| m.id.to_string());
    let (kind, member) = job_agent(&fg.job, fg.hint.as_deref(), Some(fg.job.pid) == leader, &known)?;
    let pid = ned_platform::proc::job_target(fg.job.pid, member);
    let token = if pid == fg.job.pid {
        fg.start_token
    } else {
        fg.member_tokens
            .iter()
            .find(|(member, _)| *member == pid)
            .map(|(_, start)| *start)
    };
    Some((Arc::from(kind), pid, token))
}

fn identified(
    cx: &mut Cx<'_>,
    b: BufferId,
    leader: Option<u32>,
    fg: Option<HintedForeground>,
    occupant_alive: bool,
) {
    let now = cx.services().clock.now();
    let ed = cx.editor();
    let found = fg.as_ref().and_then(|fg| foreground_agent(ed, fg, leader));
    let content_seq = manager::terminal(ed, b).map_or(0, |shared| shared.content_seq());
    let Some(t) = tracker(ed, b) else {
        return;
    };
    if t.fixed {
        if let (Some(pid), Some(id)) = (leader, t.session) {
            t.pid = Some(pid);
            hub::set_pid(cx, id, pid);
        }
        return;
    }
    let shell_back = fg.as_ref().is_some_and(|fg| Some(fg.job.pid) == leader);
    match (t.kind.clone(), found) {
        (Some(old), Some((new, pid, token)))
            if old == new && Some(pid) == t.pid && t.start_token.zip(token).is_none_or(|(a, b)| a == b) =>
        {
            t.start_token = token.or(t.start_token);
            t.confirmed = content_seq;
        }
        // The same agent can restart between probes without us seeing the shell.
        (old, Some((new, pid, token))) => {
            if old.is_some() {
                t.reports_since = t.confirmed;
                lose(cx, b);
            }
            let id = hub::attach(cx, b, Arc::clone(&new));
            if let Some(t) = tracker(cx.editor(), b) {
                t.confirmed = content_seq;
                t.kind = Some(new);
                t.session = Some(id);
                t.pid = Some(pid);
                t.start_token = token;
                t.hysteresis = Hysteresis::identified(now);
                t.scanned = None;
                t.digest = None;
            }
            hub::set_pid(cx, id, pid);
        }
        // The agent may still be running behind its editor or pager.
        (Some(_), None) => {
            let reused = fg.as_ref().is_some_and(|f| {
                Some(f.job.pid) == t.pid && t.start_token.zip(f.start_token).is_some_and(|(a, b)| a != b)
            });
            if shell_back || reused || !occupant_alive {
                t.reports_since = content_seq;
                lose(cx, b);
            }
        }
        (None, None) => {}
    }
}

/// When the terminal leader has the foreground, ignore launcher hints and other members.
fn job_agent(
    fg: &Foreground,
    hint: Option<&str>,
    terminal_leader: bool,
    known: &dyn Fn(&str) -> Option<String>,
) -> Option<(String, u32)> {
    let mut members: Vec<crate::api::JobMember> = fg
        .members
        .iter()
        .filter(|(pid, _, _)| !terminal_leader || *pid == fg.pid)
        .map(|(pid, argv, exe)| crate::api::JobMember {
            pid: *pid,
            argv: argv.clone(),
            exe: exe.clone(),
        })
        .collect();
    if members.is_empty() {
        members.push(crate::api::JobMember {
            pid: fg.pid,
            argv: fg.argv.clone(),
            exe: None,
        });
    }
    let hint = if terminal_leader { None } else { hint };
    crate::api::identify_job_member(fg.pid, &members, hint, known)
}

fn lose(cx: &mut Cx<'_>, b: BufferId) {
    let Some(t) = tracker(cx.editor(), b) else {
        return;
    };
    let session = t.session.take();
    t.kind = None;
    t.pid = None;
    t.start_token = None;
    t.scanned = None;
    t.digest = None;
    t.hysteresis = Hysteresis::default();
    if let Some(id) = session {
        hub::clear_view(cx, id, StateSource::Screen);
        hub::ended(cx, id, None);
    }
}

fn exited(cx: &mut Cx<'_>, b: BufferId, info: ExitInfo) {
    let Some(t) = tracker(cx.editor(), b) else {
        return;
    };
    let session = t.session.take();
    let timer = t.timer.take();
    t.hysteresis = Hysteresis::default();
    t.kind = None;
    t.pid = None;
    t.start_token = None;
    t.fixed = false;
    t.scanned = None;
    t.digest = None;
    t.probed = None;
    t.wanted = Want::default();
    t.reports_since = 0;
    t.confirmed = 0;
    if let Some(timer) = timer {
        cx.editor().timers.cancel(timer.id);
    }
    if let Some(id) = session {
        hub::process_exited(cx, id, b, info);
    }
}

struct ScanInput {
    revision: u64,
    generation: (SessionId, u64, u64),
    shared: Arc<TerminalShared>,
    kind: Arc<str>,
    user: Option<Arc<Manifest>>,
    reports_since: u64,
    scanned: Option<u64>,
    digest: Option<u64>,
    force: bool,
    check_submission: bool,
}

struct ScanOutput {
    scanned: u64,
    digest: Option<u64>,
    detection: Option<Detection>,
    can_submit: bool,
}

fn scan_input(cx: &mut Cx<'_>, b: BufferId, force: bool) -> Option<ScanInput> {
    let now = cx.services().clock.now();
    let ed = cx.editor();
    let shared = manager::terminal(ed, b)?;
    let revision = ed.ext.get::<Detector>()?.revision;
    let kind = ed.ext.get::<Detector>()?.trackers.get(&b)?.kind.clone()?;
    let user = user_manifest(ed, &kind);
    let s = hub::for_buffer(ed, b)?;
    let generation = (s.id, s.turn, s.request);
    let deferred = first_prompt::deferred(ed, s.id);
    let t = tracker(ed, b)?;
    Some(ScanInput {
        revision,
        generation,
        shared,
        kind,
        user,
        reports_since: t.reports_since,
        scanned: t.scanned,
        digest: t.digest,
        force: force || deferred || t.hysteresis.pending(now),
        check_submission: deferred,
    })
}

impl ScanInput {
    fn frame(&self) -> Result<Frame, ReadError> {
        let frame = read_frame(&self.shared, self.reports_since, None, true)?;
        if self.check_submission && frame.unfinished {
            return Err(ReadError::Redrawn);
        }
        Ok(frame)
    }

    fn evaluate(&self, frame: &Frame) -> (Option<Detection>, bool) {
        let mut can_submit = self.check_submission;
        let detection = manifest_of(self.user.clone(), &self.kind).map(|m| {
            let (detection, blocked) = m.evaluate_screen(frame.input(), self.check_submission);
            can_submit &= !blocked;
            detection
        });
        (detection, can_submit)
    }
}

fn scan(input: &ScanInput) -> Result<ScanOutput, ReadError> {
    let scanned = input.shared.content_seq();
    if !input.force && input.scanned == Some(scanned) {
        return Ok(ScanOutput {
            scanned,
            digest: input.digest,
            detection: None,
            can_submit: false,
        });
    }
    let frame = input.frame()?;
    let scanned = frame.seq;
    let digest = digest(&frame.text, frame.title.as_deref(), &frame.progress);
    if !input.force && input.digest == Some(digest) {
        return Ok(ScanOutput {
            scanned,
            digest: Some(digest),
            detection: None,
            can_submit: false,
        });
    }
    let (detection, can_submit) = input.evaluate(&frame);
    Ok(ScanOutput {
        scanned,
        digest: Some(digest),
        detection,
        can_submit,
    })
}

/// Assume a blocker remains visible until a fresh evaluation says otherwise.
fn apply(cx: &mut Cx<'_>, b: BufferId, id: SessionId, out: ScanOutput, forced: bool) -> bool {
    let now = cx.services().clock.now();
    let Some(t) = tracker(cx.editor(), b).filter(|t| t.session == Some(id)) else {
        return true;
    };
    t.scanned = Some(out.scanned);
    t.digest = out.digest;
    let Some(detection) = out.detection else {
        return true;
    };
    // Rechecking the previous conversation's spinner cannot start a new turn.
    // A visible question still blocks input until it leaves the screen.
    if out.scanned <= t.reports_since
        && matches!(
            detection.state,
            AgentState::Working | AgentState::Error | AgentState::Done
        )
    {
        return false;
    }
    let decision = t.hysteresis.decide(&detection, now);
    let published = t.hysteresis.published();
    let in_sight = detection.visible_blocker && !detection.skip;
    let report = match decision {
        Decision::Publish(p) => Some(p),
        Decision::Recheck(at) => {
            arm(cx, b, at);
            None
        }
        // Report a visible blocker again so it takes precedence over the other source's report.
        Decision::Keep => published.filter(|p| forced && in_sight && p.visible_blocker),
    };
    if let Some(p) = report {
        let view = View {
            request_id: None,
            state: p.state,
            wait_for: detection.wait_for,
            reason: detection
                .wait_for
                .map(|w| Arc::from(w.name()))
                .or(detection.reason),
            at: now,
            visible_blocker: p.visible_blocker,
        };
        if let Err(err) = hub::report_view(cx, id, StateSource::Screen, view) {
            tracing::debug!(target: "ned_agents", "detection report: {err}");
        }
    }
    in_sight
}

struct Check {
    due: Instant,
    poll: bool,
    id: TimerId,
}

fn arm(cx: &mut Cx<'_>, b: BufferId, due: Instant) {
    schedule(cx, b, due, false);
}

/// The manual clock skips recurring foreground polls. A pending screen check must still wake it.
fn schedule(cx: &mut Cx<'_>, b: BufferId, mut due: Instant, mut poll: bool) {
    let ed = cx.editor();
    let Some(t) = tracker(ed, b) else {
        return;
    };
    if let Some(check) = &t.timer {
        due = due.min(check.due);
        poll &= check.poll;
        if due == check.due && poll == check.poll {
            return;
        }
    }
    let previous = t.timer.take();
    let fire = Callback::Rust(Rc::new(move |cx: &mut Cx<'_>, _: &[Value]| {
        if let Some(t) = tracker(cx.editor(), b) {
            t.timer = None;
        }
        want(
            cx,
            b,
            Want {
                content: true,
                probe: false,
                force: true,
            },
        );
        Ok(Value::Nil)
    }));
    if let Some(timer) = previous {
        ed.timers.cancel(timer.id);
    }
    let id = if poll {
        ed.timers.add_poll(due, fire)
    } else {
        ed.timers.add(due, None, fire)
    };
    if let Some(t) = tracker(ed, b) {
        t.timer = Some(Check { id, due, poll });
    }
}

/// Terminals get a major mode at creation but no `buffer.created` event.
fn on_mode(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(Value::Handle(Handle::Buffer(b))) = args.first() {
        watch(cx, *b, None);
    }
    Ok(Value::Nil)
}

/// A restart reuses the buffer, but has a new PTY and a new agent identity.
fn on_restart(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let Some(b) = args.first().and_then(Value::as_buffer) else {
        return Ok(Value::Nil);
    };
    let ed = cx.editor();
    let previous = hub::for_buffer(ed, b).map(|s| (s.id, s.project.clone()));
    if let Some((id, _)) = &previous {
        hub::ended(cx, *id, None);
    }
    let ed = cx.editor();
    if let Some(spec) = manager::launch_spec(ed, b)
        && let manager::TermKind::Agent(kind) = &spec.kind
    {
        let kind = Arc::clone(kind);
        let cwd = spec.cwd.clone();
        let project = previous
            .and_then(|(_, p)| p)
            .or_else(|| hub::project_of(ed, &cwd));
        hub::launched(cx, b, kind, project, cwd);
    } else {
        watch(cx, b, None);
    }
    Ok(Value::Nil)
}

/// The hub ends the session through its own subscription.
fn on_killed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(Value::Handle(Handle::Buffer(b))) = args.first() {
        let ed = cx.editor();
        let timer = ed
            .ext
            .get_mut::<Detector>()
            .and_then(|d| d.trackers.remove(b))
            .and_then(|t| t.timer);
        if let Some(timer) = timer {
            ed.timers.cancel(timer.id);
        }
    }
    Ok(Value::Nil)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.extension(Detector::default());
    crate::subscribe_global(reg, EventKind::BufferModeChanged, BufferKinds::TERMINAL, on_mode);
    crate::subscribe_global(reg, EventKind::BufferKilled, BufferKinds::TERMINAL, on_killed);
    crate::subscribe_global(
        reg,
        EventKind::Feature(Arc::from("terminal.restarted")),
        BufferKinds::TERMINAL,
        on_restart,
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restarting_an_overridden_program_resumes_the_original_conversation() {
        use ned_core::option::OptScope;
        use std::collections::BTreeMap;
        use std::ffi::OsString;

        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        let option = h.update(|cx| cx.editor().reg.options.id(hub::EXECUTABLES.name).unwrap());
        h.run("configure", move |core| async move {
            let programs = BTreeMap::from([("codex".into(), Value::from("custom-codex"))]);
            core.set_option(option, OptScope::Global, Value::Map(Rc::new(programs)))
                .await
                .expect("override");
        });
        let cwd = h.fixture().dir().to_owned();
        h.update(|cx| {
            let id = hub::start(
                cx,
                hub::AgentSpec {
                    kind: "codex".into(),
                    argv: ["codex", "resume", "abc"].map(OsString::from).into(),
                    cwd,
                    project: None,
                    placement: manager::Placement::Hidden,
                },
            )
            .expect("terminal");
            let b = hub::surface_of(cx.editor(), id).unwrap().buffer().unwrap();
            assert_eq!(
                manager::launch_spec(cx.editor(), b).unwrap().argv[0],
                "custom-codex"
            );
            hub::link_native(cx, id, "other");
            on_restart(cx, &[Value::Handle(Handle::Buffer(b))]).expect("restart");
            let restarted = hub::for_buffer(cx.editor(), b).expect("new agent");
            assert_ne!(restarted.id, id);
            assert_eq!(restarted.native_id.as_deref(), Some("abc"));
            assert_eq!(restarted.resume.as_ref().unwrap().argv[0], "codex");
        });
    }

    #[test]
    fn a_cached_spinner_cannot_start_a_turn_in_the_new_conversation() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        h.update(|cx| {
            let b = cx.editor().buffers.by_name("scratch").expect("scratch");
            let id = hub::attach(cx, b, "claude".into());
            detector(cx.editor()).trackers.insert(
                b,
                Tracker {
                    session: Some(id),
                    reports_since: 3,
                    ..Tracker::default()
                },
            );
            let screen = |scanned, state| ScanOutput {
                scanned,
                digest: None,
                can_submit: false,
                detection: Some(Detection {
                    state,
                    visible_idle: state == AgentState::Idle,
                    visible_working: state == AgentState::Working,
                    ..Detection::default()
                }),
            };
            apply(cx, b, id, screen(3, AgentState::Working), true);
            apply(cx, b, id, screen(4, AgentState::Idle), false);
            assert_eq!(hub::state_of(cx.editor(), id), Some(AgentState::Idle));
            apply(cx, b, id, screen(5, AgentState::Working), false);
            apply(cx, b, id, screen(6, AgentState::Idle), false);
            assert_eq!(hub::state_of(cx.editor(), id), Some(AgentState::Done));
        });
    }

    #[test]
    fn settling_with_live_open_skips_polls_but_keeps_ordinary_deadlines() {
        use std::ffi::OsString;
        use std::path::PathBuf;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use ned_app::headless::{Harness, HarnessOpts, ext};
        use ned_platform::proc::{Pid, ProcessInspector};

        struct Checks(AtomicUsize);

        impl ProcessInspector for Checks {
            fn foreground_group(&self, leader: Pid) -> Option<Pid> {
                self.0.fetch_add(1, Ordering::Relaxed);
                Some(leader)
            }
            fn argv(&self, _: Pid) -> Option<Vec<OsString>> {
                Some(vec!["sleep".into()])
            }
            fn cwd(&self, _: Pid) -> Option<PathBuf> {
                None
            }
            fn exe(&self, _: Pid) -> Option<PathBuf> {
                None
            }
            fn parent(&self, _: Pid) -> Option<Pid> {
                None
            }
            fn start_token(&self, _: Pid) -> Option<u64> {
                None
            }
        }

        let checks = Arc::new(Checks(AtomicUsize::new(0)));
        let inspector = checks.clone();
        let mut services = ext::services("term");
        services.inspector = Some(Arc::new(move |_| inspector.clone()));
        let mut h = Harness::new(HarnessOpts {
            services,
            ..Default::default()
        })
        .unwrap();
        let spec = manager::TermSpec {
            name: "sleeper".into(),
            kind: manager::TermKind::Command,
            argv: ned_platform::test_tools::posix_argv(&["sleep", "60"]),
            cwd: h.fixture().dir().to_owned(),
            env: vec![],
            placement: manager::Placement::Hidden,
            state: ned_display::TermState::Char,
            follow: false,
        };
        let b = h.update(|cx| manager::spawn(cx, spec)).unwrap();
        let count = || checks.0.load(Ordering::Relaxed);
        h.wait_for(|_| count() > 0, Duration::from_secs(10)).unwrap();
        h.keys("M-x live.side RET").settle();
        assert!(h.buffer("Live").contains("sleeper"));
        let before = count();
        h.settle();
        assert_eq!(count(), before);
        h.advance(PROBE_INTERVAL);
        assert_eq!(count(), before + 1);
        h.update(|cx| {
            let due = cx.services().clock.now() + 2 * PROBE_INTERVAL;
            let fire = Callback::Rust(Rc::new(|_, _| Ok(Value::Nil)));
            cx.editor().timers.add(due, None, fire);
        });
        h.settle();
        assert_eq!(count(), before + 2);
        h.update(|cx| manager::end(cx.editor(), b));
    }

    #[test]
    fn mentions_follow_the_latest_agent_or_terminal_directory() {
        use crate::first_prompt::tests::{recorder, terminals};

        let mut h = terminals();
        let spec = recorder(&h, manager::Placement::Hidden);
        let original = spec.cwd.clone();
        let other = h.path("other");
        let file = original.join("main.rs");
        let id = h.update(|cx| hub::start(cx, spec)).unwrap();
        let (b, term) = h.update(|cx| {
            let b = hub::surface_of(cx.editor(), id).unwrap().buffer().unwrap();
            (b, manager::terminal(cx.editor(), b).unwrap())
        });
        h.wait_for(|_| term.content_seq() > 0, Duration::from_secs(10))
            .unwrap();
        h.update(|cx| {
            hub::link_native(cx, id, "session");
            let mention = |ed: &Editor| {
                crate::context::relative(&file, crate::context::base_of(ed, id).as_deref()).unwrap()
            };
            let moved = |content_seq| TermEvent::Cwd {
                dir: original.clone(),
                content_seq,
            };
            let delayed = moved(term.content_seq());
            hub::set_cwd(cx, id, &other);
            on_event(cx, b, &delayed);
            assert_eq!(mention(cx.editor()), file.to_str().unwrap());
            assert_eq!(hub::session(cx.editor(), id).unwrap().resume.unwrap().cwd, other);
            on_event(cx, b, &moved(term.content_seq() + 1));
            assert_eq!(mention(cx.editor()), "main.rs");
            assert_eq!(
                hub::session(cx.editor(), id).unwrap().resume.unwrap().cwd,
                original
            );
            hub::kill(cx, id).expect("stop");
        });
    }

    #[cfg(feature = "ghostty")]
    #[test]
    fn direct_replacement_cuts_off_reports_at_the_last_confirmed_feed() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        h.update(|cx| {
            let b = cx.editor().buffers.by_name("scratch").expect("buffer");
            detector(cx.editor()).trackers.insert(
                b,
                Tracker {
                    kind: Some("claude".into()),
                    pid: Some(101),
                    confirmed: 17,
                    ..Default::default()
                },
            );
            let job = Foreground {
                pid: 102,
                argv: vec!["copilot".into()],
                members: vec![],
            };
            identified(
                cx,
                b,
                Some(100),
                Some(HintedForeground {
                    job,
                    hint: None,
                    start_token: Some(1),
                    member_tokens: vec![],
                }),
                false,
            );
            let t = tracker(cx.editor(), b).expect("occupant");
            assert_eq!(t.kind.as_deref(), Some("copilot"));
            assert_eq!(
                t.reports_since, 17,
                "exclude the old title, include reports from feed 18"
            );
        });
    }
}
