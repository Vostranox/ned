// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Restart requests share one recovery write. Wait for restore to finish before
//! recording the session, and for a cancelled write to stop before starting another.
//! Cancelling an API call stops only the wait.

use ned_base::{CancelToken, JobId, SessionId};
use tokio::sync::oneshot;

use super::{End, EndRequest, display_missing, end};
use crate::command::{CmdError, CmdResult, Invocation};
use crate::cx::{AsyncCx, Cx};
use crate::edit::commit;
use crate::editor::Editor;
use crate::runtime::waits::{self, Ended, EntryGuard, Wait, WaitId};
use crate::session::record;

const SOURCE: &str = "server.restart";

const RESTORE: &str = "Waiting for the session restore to finish before restarting";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Restarted {
    Restarting,
    /// The display the request was for is back, so nothing restarts.
    NotNeeded,
}

type Reply = oneshot::Sender<Result<Restarted, CmdError>>;

pub type RestartReply = oneshot::Receiver<Result<Restarted, CmdError>>;

type Env = Vec<(String, String)>;

/// Work a user agreed to stop. Keep it with the request while restore delays it.
#[derive(Clone, Debug, Default)]
pub struct StopApproval {
    pub jobs: Vec<(JobId, String)>,
    pub turns: Vec<(SessionId, u64, String)>,
    pub dir_ops: Vec<(u64, String)>,
    pub edits: Vec<(u64, String)>,
}

struct Asker {
    id: u64,
    approved: Option<StopApproval>,
    for_display: bool,
    entry: Option<WaitId>,
    reply: Reply,
}

impl Asker {
    fn is_command(&self) -> bool {
        self.approved.is_some() && !self.for_display
    }

    fn answer(self, result: Result<Restarted, CmdError>) {
        let _ = self.reply.send(result);
    }
}

struct Request {
    id: u64,
    /// The first nonempty environment wins.
    env: Env,
    askers: Vec<Asker>,
    /// The request needs its own wait entry only when no command is watching it.
    entry: Option<WaitId>,
}

impl Request {
    fn new(id: u64) -> Self {
        Self {
            id,
            env: Env::new(),
            askers: Vec::new(),
            entry: None,
        }
    }

    fn join(&mut self, asker: Asker, env: Env) {
        if self.env.is_empty() {
            self.env = env;
        }
        self.askers.push(asker);
    }

    fn leave_waits(&mut self, cx: &mut Cx<'_>) {
        let entries = self.askers.iter_mut().filter_map(|a| a.entry.take());
        for entry in entries.chain(self.entry.take()) {
            waits::leave(cx, entry);
        }
    }

    fn answer(mut self, cx: &mut Cx<'_>, result: &Result<Restarted, CmdError>) {
        self.leave_waits(cx);
        for asker in self.askers {
            asker.answer(result.clone());
        }
    }
}

enum State {
    Waiting(Request),
    Preparing {
        request: Request,
        cancel: CancelToken,
        /// The requests that came after `cancel` fired.
        after: Option<Request>,
        ended: Vec<oneshot::Sender<()>>,
    },
    Committed,
}

#[derive(Default)]
struct Restarts {
    last: u64,
    state: Option<State>,
    /// The exits asked for and not declined.
    exits: usize,
}

impl Restarts {
    fn next(&mut self) -> u64 {
        self.last += 1;
        self.last
    }

    fn waiting(&mut self, id: u64) -> Option<&mut Request> {
        match self.state.as_mut()? {
            State::Waiting(request)
            | State::Preparing {
                after: Some(request), ..
            } => (request.id == id).then_some(request),
            _ => None,
        }
    }

    fn take_waiting(&mut self, id: u64) -> Option<Request> {
        self.waiting(id)?;
        match self.state.as_mut()? {
            State::Preparing { after, .. } => after.take(),
            _ => match self.state.take()? {
                State::Waiting(request) => Some(request),
                _ => None,
            },
        }
    }
}

