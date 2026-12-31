// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Ask once per canonical project when pending settings would take effect. Typing must never answer.
//! Each waiting action rechecks its own directory after the answer. A link may have moved.

use std::cell::Cell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::Arc;

use ned_base::{CancelToken, QuitOffer};
use tokio::sync::oneshot;

use crate::command::def::CmdError;
use crate::command::{StaticPlace, cancellable};
use crate::cx::{AsyncCx, Cx};
use crate::project::config::{self, CONFIG_FILE, Policy, ProjectFiles, Table, UnsafePart};
use crate::project::root::dir_name;
use crate::project::trust::{self, Changed, Pending, TrustState};
use crate::prompt::Asker;
use crate::prompt::choice::{self, QuestionOrigin};
use crate::registry::{RegisterError, Registrar};
use crate::runtime::{CoreSender, TaskScope};

#[derive(Clone, Copy, Debug)]
pub enum Use<'a> {
    Process(&'a str),
    /// Try the mode before the language. Project `[env]` also applies to the fallback command.
    Program {
        table: Table,
        keys: &'a [Arc<str>],
        command: &'a str,
    },
    Load,
    Tasks,
}

impl Use<'_> {
    fn can_offer(&self) -> bool {
        matches!(self, Use::Load | Use::Program { .. })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Answer {
    Trust,
    Decline,
    Unasked,
    Review,
    Quit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum End {
    /// No frame or no readable files. Start with what applied last.
    UseApplied,
    LookAgain,
    Stop,
}

#[derive(Default)]
struct Asked {
    asking: HashMap<PathBuf, Reservation>,
    /// A decline suppresses repeat prompts for the session while the pending hashes match.
    declined: HashMap<PathBuf, Vec<String>>,
    /// Review and quit suppress repeat prompts on reload while the hashes match.
    put_off: HashMap<PathBuf, Vec<String>>,
    /// A checker or server may call `ready` again to pick its program. Only the callback that is
    /// resuming after a failed read or a missing frame holds the strong reference.
    resuming: Weak<PathBuf>,
}

#[derive(Default)]
struct Reservation {
    // Until a visit can show its question, a command can take it and ask in its own prompt.
    pending: Weak<Cell<Option<Unanswered>>>,
    waiters: Vec<oneshot::Sender<End>>,
}

impl Reservation {
    fn subscribe(&mut self) -> oneshot::Receiver<End> {
        let (send, receive) = oneshot::channel();
        self.waiters.push(send);
        receive
    }
}

enum Wants {
    Process(String),
    Program {
        table: Table,
        keys: Vec<Arc<str>>,
        command: String,
    },
    Load,
    Tasks,
}

impl Wants {
    fn of(wants: &Use<'_>) -> Wants {
        match *wants {
            Use::Process(command) => Wants::Process(command.to_owned()),
            Use::Program { table, keys, command } => Wants::Program {
                table,
                keys: keys.to_vec(),
                command: command.to_owned(),
            },
            Use::Load => Wants::Load,
            Use::Tasks => Wants::Tasks,
        }
    }

    fn what(&self) -> Use<'_> {
        match self {
            Wants::Process(command) => Use::Process(command),
            Wants::Program { table, keys, command } => Use::Program {
                table: *table,
                keys,
                command,
            },
            Wants::Load => Use::Load,
            Wants::Tasks => Use::Tasks,
        }
    }
}

struct Question {
    files: ProjectFiles,
    parts: Vec<Pending>,
    name: Arc<str>,
    label: String,
}

#[must_use]
pub enum Ready {
    Now,
    Asking(Asking),
}

#[must_use]
pub struct Asking {
    dir: PathBuf,
    wants: Wants,
    automatic: bool,
    step: Step,
    cancel: CancelToken,
    _quit: Option<QuitOffer>,
}

enum Step {
    Read(PathBuf),
    Ask(Unanswered),
    Offer(Rc<Cell<Option<Unanswered>>>, oneshot::Receiver<End>),
    Wait(oneshot::Receiver<End>),
}

impl Asking {
    /// Run `then` after either answer. A failed read or missing frame keeps the last settings.
    pub fn then(self, cx: &mut Cx<'_>, then: impl FnOnce(&mut Cx<'_>) + 'static) {
        self.then_or(cx, then, |_| {});
    }

    /// [`Asking::then`], with `stop` run when the answer stops the action (review or quit).
    pub fn then_or(
        self,
        cx: &mut Cx<'_>,
        then: impl FnOnce(&mut Cx<'_>) + 'static,
        stop: impl FnOnce(&mut Cx<'_>) + 'static,
    ) {
        cx.spawn(TaskScope::Detached, "project.ask", move |core| {
            Box::pin(async move {
                let cancel = self.cancel.clone();
                let answer = self.answer(&core, None).await;
                let _ = core.update(|cx| match answer {
                    _ if cancel.is_cancelled() => stop(cx),
                    Err(_) => stop(cx),
                    Ok(None) => then(cx),
                    Ok(Some(project)) => {
                        let project = Rc::new(project);
                        cx.editor().ext.get_or_default::<Asked>().resuming = Rc::downgrade(&project);
                        then(cx);
                    }
                });
            })
        });
    }

    /// Waits until the action may start. Returns the canonical root if it has to use the last settings.
    async fn answer(
        self,
        core: &AsyncCx,
        mut origin: Option<&mut QuestionOrigin>,
    ) -> Result<Option<PathBuf>, CmdError> {
        let Asking {
            dir,
            wants,
            automatic,
            mut step,
            cancel,
            _quit,
        } = self;
        cancel.check()?;
        let asker = Asker::for_task(core, cancel.clone())?;
        let wants = wants.what();
        loop {
            let end = match step {
                Step::Read(root) => {
                    // A deferred launch has no invocation for config::read to interrupt.
                    let _offer = core.keep_interruptible(&cancel);
                    match cancellable(&cancel, config::read(core, &root)).await? {
                        Ok(_) => End::LookAgain,
                        Err(CmdError::User(_)) => End::UseApplied,
                        Err(stopped) => return Err(stopped),
                    }
                }
                Step::Ask(mut reserved) => {
                    ask(
                        core,
                        &dir,
                        &wants,
                        &mut reserved,
                        asker.as_ref(),
                        origin.as_deref_mut(),
                    )
                    .await?
                }
                Step::Offer(pending, ended) => {
                    offer(core, &dir, &wants, pending, ended, asker.as_ref()).await?
                }
                Step::Wait(ended) => {
                    // Keep quit active without covering the other action's question.
                    let _input = core.open_lane();
                    let _offer = core.keep_interruptible(&cancel);
                    let ended = cancellable(&cancel, ended).await?;
                    ended.unwrap_or(End::Stop)
                }
            };
            cancel.check()?;
            match end {
                End::UseApplied => {
                    return Ok(core.read(|r| {
                        config::files_of(r.editor(), &dir).map(|files| files.snapshot.canonical.clone())
                    })?);
                }
                End::Stop => return Err(CmdError::Cancelled),
                End::LookAgain => {}
            }
            step = match core.update(|cx| next(cx, &dir, &wants, automatic))? {
                Some(step) => step,
                None => return Ok(None),
            };
        }
    }
}

async fn offer(
    core: &AsyncCx,
    dir: &Path,
    wants: &Use<'_>,
    pending: Rc<Cell<Option<Unanswered>>>,
    mut ended: oneshot::Receiver<End>,
    asker: Option<&Asker>,
) -> Result<End, CmdError> {
    // A command can decide while a picker or continuing input keeps the visit waiting.
    let offer = match asker {
        Some(asker) => tokio::select! {
            biased;
            result = &mut ended => return Ok(result.unwrap_or(End::Stop)),
            offer = choice::wait_to_offer(core, &asker.cancel, "project.ask", |_, now| Some(now)) => offer?,
        },
        None => None,
    };
    let Some(mut reserved) = pending.take() else {
        drop(offer);
        return Ok(ended.await.unwrap_or(End::Stop));
    };
    let (asker, _input) = offer.unzip();
    match ask(core, dir, wants, &mut reserved, asker.as_ref(), None).await {
        // Typing withdrew the offer. Recheck the files before asking again.
        Err(CmdError::Cancelled) => {
            core.update(|cx| reserved.end(cx, End::LookAgain))?;
            Ok(End::LookAgain)
        }
        result => result,
    }
}

async fn ask(
    core: &AsyncCx,
    dir: &Path,
    wants: &Use<'_>,
    reserved: &mut Unanswered,
    asker: Option<&Asker>,
    origin: Option<&mut QuestionOrigin>,
) -> Result<End, CmdError> {
    // The project may have been decided about or read again since the question was reserved. Nothing runs on
    // the core between this update and the one that opens the prompt.
    let question = core.update(|cx| {
        let question = question_now(cx, dir, wants)
            .filter(|q| reserved.project.as_ref() == Some(&q.files.snapshot.canonical));
        if question.is_none() {
            reserved.end(cx, End::LookAgain);
        }
        question
    })?;
    let Some(question) = question else {
        return Ok(End::LookAgain);
    };
    let answer = match asker {
        Some(asker) => {
            let answer = read_answer(core, asker.clone(), &question.label);
            match origin {
                Some(origin) => origin.ask(core, answer).await?,
                None => answer.await?,
            }
        }
        None => Answer::Unasked,
    };
    let end = core.update(|cx| {
        if let Some(asker) = asker {
            asker.cancel.check()?;
        }
        let end = conclude(cx, &question, answer);
        // Reapply trusted settings before waking actions that will use them.
        reserved.end(cx, end);
        Ok::<_, CmdError>(end)
    })??;
    match answer {
        Answer::Review => {
            // The review is no part of the stopped action (whose edits a cancel takes back).
            let (reviewer, files) = (core.clone(), question.files);
            core.spawn(TaskScope::Detached, "project.review_trust", async move {
                if let Err(err) = trust::review(&reviewer, &CancelToken::detached(), files).await {
                    let _ = reviewer.update(|cx| cx.editor().report_error("project.review_trust", &err));
                }
            });
        }
        Answer::Quit => return Err(CmdError::Quit),
        _ => {}
    }
    Ok(end)
}

/// Dropping the asking task before an answer stops the waiting actions.
struct Unanswered {
    core: CoreSender,
    project: Option<PathBuf>,
}

impl Unanswered {
    fn end(&mut self, cx: &mut Cx<'_>, end: End) {
        if let Some(project) = self.project.take() {
            wake(cx, &project, end);
        }
    }
}

impl Drop for Unanswered {
    fn drop(&mut self) {
        if let Some(project) = self.project.take() {
            self.core
                .apply("project: a trust question dropped midway", move |cx| {
                    wake(cx, &project, End::Stop);
                });
        }
    }
}

async fn read_answer(core: &AsyncCx, asker: Asker, label: &str) -> Result<Answer, CmdError> {
    match choice::read_with_view(core, asker, label).await {
        Ok(answer) => Ok(match &*answer {
            choice::YES => Answer::Trust,
            choice::NO => Answer::Decline,
            _ => Answer::Review,
        }),
        Err(CmdError::Quit) => Ok(Answer::Quit),
        Err(err) => Err(err),
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.command(choice::answer(
        StaticPlace::States(&[choice::TRUST_MAP, choice::OFFER_MAP]),
        choice::VIEW,
        "In the question whether to trust a project's settings (asked before they apply, as \
         `compile.project` runs): review them, and run nothing now.",
    ))?;
    Ok(())
}

pub fn ready(cx: &mut Cx<'_>, dir: &Path, wants: &Use<'_>) -> Ready {
    ready_for(cx, dir, wants, wants.can_offer())
}

fn ready_for(cx: &mut Cx<'_>, dir: &Path, wants: &Use<'_>, automatic: bool) -> Ready {
    let Some(step) = next(cx, dir, wants, automatic) else {
        return Ready::Now;
    };
    // A launch can outlive its command or its input hold. Capture quit before handing
    // the wait to another task. A visit must survive a quit from a command that joined it.
    let cancel = match cx.core().invocation() {
        Some(inv) if !automatic => inv.cancel,
        _ => CancelToken::detached(),
    };
    Ready::Asking(Asking {
        dir: dir.to_path_buf(),
        wants: Wants::of(wants),
        automatic,
        step,
        _quit: cancel.offer_quit(),
        cancel,
    })
}

fn next(cx: &mut Cx<'_>, dir: &Path, wants: &Use<'_>, automatic: bool) -> Option<Step> {
    if config::policy(cx.editor()) == Policy::Off {
        return None;
    }
    let files = config::files_of(cx.editor(), dir)?;
    let resuming = cx
        .editor()
        .ext
        .get::<Asked>()
        .and_then(|asked| asked.resuming.upgrade());
    if resuming.is_some_and(|project| *project == files.snapshot.canonical) {
        return None;
    }
    if !config::is_current(cx.editor(), &files) {
        return Some(Step::Read(files.root));
    }
    question_now(cx, dir, wants).map(|question| reserve(cx, &question.files.snapshot.canonical, automatic))
}

fn question_now(cx: &mut Cx<'_>, dir: &Path, wants: &Use<'_>) -> Option<Question> {
    let policy = config::policy(cx.editor());
    let files = config::files_of(cx.editor(), dir)?;
    if policy == Policy::Off || !config::is_current(cx.editor(), &files) {
        return None;
    }
    let (mut part, mut parts) = waiting(cx, &files, policy);
    let changed = config::changed(cx.editor(), &files.root);
    // Ask only when the changed settings would run.
    let toml_waits = match changed {
        None => true,
        Some(Changed::Tasks) => matches!(wants, Use::Tasks),
        Some(Changed::Programs) => !matches!(wants, Use::Load),
    };
    if !toml_waits {
        part = None;
        parts.retain(|p| p.file != CONFIG_FILE);
    }
    let hashes: Vec<String> = parts.iter().map(|p| p.sha256.clone()).collect();
    let project = &files.snapshot.canonical;
    let asked = cx.editor().ext.get_or_default::<Asked>();
    let put_off = matches!(wants, Use::Load) && asked.put_off.get(project) == Some(&hashes);
    if parts.is_empty() || put_off || asked.declined.get(project) == Some(&hashes) {
        return None;
    }
    // An untrusted file could choose a misleading project name.
    let name = dir_name(&files.root);
    let programs = part.as_ref().filter(|_| policy == Policy::Trusted);
    let label = question(&name, wants, part.is_some(), changed.is_some(), programs, &parts)?;
    Some(Question {
        files,
        parts,
        name,
        label,
    })
}

fn reserve(cx: &mut Cx<'_>, project: &Path, automatic: bool) -> Step {
    let core = cx.services().core.clone();
    let asked = cx.editor().ext.get_or_default::<Asked>();
    if let Some(active) = asked.asking.get_mut(project) {
        if !automatic
            && let Some(pending) = active.pending.upgrade()
            && let Some(reserved) = pending.take()
        {
            return Step::Ask(reserved);
        }
        return Step::Wait(active.subscribe());
    }
    let reserved = Unanswered {
        core,
        project: Some(project.to_path_buf()),
    };
    let mut active = Reservation::default();
    let step = if automatic {
        let pending = Rc::new(Cell::new(Some(reserved)));
        active.pending = Rc::downgrade(&pending);
        Step::Offer(pending, active.subscribe())
    } else {
        Step::Ask(reserved)
    };
    asked.asking.insert(project.to_path_buf(), active);
    step
}

/// Aborting returns `Quit` to the asker. Review cancels the action. Both cancel all waiters.
pub async fn settled(core: &AsyncCx, dir: &Path, wants: Use<'_>) -> Result<(), CmdError> {
    settled_at(core, dir, wants, None).await
}

/// Only an actual question can advance the caller's origin. Reading files or
/// waiting for another command's decision must leave intervening input visible.
pub async fn settled_at(
    core: &AsyncCx,
    dir: &Path,
    wants: Use<'_>,
    origin: Option<&mut QuestionOrigin>,
) -> Result<(), CmdError> {
    let automatic = wants.can_offer() && origin.is_none() && core.invocation().is_none();
    match core.update(|cx| ready_for(cx, dir, &wants, automatic))? {
        Ready::Now => Ok(()),
        Ready::Asking(asking) => asking.answer(core, origin).await.map(drop),
    }
}

fn waiting(cx: &mut Cx<'_>, files: &ProjectFiles, policy: Policy) -> (Option<UnsafePart>, Vec<Pending>) {
    let parts: Vec<Pending> = trust::pending(cx.editor(), files)
        .into_iter()
        .filter(|p| policy == Policy::Trusted || p.file == CONFIG_FILE)
        .filter(|p| trust::state(cx, &files.snapshot.canonical, p) == TrustState::Untrusted)
        .collect();
    let part = parts
        .iter()
        .any(|p| p.file == CONFIG_FILE)
        .then(|| {
            files
                .parsed()
                .map(|c| config::classify(cx.editor(), c).unsafe_part)
        })
        .flatten();
    (part, parts)
}

fn question(
    name: &str,
    wants: &Use<'_>,
    toml: bool,
    changed: bool,
    programs: Option<&UnsafePart>,
    parts: &[Pending],
) -> Option<String> {
    let files = match wants {
        Use::Load => true,
        Use::Tasks => toml,
        Use::Process(_) | Use::Program { .. } => false,
    };
    if files {
        let files: Vec<String> = parts
            .iter()
            .map(|p| match p.file {
                CONFIG_FILE if changed => format!("the changed {CONFIG_FILE}"),
                file => file.to_owned(),
            })
            .collect();
        return Some(format!("Trust {} of {name}? ", files.join(" and ")));
    }
    let what = describe(wants, programs?)?;
    let more = parts
        .iter()
        .map(|p| p.items.len())
        .sum::<usize>()
        .saturating_sub(1);
    Some(label(name, &what, more))
}

fn describe(wants: &Use<'_>, part: &UnsafePart) -> Option<String> {
    let with_env = |command: &str, part: &UnsafePart| {
        let vars: Vec<String> = part.env.iter().map(|(k, v)| format!("{k}={v}")).collect();
        format!("run {command} with {}", vars.join(", "))
    };
    match wants {
        Use::Process(command) => (!part.env.is_empty()).then(|| with_env(command, part)),
        Use::Program { table, keys, command } => match part.program(*table, keys) {
            Some((key, entry)) => Some(match config::argv(entry) {
                Some(argv) => format!("run {}", argv.join(" ")),
                None => format!("use [{}.{key}]", table.name()),
            }),
            None => (!part.env.is_empty()).then(|| with_env(command, part)),
        },
        Use::Load | Use::Tasks => None,
    }
}

fn label(name: &str, what: &str, more: usize) -> String {
    let more = match more {
        0 => String::new(),
        1 => " (and 1 more setting)".to_owned(),
        n => format!(" (and {n} more settings)"),
    };
    format!("{name} wants to {what}{more}: trust? ")
}

fn conclude(cx: &mut Cx<'_>, question: &Question, answer: Answer) -> End {
    let Question {
        files, parts, name, ..
    } = question;
    let project = files.snapshot.canonical.clone();
    let hashes = || parts.iter().map(|p| p.sha256.clone()).collect();
    match answer {
        Answer::Trust if config::can_answer(cx.editor(), files) => trust::accept(cx, files, parts),
        // A later use can ask about the new text. This answer cannot start it.
        Answer::Trust => return End::Stop,
        Answer::Decline => {
            trust::decline(cx.editor(), files);
            let asked = cx.editor().ext.get_or_default::<Asked>();
            asked.declined.insert(project, hashes());
            cx.editor().message(format!(
                "Not using the settings of {name} in this session ({}); \\[project.trust] trusts them",
                trust::item_names(parts).join(", ")
            ));
        }
        Answer::Review | Answer::Quit => {
            let asked = cx.editor().ext.get_or_default::<Asked>();
            asked.put_off.insert(project, hashes());
            return End::Stop;
        }
        Answer::Unasked => return End::UseApplied,
    }
    End::LookAgain
}

fn wake(cx: &mut Cx<'_>, project: &Path, end: End) {
    let reservation = cx
        .editor()
        .ext
        .get_or_default::<Asked>()
        .asking
        .remove(project)
        .unwrap_or_default();
    for waiter in reservation.waiters {
        let _ = waiter.send(end);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn losing_the_askers_frame_is_not_a_decision_to_defer() {
        let t = crate::server::tests::TestCore::new();
        let mut asker = Asker::for_task(&t.core, CancelToken::detached())
            .unwrap()
            .unwrap();
        asker.frame = ned_base::FrameId::default();
        let result =
            tokio::task::LocalSet::new().block_on(&t.rt, read_answer(&t.core, asker, "Trust this project?"));
        assert!(matches!(result, Err(CmdError::User(_))));
    }

    #[test]
    fn only_one_command_can_take_over_a_pending_visit_question() {
        let t = crate::server::tests::TestCore::new();
        let project = Path::new("/project");
        let Step::Offer(pending, mut visit) = t.update(|cx| reserve(cx, project, true)) else {
            panic!("no visit")
        };
        let Step::Ask(mut command) = t.update(|cx| reserve(cx, project, false)) else {
            panic!("the command must ask")
        };
        assert!(pending.take().is_none());
        let Step::Wait(mut next) = t.update(|cx| reserve(cx, project, false)) else {
            panic!("a second command must wait")
        };
        t.update(|cx| command.end(cx, End::Stop));
        assert_eq!(visit.try_recv().unwrap(), End::Stop);
        assert_eq!(next.try_recv().unwrap(), End::Stop);
    }

    #[test]
    fn an_unpolled_question_releases_its_waiters() {
        let mut t = crate::server::tests::TestCore::new();
        let (tx, mut lane) = crate::runtime::service_lane();
        std::rc::Rc::get_mut(&mut t.core.0).unwrap().sv.core = tx;
        let project = Path::new("/project");
        let first = t.update(|cx| reserve(cx, project, false));
        let Step::Wait(mut end) = t.update(|cx| reserve(cx, project, false)) else {
            panic!("no waiter")
        };
        drop(first);
        while let Some(msg) = lane.try_recv() {
            if let crate::runtime::inbox::ServiceMsg::Apply(apply) = msg {
                t.update(apply.f);
            }
        }
        assert_eq!(end.try_recv().unwrap(), End::Stop);
    }
}
