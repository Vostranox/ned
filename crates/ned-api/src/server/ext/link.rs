// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The core queues commands and option changes for `extension.next`. Only commands
//! need an `extension.reply`.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use ned_api_proto::methods::{ExtensionCall, ExtensionCallKind};
use ned_base::{CallerId, CancelToken, ErrorKind};
use parking_lot::Mutex;
use rustc_hash::FxHashMap;
use tokio::sync::{Notify, oneshot, watch};

use crate::server::identity;

/// A new generation invalidates connections attached to an older run.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Run {
    pub(crate) name: Arc<str>,
    pub(crate) generation: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Answer {
    Done(Option<String>),
    Failed(String),
}

struct Pending {
    run: Run,
    /// Set when a connection takes the call. Untaken calls survive a registration reconnect.
    serving: Option<CallerId>,
    answer: oneshot::Sender<Answer>,
}

/// Dropping the waiter retracts a queued command so it cannot run after cancellation.
struct Waiter {
    link: Arc<Link>,
    run: Run,
    id: u64,
}

impl Drop for Waiter {
    fn drop(&mut self) {
        self.link.pending.lock().remove(&self.id);
        if let Some(queue) = self.link.queues.lock().get_mut(&self.run) {
            queue.calls.retain(|call| !is_command(call, self.id));
        }
    }
}

fn is_command(call: &ExtensionCall, id: u64) -> bool {
    call.kind == ExtensionCallKind::Command && call.id == id
}

struct Queue {
    calls: VecDeque<ExtensionCall>,
    ready: Arc<Notify>,
    started: watch::Sender<bool>,
}

impl Queue {
    /// Register before the queue lock is released. End wakes all registered readers.
    fn listen(&self) -> impl Future<Output = ()> + use<> {
        let mut ready = Box::pin(Arc::clone(&self.ready).notified_owned());
        ready.as_mut().enable();
        ready
    }
}

impl Default for Queue {
    fn default() -> Self {
        Queue {
            calls: VecDeque::new(),
            ready: Arc::default(),
            started: watch::Sender::new(false),
        }
    }
}

#[derive(Default)]
pub(crate) struct Link {
    tokens: Mutex<FxHashMap<String, Run>>,
    // Keep an ended attachment until disconnect so a late poll sees the same end as a waiting one.
    attached: Mutex<FxHashMap<CallerId, Option<Run>>>,
    queues: Mutex<FxHashMap<Run, Queue>>,
    pending: Mutex<FxHashMap<u64, Pending>>,
    next_id: AtomicU64,
}

impl Link {
    pub(crate) fn issue(&self, run: &Run) -> Result<String, identity::TokenError> {
        self.issue_from(run, getrandom::fill)
    }

    fn issue_from(&self, run: &Run, fill: identity::Entropy) -> Result<String, identity::TokenError> {
        let token = identity::random_token_from(fill)?;
        self.tokens.lock().insert(token.clone(), run.clone());
        self.queues.lock().insert(run.clone(), Queue::default());
        Ok(token)
    }

    pub(crate) fn run_of(&self, token: &str) -> Option<Run> {
        self.tokens.lock().get(token).cloned()
    }

    pub(crate) fn attach(&self, caller: CallerId, token: &str, cancel: &CancelToken) -> Option<Run> {
        let mut attached = self.attached.lock();
        if cancel.is_cancelled() {
            return None;
        }
        let run = self.run_of(token)?;
        attached.insert(caller, Some(run.clone()));
        Some(run)
    }

    pub(crate) fn detach(&self, caller: CallerId) {
        if self.attached.lock().remove(&caller).is_some() {
            self.pending.lock().retain(|_, call| call.serving != Some(caller));
        }
    }

    /// Records that `run`'s process started and is registered as the user's.
    pub(crate) fn started(&self, run: &Run) {
        if let Some(queue) = self.queues.lock().get(run) {
            queue.started.send_replace(true);
        }
    }

    pub(crate) async fn wait_started(&self, run: &Run) -> bool {
        let Some(mut started) = self.queues.lock().get(run).map(|q| q.started.subscribe()) else {
            return false;
        };
        // The sender goes with the run's queue, which ends the wait.
        started.wait_for(|started| *started).await.is_ok()
    }

    pub(crate) fn attached(&self, caller: CallerId) -> Result<Run, ErrorKind> {
        self.attached
            .lock()
            .get(&caller)
            .ok_or(ErrorKind::PermissionDenied)?
            .clone()
            .ok_or(ErrorKind::NotFound)
    }