fn restarts(ed: &mut Editor) -> &mut Restarts {
    ed.ext.get_or_default::<Restarts>()
}

pub fn restart_underway(ed: &Editor) -> bool {
    ed.ext.get::<Restarts>().is_some_and(|r| r.state.is_some())
}

/// A queued or cancelled request must leave ordinary scratch recording alone.
pub(crate) fn saving_restart(ed: &Editor) -> bool {
    match ed.ext.get::<Restarts>().and_then(|r| r.state.as_ref()) {
        Some(State::Preparing { cancel, .. }) => !cancel.is_cancelled(),
        Some(State::Committed) => true,
        Some(State::Waiting(_)) | None => false,
    }
}

pub fn exiting(ed: &Editor) -> bool {
    ed.ext.get::<Restarts>().is_some_and(|r| r.exits > 0)
}

fn exit_error() -> CmdError {
    // The exit questions own the echo area. Callers still get the reason.
    CmdError::Reported("The editor is exiting".into())
}

struct Joined {
    request: u64,
    asker: u64,
    reply: RestartReply,
}

fn ask(
    cx: &mut Cx<'_>,
    approved: Option<StopApproval>,
    for_display: bool,
    env: Env,
) -> Result<Option<Joined>, CmdError> {
    commit::commit_current(cx);
    let ed = cx.editor();
    if exiting(ed) {
        return Err(exit_error());
    }
    if ed.ext.get::<EndRequest>().is_none() {
        return keeps_no_draft(ed).map(|()| None);
    }
    let restarts = restarts(ed);
    let (reply, answer) = oneshot::channel();
    let asker = Asker {
        id: restarts.next(),
        approved,
        for_display,
        entry: None,
        reply,
    };
    let (new, id) = (restarts.next(), asker.id);
    let request = match &mut restarts.state {
        Some(State::Committed) => {
            asker.answer(Ok(Restarted::Restarting));
            new
        }
        Some(State::Preparing {
            request,
            cancel,
            after,
            ..
        }) => {
            if cancel.is_cancelled() {
                let after = after.get_or_insert_with(|| Request::new(new));
                after.join(asker, env);
                after.id
            } else if asker.is_command() {
                asker.answer(Ok(Restarted::Restarting));
                request.id
            } else {
                request.join(asker, env);
                request.id
            }
        }
        Some(State::Waiting(request)) => {
            request.join(asker, env);
            request.id
        }
        None => {
            let mut request = Request::new(new);
            request.join(asker, env);
            restarts.state = Some(State::Waiting(request));
            decide(cx);
            new
        }
    };
    Ok(Some(Joined {
        request,
        asker: id,
        reply: answer,
    }))
}

/// A display request carries the work named in the client’s question and becomes
/// unnecessary if the display returns. A client waits for the actual commit.
pub fn restart(
    cx: &mut Cx<'_>,
    env: Vec<(String, String)>,
    display: Option<StopApproval>,
) -> Result<Option<RestartReply>, CmdError> {
    let for_display = display.is_some();
    let Some(joined) = ask(cx, display, for_display, env)? else {
        return Ok(None);
    };
    cover(cx, joined.request);
    Ok(Some(joined.reply))
}

pub async fn restart_command(core: &AsyncCx, inv: &Invocation, approved: StopApproval) -> CmdResult {
    let (own, joined, _watched) = core.update(|cx| {
        let own = waits::own_token(inv)?;
        let joined = ask(cx, Some(approved), false, Env::new())?
            .ok_or_else(|| CmdError::user("This editor cannot restart by itself"))?;
        let watched = watch(cx, inv, &joined);
        Ok::<_, CmdError>((own, joined, watched))
    })??;
    tokio::select! {
        biased;
        reply = joined.reply => reply.unwrap_or(Err(CmdError::Cancelled)).map(drop),
        () = own.cancelled() => Err(CmdError::Cancelled),
    }
}

fn watch(cx: &mut Cx<'_>, inv: &Invocation, joined: &Joined) -> Option<EntryGuard> {
    let (request, asker) = (joined.request, joined.asker);
    restarts(cx.editor()).waiting(request)?;
    let text = record::restoring(cx.editor()).then(|| RESTORE.to_owned());
    let key = waits::key(cx.editor(), inv.view);
    let entry = waits::push(
        cx,
        Wait {
            frame: Some(inv.frame),
            source: SOURCE,
            text,
            key,
            ended: std::rc::Rc::new(move |cx, _| take_back(cx, request, asker)),
        },
    );
    // The keys typed meanwhile go on, and a quit of theirs does not count as this command's.
    cx.gate().background(inv.id);
    let waiting = restarts(cx.editor()).waiting(request)?;
    if let Some(asker) = waiting.askers.iter_mut().find(|a| a.id == asker) {
        asker.entry = Some(entry);
    }
    cover(cx, request);
    Some(EntryGuard::new(cx, move |cx| unwatch(cx, request, asker)))
}

/// Dropping the waiting command leaves its restart request active.
fn unwatch(cx: &mut Cx<'_>, request: u64, asker: u64) {
    let Some(waiting) = restarts(cx.editor()).waiting(request) else {
        return;
    };
    let left = waiting.askers.iter_mut().find(|a| a.id == asker);
    if let Some(entry) = left.and_then(|a| a.entry.take()) {
        waits::leave(cx, entry);
        cover(cx, request);
    }
}

/// Withdrawing the last request cancels the restart.
fn take_back(cx: &mut Cx<'_>, request: u64, asker: u64) -> bool {
    let restarts = restarts(cx.editor());
    let Some(waiting) = restarts.waiting(request) else {
        return false;
    };
    let Some(at) = waiting.askers.iter().position(|a| a.id == asker) else {
        return false;
    };
    let asker = waiting.askers.remove(at);
    if waiting.askers.is_empty() {
        restarts.take_waiting(request);
    } else {
        cover(cx, request);
    }
    asker.answer(Err(CmdError::Cancelled));
    true
}

fn take_all_back(cx: &mut Cx<'_>, request: u64) -> bool {
    let Some(waiting) = restarts(cx.editor()).take_waiting(request) else {
        return false;
    };
    waiting.answer(cx, &Err(CmdError::Cancelled));
    true
}

/// Keep a client-only restart visible and cancellable when no command is waiting.
fn cover(cx: &mut Cx<'_>, id: u64) {
    let ed = cx.editor();
    let Some(waiting) = restarts(ed).waiting(id) else {
        return;
    };
    let watched = waiting.askers.iter().any(|a| a.entry.is_some());
    if watched {
        if let Some(entry) = waiting.entry.take() {
            waits::leave(cx, entry);
        }
        return;
    }
    if waiting.entry.is_some() {
        return;
    }
    let text = record::restoring(ed).then(|| format!("{RESTORE} for a client"));
    let view = ed.focused_frame().and_then(|frame| ed.focused_view(frame));
    let key = view.and_then(|view| waits::key(ed, view));
    let entry = waits::push(
        cx,
        Wait {
            frame: None,
            source: SOURCE,
            text,
            key,
            ended: std::rc::Rc::new(move |cx, _| take_all_back(cx, id)),
        },
    );
    if let Some(waiting) = restarts(cx.editor()).waiting(id) {
        waiting.entry = Some(entry);
    }
}

/// A restart needs a file to put each draft back in its window.
fn keeps_no_draft(ed: &mut Editor) -> CmdResult {
    super::check_list_edits(ed, "restarting")?;
    crate::buffer::lifecycle::keep_all_unsaved(ed);
    // A save in flight may clear the last edit. The restart checks again once it ends.
    let writing = crate::files::save::writing(ed);
    if let Some((_, b)) = ed
        .buffers
        .iter()
        .find(|(_, b)| b.file.is_none() && b.unsaved_file() && !(writing && b.is_hex()))
    {
        let what = if b.is_hex() {
            "hex views"
        } else {
            "untitled documents"
        };
        return Err(CmdError::user(format!("Save or close {what} before restarting")));
    }
    Ok(())
}