    /// Dropping the pending senders tells waiting commands that the run ended.
    pub(crate) fn end(&self, run: &Run) {
        self.tokens.lock().retain(|_, r| r != run);
        for attachment in self.attached.lock().values_mut() {
            if attachment.as_ref() == Some(run) {
                *attachment = None;
            }
        }
        if let Some(queue) = self.queues.lock().remove(run) {
            queue.ready.notify_waiters();
        }
        self.pending.lock().retain(|_, p| &p.run != run);
    }

    pub(crate) fn push(
        self: &Arc<Self>,
        run: &Run,
        command: &str,
        prefix: Option<i64>,
        buffer: Option<u64>,
    ) -> Option<impl Future<Output = Result<Answer, oneshot::error::RecvError>> + use<>> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let call = ExtensionCall {
            id,
            kind: ExtensionCallKind::Command,
            name: command.to_owned(),
            prefix,
            buffer,
            ..ExtensionCall::default()
        };
        let (answer, receiver) = oneshot::channel();
        // The answer's sender waits before the call is visible: the extension may answer at once.
        self.pending.lock().insert(
            id,
            Pending {
                run: run.clone(),
                serving: None,
                answer,
            },
        );
        if self.enqueue(run, call).is_none() {
            self.pending.lock().remove(&id);
            return None;
        }
        let waiter = Waiter {
            link: Arc::clone(self),
            run: run.clone(),
            id,
        };
        Some(async move {
            let _waiter = waiter;
            receiver.await
        })
    }

    pub(crate) fn changed(&self, run: &Run, name: &str, value: serde_json::Value) {
        let call = ExtensionCall {
            kind: ExtensionCallKind::Option,
            name: name.to_owned(),
            value: Some(value),
            ..ExtensionCall::default()
        };
        let _ = self.enqueue(run, call);
    }

    fn enqueue(&self, run: &Run, call: ExtensionCall) -> Option<()> {
        let mut queues = self.queues.lock();
        let queue = queues.get_mut(run)?;
        queue.calls.push_back(call);
        queue.ready.notify_one();
        Some(())
    }

    /// Cancellation can remove the pending entry before it removes the queued command.
    pub(crate) async fn next(&self, run: &Run, caller: CallerId) -> Option<ExtensionCall> {
        loop {
            let ready = {
                // Keep detach from passing between taking the call and recording who must answer it.
                let attached = self.attached.lock();
                if attached.get(&caller)?.as_ref()? != run {
                    return None;
                }
                let mut queues = self.queues.lock();
                let queue = queues.get_mut(run)?;
                while let Some(call) = queue.calls.pop_front() {
                    if call.kind == ExtensionCallKind::Command {
                        let mut pending = self.pending.lock();
                        let Some(entry) = pending.get_mut(&call.id) else {
                            continue;
                        };
                        entry.serving = Some(caller);
                    }
                    return Some(call);
                }
                queue.listen()
            };
            ready.await;
        }
    }

    pub(crate) fn reply(&self, run: &Run, id: u64, answer: Answer) -> bool {
        let mut pending = self.pending.lock();
        match pending.get(&id) {
            Some(p) if &p.run == run => {}
            _ => return false,
        }
        pending.remove(&id).is_some_and(|p| p.answer.send(answer).is_ok())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods, reason = "each test owns its Tokio runtime")]

    use super::*;

    fn run(name: &str, generation: u64) -> Run {
        Run {
            name: Arc::from(name),
            generation,
        }
    }

    #[test]
    fn a_randomness_failure_issues_no_token_and_records_no_run() {
        let link = Link::default();
        let hello = run("hello", 1);
        let err = link
            .issue_from(&hello, |_| Err(getrandom::Error::UNSUPPORTED))
            .expect_err("no token without randomness");
        assert!(err.to_string().contains("randomness"), "{err}");
        assert!(link.tokens.lock().is_empty());
        assert!(link.queues.lock().is_empty(), "no run was created");
    }

    #[tokio::test]
    async fn cancelling_a_command_releases_the_waiter_and_rejects_a_late_reply() {
        let link = Arc::new(Link::default());
        let run = run("hello", 1);
        let token = link.issue(&run).unwrap();
        let caller = CallerId::default();
        link.attach(caller, &token, &CancelToken::never());
        let answer = link.push(&run, "hello.greet", None, None).unwrap();
        let call = link.next(&run, caller).await.unwrap();
        drop(answer);
        assert!(link.pending.lock().is_empty());
        assert!(!link.reply(&run, call.id, Answer::Done(None)));
    }

    #[tokio::test]
    async fn a_command_cancelled_before_it_is_taken_never_reaches_the_extension() {
        let link = Arc::new(Link::default());
        let run = run("hello", 1);
        let token = link.issue(&run).unwrap();
        let caller = CallerId::default();
        link.attach(caller, &token, &CancelToken::never()).unwrap();
        let answer = link.push(&run, "hello.greet", None, None).unwrap();
        drop(answer);
        link.changed(&run, "hello.loud", serde_json::Value::Bool(true));
        let call = link.next(&run, caller).await.unwrap();
        assert_eq!(
            (call.kind, call.name.as_str()),
            (ExtensionCallKind::Option, "hello.loud")
        );
        assert!(link.queues.lock()[&run].calls.is_empty());
    }

    #[tokio::test]
    async fn all_readers_observe_the_end_of_a_run() {
        let link = Link::default();
        let run = run("hello", 1);
        link.issue(&run).unwrap();
        let (a, b) = {
            let queues = link.queues.lock();
            let queue = &queues[&run];
            (queue.listen(), queue.listen())
        };
        link.end(&run);
        // Both waiters have to see the wake even before their first poll outside the lock.
        assert!(futures_util::poll!(a).is_ready());
        assert!(futures_util::poll!(b).is_ready());
        assert_eq!(link.next(&run, CallerId::default()).await, None);
    }

    #[tokio::test]
    async fn disconnect_fails_only_the_commands_taken_by_that_connection() {
        let link = Arc::new(Link::default());
        let run = run("hello", 1);
        let token = link.issue(&run).unwrap();
        let roles = identity::Roles::default();
        let first = roles.register_caller(None, None);
        let second = roles.register_caller(None, None);
        for caller in [first.id(), second.id()] {
            link.attach(caller, &token, &CancelToken::never()).unwrap();
        }
        let push = || link.push(&run, "hello.greet", None, None).unwrap();
        let (a, b, c, queued) = (push(), push(), push(), push());
        link.next(&run, first.id()).await.unwrap();
        let other = link.next(&run, second.id()).await.unwrap();
        link.next(&run, first.id()).await.unwrap();
        link.detach(first.id());
        for answer in [a, c] {
            assert!(matches!(
                futures_util::poll!(std::pin::pin!(answer)),
                std::task::Poll::Ready(Err(_))
            ));
        }
        assert_eq!(link.next(&run, first.id()).await, None);
        let last = link.next(&run, second.id()).await.unwrap();
        for (call, answer) in [(other, b), (last, queued)] {
            assert!(link.reply(&run, call.id, Answer::Done(None)));
            assert_eq!(answer.await.unwrap(), Answer::Done(None));
        }
    }

    #[tokio::test]
    async fn attaching_waits_for_the_process_to_be_the_users() {
        let link = Arc::new(Link::default());
        let hello = run("hello", 1);
        let token = link.issue(&hello).unwrap();
        assert_eq!(link.run_of(&token), Some(hello.clone()));
        let waiting = {
            let (link, hello) = (Arc::clone(&link), hello.clone());
            tokio::spawn(async move { link.wait_started(&hello).await })
        };
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished(), "it waits until the process is registered");
        link.started(&hello);
        assert!(waiting.await.unwrap());
        assert!(link.wait_started(&hello).await, "a started run answers at once");
        let ended = run("hello", 2);
        link.issue(&ended).unwrap();
        let waiting = {
            let (link, ended) = (Arc::clone(&link), ended.clone());
            tokio::spawn(async move { link.wait_started(&ended).await })
        };
        tokio::task::yield_now().await;
        link.end(&ended);
        assert!(!waiting.await.unwrap(), "an ended run ends the wait");
    }

    #[tokio::test]
    async fn an_ended_run_fails_its_calls_and_its_reader() {
        let link = Arc::new(Link::default());
        let hello = run("hello", 1);
        let token = link.issue(&hello).unwrap();
        let caller = CallerId::default();
        link.attach(caller, &token, &CancelToken::never());
        let answer = link.push(&hello, "hello.greet", None, None).unwrap();
        link.end(&hello);
        assert!(answer.await.is_err(), "the pending call fails");
        assert_eq!(link.next(&hello, caller).await, None);
        assert_eq!(link.attached(caller), Err(ErrorKind::NotFound));
        link.detach(caller);
        assert_eq!(link.attached(caller), Err(ErrorKind::PermissionDenied));
        assert!(link.push(&hello, "hello.greet", None, None).is_none());
        let again = run("hello", 2);
        link.issue(&again).unwrap();
        assert_eq!(
            link.attach(caller, &token, &CancelToken::never()),
            None,
            "the old token is gone"
        );
    }
}