pub(crate) fn restore_over(cx: &mut Cx<'_>) {
    decide(cx);
}

fn decide(cx: &mut Cx<'_>) {
    let ed = cx.editor();
    if record::restoring(ed) {
        return;
    }
    let no_display = display_missing(ed).is_some();
    let restarts = restarts(ed);
    let mut request = match restarts.state.take() {
        Some(State::Waiting(request)) => request,
        other => {
            restarts.state = other;
            return;
        }
    };
    request.leave_waits(cx);
    let (served, wanted): (Vec<_>, Vec<_>) = std::mem::take(&mut request.askers)
        .into_iter()
        .partition(|asker| asker.for_display && !no_display);
    for asker in served {
        asker.answer(Ok(Restarted::NotNeeded));
    }
    if wanted.is_empty() {
        return;
    }
    request.askers = wanted;
    if let Err(refused) = keeps_no_draft(cx.editor()) {
        request.answer(cx, &Err(refused));
        return;
    }
    let id = request.id;
    let approved = request
        .askers
        .iter()
        .rev()
        .find_map(|asker| asker.approved.clone());
    let cancel = CancelToken::quit_scoped(&cx.services().interrupt.quit);
    self::restarts(cx.editor()).state = Some(State::Preparing {
        request,
        cancel: cancel.clone(),
        after: None,
        ended: Vec::new(),
    });
    end(cx, End::Restart { id, cancel, approved });
    // `end` may already have answered everyone. During preparation, commands
    // return immediately but clients wait for the outcome.
    let Some(State::Preparing { request, cancel, .. }) = &mut self::restarts(cx.editor()).state else {
        return;
    };
    let underway = match cancel.check() {
        Ok(()) => Ok(Restarted::Restarting),
        Err(stopped) => Err(stopped.into()),
    };
    let (commands, clients) = std::mem::take(&mut request.askers)
        .into_iter()
        .partition::<Vec<_>, _>(|asker| asker.is_command());
    request.askers = clients;
    for command in commands {
        command.answer(underway.clone());
    }
}

/// Check cancellation and request exit in the same turn, after writing recovery copies.
pub fn commit_restart(
    cx: &mut Cx<'_>,
    id: u64,
    leave: impl FnOnce(&mut Cx<'_>, Vec<(String, String)>) -> CmdResult,
) {
    let env = match &restarts(cx.editor()).state {
        Some(State::Preparing { request, cancel, .. }) if request.id == id => {
            cancel.check().map(|()| request.env.clone())
        }
        _ => return,
    };
    // `leave` compares the buffers' versions.
    cx.editor().flush_all();
    match env.map_err(CmdError::from).and_then(|env| leave(cx, env)) {
        Ok(()) => {
            let committed = restarts(cx.editor()).state.replace(State::Committed);
            if let Some(State::Preparing { request, .. }) = committed {
                request.answer(cx, &Ok(Restarted::Restarting));
            }
            waits::end_all(cx, Ended::Restarting);
        }
        Err(err) => restart_failed(cx, id, err),
    }
}

/// Call only once the recovery write ends. Queued requests can restart immediately.
pub fn restart_failed(cx: &mut Cx<'_>, id: u64, err: CmdError) {
    let restarts = restarts(cx.editor());
    let (request, cancel, after) = match restarts.state.take() {
        Some(State::Preparing {
            request,
            cancel,
            after,
            ..
        }) if request.id == id => (request, cancel, after),
        other => {
            restarts.state = other;
            return;
        }
    };
    restarts.state = after.map(State::Waiting);
    let err = if cancel.is_cancelled() {
        CmdError::Cancelled
    } else {
        cx.editor().report_error("server.restart", &err);
        err
    };
    request.answer(cx, &Err(err));
    decide(cx);
}

/// Even a declined exit cancels an uncommitted restart.
pub fn exit_begun(cx: &mut Cx<'_>) {
    commit::commit_current(cx);
    let restarts = restarts(cx.editor());
    restarts.exits += 1;
    let mut down = Vec::new();
    match &mut restarts.state {
        Some(State::Waiting(request)) => {
            let id = request.id;
            down.extend(restarts.take_waiting(id));
        }
        Some(State::Preparing {
            request,
            cancel,
            after,
            ..
        }) => {
            // Keep the record until the write stops to prevent overlapping writes.
            cancel.cancel();
            down.push(std::mem::replace(request, Request::new(request.id)));
            down.extend(after.take());
        }
        Some(State::Committed) | None => {}
    }
    for request in down {
        request.answer(cx, &Err(exit_error()));
    }
    if cx.editor().ending() {
        waits::end_all(cx, Ended::Exiting);
    }
}

pub fn exit_declined(cx: &mut Cx<'_>) {
    let restarts = restarts(cx.editor());
    restarts.exits = restarts.exits.saturating_sub(1);
}

pub async fn recovery_write_ended(core: &AsyncCx) {
    let writing = core.update(|cx| match &mut restarts(cx.editor()).state {
        Some(State::Preparing { ended, .. }) => {
            let (tx, rx) = oneshot::channel();
            ended.push(tx);
            Some(rx)
        }
        _ => None,
    });
    if let Ok(Some(writing)) = writing {
        // Dropping the record wakes us.
        let _ = writing.await;
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::path::PathBuf;
    use std::rc::Rc;
    use std::sync::Arc;

    use ned_base::InvocationId;
    use ned_display::DisplayEvent;

    use super::*;
    use crate::command::{InvokeOrigin, Prefix};
    use crate::server::tests::TestCore;
    use crate::server::{Frontend, display_event};
    use crate::session::record::{Paused, pause, pause_now};

    type Outcome = Result<Restarted, CmdError>;
    type Ends = Rc<RefCell<Vec<(u64, CancelToken)>>>;

    impl TestCore {
        fn ends(&self) -> Ends {
            let ends = Ends::default();
            let heard = Rc::clone(&ends);
            self.update(|cx| {
                cx.editor().ext.insert(EndRequest(Rc::new(move |cx, how| {
                    if let End::Restart { id, cancel, .. } = how {
                        assert!(!record::restoring(cx.editor()), "the session is whole");
                        heard.borrow_mut().push((id, cancel));
                    }
                })));
            });
            ends
        }

        fn restoring(&self) -> Paused {
            self.update(pause_now)
        }

        fn client(&self, display: &str) -> oneshot::Receiver<Outcome> {
            let env = match display {
                "" => Env::new(),
                display => vec![("DISPLAY".to_owned(), display.to_owned())],
            };
            self.update(|cx| restart(cx, env, None))
                .expect("not exiting")
                .expect("the editor can end")
        }

        fn commit(&self, id: u64) -> Env {
            let mut got = Env::new();
            self.update(|cx| {
                commit_restart(cx, id, |_, env| {
                    got = env;
                    Ok(())
                });
            });
            got
        }

        fn press(&self) -> bool {
            let frame = self.read(|ed| ed.focused_frame().expect("a frame"));
            self.update(|cx| waits::take(cx, frame))
        }

        fn shown(&self) -> Option<String> {
            self.read(|ed| crate::redisplay::modeline::activity(ed, SOURCE).map(|a| a.text.clone()))
        }

        fn invocation(&self) -> Invocation {
            self.update(|cx| {
                let cancel = CancelToken::quit_scoped(&cx.services().interrupt.quit);
                let ed = cx.editor();
                let frame = ed.focused_frame().expect("a frame");
                let view = ed.focused_view(frame).expect("a window");
                Invocation {
                    id: InvocationId::default(),
                    command: ned_base::CommandId(0),
                    frame,
                    view,
                    buffer: ed.views[view].buffer,
                    prompt: None,
                    prefix: Prefix::None,
                    keys: ned_display::KeySeq::Keys(Default::default()),
                    origin: InvokeOrigin::Key,
                    last: None,
                    shift_translated: false,
                    cancel,
                    press: None,
                    typed: true,
                }
            })
        }

        fn run<T>(&self, test: impl Future<Output = T>) -> T {
            tokio::task::LocalSet::new().block_on(&self.rt, test)
        }
    }

    fn answer(client: &mut oneshot::Receiver<Outcome>) -> Outcome {
        client.try_recv().expect("answered")
    }

    fn waits(client: &mut oneshot::Receiver<Outcome>) -> bool {
        matches!(client.try_recv(), Err(oneshot::error::TryRecvError::Empty))
    }

    #[test]
    fn a_restart_asked_for_during_the_restore_runs_once_in_the_turn_it_ends() {
        let t = TestCore::new();
        let ends = t.ends();
        t.run(async {
            let (first, second) = (t.restoring(), t.restoring());
            let inv = t.invocation();
            let mut command = std::pin::pin!(restart_command(&t.core, &inv, StopApproval::default()));
            assert!(futures_util::poll!(command.as_mut()).is_pending());
            let mut client = t.client("");
            drop(first);
            t.drain();
            assert!(ends.borrow().is_empty(), "a restore still runs");
            drop(second);
            assert!(ends.borrow().is_empty(), "the guard ends in a turn of its own");
            t.drain();
            assert_eq!(ends.borrow().len(), 1, "decided before any task ran");
            command.await.expect("under way");
            assert!(waits(&mut client));
            let id = ends.borrow()[0].0;
            t.commit(id);
            assert_eq!(answer(&mut client).unwrap(), Restarted::Restarting);
            assert_eq!(ends.borrow().len(), 1);
        });
    }

    #[test]
    fn a_press_takes_back_only_its_own_request() {
        let t = TestCore::new();
        let ends = t.ends();
        t.run(async {
            let restoring = t.restoring();
            let inv = t.invocation();
            let mut older = std::pin::pin!(restart_command(&t.core, &inv, StopApproval::default()));
            assert!(futures_util::poll!(older.as_mut()).is_pending());
            let mut newer = std::pin::pin!(restart_command(&t.core, &inv, StopApproval::default()));
            assert!(futures_util::poll!(newer.as_mut()).is_pending());
            let mut client = t.client("");
            assert!(t.press());
            assert!(matches!(newer.await, Err(CmdError::Cancelled)));
            assert!(
                futures_util::poll!(older.as_mut()).is_pending(),
                "one press, one request"
            );
            assert!(t.press());
            assert!(matches!(older.await, Err(CmdError::Cancelled)));
            assert!(waits(&mut client), "the client keeps the restart");
            drop(restoring);
            t.drain();
            assert_eq!(ends.borrow().len(), 1);
        });
    }

    /// The UI can advance the quit generation while the end handler is still running.
    #[test]
    fn a_quit_while_the_binary_starts_the_write_stops_the_restart_for_everyone() {
        let t = TestCore::new();
        let ends = t.ends();
        t.run(async {
            let heard = t
                .update(|cx| cx.editor().ext.get::<EndRequest>().cloned())
                .unwrap();
            t.update(|cx| {
                let quit = Arc::clone(&cx.services().interrupt.quit);
                cx.editor().ext.insert(EndRequest(Rc::new(move |cx, how| {
                    quit.bump();
                    (heard.0)(cx, how);
                })));
            });
            let inv = t.invocation();
            assert!(matches!(
                restart_command(&t.core, &inv, StopApproval::default()).await,
                Err(CmdError::Cancelled)
            ));
            let id = ends.borrow()[0].0;
            t.update(|cx| commit_restart(cx, id, |_, _| panic!("a stopped restart never exits")));
            assert!(!t.read(restart_underway));
        });
    }

    #[test]
    fn the_apis_restart_hears_the_draft_check() {
        let t = TestCore::new();
        let ends = t.ends();
        t.run(async {
            let restoring = t.restoring();
            let mut client = t.client("");
            t.update(|cx| {
                let draft = crate::files::context::untitled(cx.editor(), PathBuf::new());
                cx.edit(draft).unwrap().replace(0..0, "draft").unwrap();
            });
            assert!(waits(&mut client));
            drop(restoring);
            t.drain();
            assert!(matches!(answer(&mut client), Err(CmdError::User(_))));
            assert!(ends.borrow().is_empty());
            assert!(!t.read(restart_underway));
        });
    }

    #[test]
    fn a_dropped_command_leaves_its_entry_and_its_request() {
        let t = TestCore::new();
        let ends = t.ends();
        t.run(async {
            let restoring = t.restoring();
            let inv = t.invocation();
            let mut command = Box::pin(restart_command(&t.core, &inv, StopApproval::default()));
            assert!(futures_util::poll!(command.as_mut()).is_pending());
            drop(command);
            t.drain();
            assert!(t.read(|ed| waits::reaches(ed, ed.focused_frame().unwrap())));
            drop(restoring);
            t.drain();
            assert_eq!(ends.borrow().len(), 1);
            assert!(!t.press(), "no entry outlives the decision");
        });
    }

    #[test]
    fn a_request_after_a_take_back_brings_its_own_display() {
        let t = TestCore::new();
        let ends = t.ends();
        t.run(async {
            let restoring = t.restoring();
            let mut old = t.client(":1");
            assert!(t.press());
            assert!(matches!(answer(&mut old), Err(CmdError::Cancelled)));
            let mut new = t.client(":2");
            let _later = t.client(":3");
            drop(restoring);
            t.drain();
            let id = ends.borrow()[0].0;
            assert_eq!(
                t.commit(id),
                [("DISPLAY".to_owned(), ":2".to_owned())],
                "the first request that names one"
            );
            assert_eq!(answer(&mut new).unwrap(), Restarted::Restarting);
        });
    }

    #[test]
    fn a_display_that_came_back_needs_no_restart() {
        let t = TestCore::new();
        let ends = t.ends();
        t.run(async {
            t.set_option("server.persistent", crate::value::Value::Bool(true))
                .unwrap();
            let missing = DisplayEvent::Missing {
                reason: "none".into(),
            };
            t.update(|cx| display_event(cx, missing));
            let restoring = t.restoring();
            let mut client = t
                .update(|cx| restart(cx, Env::new(), Some(StopApproval::default())))
                .unwrap()
                .expect("a restart");
            t.update(|cx| crate::server::state_mut(cx.editor()).display = crate::server::Display::Present);
            drop(restoring);
            t.drain();
            assert_eq!(answer(&mut client).unwrap(), Restarted::NotNeeded);
            assert!(ends.borrow().is_empty());
            assert!(!t.read(restart_underway));
            assert!(
                t.update(|cx| crate::server::open_frame(cx, Frontend::Gui, None))
                    .is_ok()
            );
        });
    }

    #[test]
    fn no_session_restore_starts_beside_a_restart() {
        let t = TestCore::new();
        let ends = t.ends();
        let refused = || matches!(pause(&t.core), Err(CmdError::Reported(_)));
        t.run(async {
            let restoring = t.restoring();
            let _client = t.client("");
            assert!(refused(), "waiting");
            drop(restoring);
            t.drain();
            assert!(refused(), "preparing");
            let id = ends.borrow()[0].0;
            t.commit(id);
            assert!(refused(), "committed");
        });
    }

    #[test]
    fn an_exit_takes_the_restart_down_and_its_refusal_lets_a_new_one_start() {
        let t = TestCore::new();
        let ends = t.ends();
        t.run(async {
            let restoring = t.restoring();
            let inv = t.invocation();
            let mut command = std::pin::pin!(restart_command(&t.core, &inv, StopApproval::default()));
            assert!(futures_util::poll!(command.as_mut()).is_pending());
            let mut client = t.client("");
            t.update(exit_begun);
            assert!(matches!(command.await, Err(CmdError::Reported(_))));
            assert!(matches!(answer(&mut client), Err(CmdError::Reported(_))));
            let refused = t.update(|cx| restart(cx, Env::new(), None));
            assert!(matches!(refused, Err(CmdError::Reported(_))));
            t.update(exit_declined);
            drop(restoring);
            t.drain();
            assert!(ends.borrow().is_empty(), "it does not come back by itself");

            let mut client = t.client("");
            let (id, cancel) = ends.borrow()[0].clone();
            t.update(exit_begun);
            assert!(matches!(answer(&mut client), Err(CmdError::Reported(_))));
            assert!(cancel.is_cancelled(), "the write stops");
            let mut ended = std::pin::pin!(recovery_write_ended(&t.core));
            assert!(
                futures_util::poll!(ended.as_mut()).is_pending(),
                "the exit's own write waits for it"
            );
            t.update(exit_declined);
            let mut next = t.client("");
            assert_eq!(ends.borrow().len(), 1, "one write at a time");
            t.update(|cx| commit_restart(cx, id, |_, _| panic!("a stopped restart never exits")));
            ended.await;
            assert_eq!(ends.borrow().len(), 2);
            let id = ends.borrow()[1].0;
            t.commit(id);
            assert_eq!(answer(&mut next).unwrap(), Restarted::Restarting);
            recovery_write_ended(&t.core).await;
        });
    }

    #[test]
    fn a_request_after_a_stop_waits_for_the_write_to_end() {
        let t = TestCore::new();
        let ends = t.ends();
        t.run(async {
            let mut stopped = t.client(":1");
            t.core.services().interrupt.quit.bump();
            let inv = t.invocation();
            let mut command = std::pin::pin!(restart_command(&t.core, &inv, StopApproval::default()));
            assert!(futures_util::poll!(command.as_mut()).is_pending());
            assert!(waits(&mut stopped), "its worker may still write");
            let mut taken_back = std::pin::pin!(restart_command(&t.core, &inv, StopApproval::default()));
            assert!(futures_util::poll!(taken_back.as_mut()).is_pending());
            t.update(|cx| crate::redisplay::modeline::reveal_running(cx.editor()));
            assert_eq!(t.shown(), None, "no notice for the stopped write");
            assert!(t.press());
            assert!(matches!(taken_back.await, Err(CmdError::Cancelled)));
            let id = ends.borrow()[0].0;
            t.update(|cx| restart_failed(cx, id, CmdError::Cancelled));
            assert!(matches!(answer(&mut stopped), Err(CmdError::Cancelled)));
            assert_eq!(ends.borrow().len(), 2, "in the turn the old one ended");
            command.await.expect("under way");
        });
    }

    #[test]
    fn a_committed_restart_and_an_exit_end_every_wait() {
        for exits in [false, true] {
            let t = TestCore::new();
            let ends = t.ends();
            t.run(async {
                let heard = Rc::new(RefCell::new(Vec::new()));
                for frame in [None, t.read(Editor::focused_frame)] {
                    let heard = Rc::clone(&heard);
                    t.update(|cx| {
                        waits::push(
                            cx,
                            Wait {
                                frame,
                                source: "test",
                                text: Some("Waiting".into()),
                                key: None,
                                ended: Rc::new(move |_, why| {
                                    heard.borrow_mut().push(why);
                                    true
                                }),
                            },
                        )
                    });
                }
                if exits {
                    t.update(exit_begun);
                    assert!(heard.borrow().is_empty(), "the questions can be answered no");
                    t.update(|cx| {
                        crate::server::decide_end(cx);
                        exit_begun(cx);
                    });
                    assert_eq!(*heard.borrow(), [Ended::Exiting; 2]);
                } else {
                    let _client = t.client("");
                    let id = ends.borrow()[0].0;
                    t.commit(id);
                    assert_eq!(*heard.borrow(), [Ended::Restarting; 2]);
                }
                assert!(!t.press());
            });
        }
    }
}
