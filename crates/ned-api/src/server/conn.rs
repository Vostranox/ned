// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! One ned-api connection. A client can half-close after sending requests and still
//! receive replies for up to [`EOF_GRACE`].

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use futures_util::future::BoxFuture;
use ned_api_proto::PROTOCOL_VERSION;
use ned_api_proto::events::KNOWN;
use ned_api_proto::handoff::{RestartDisplay, Startup, StartupAck};
use ned_api_proto::methods::{
    AskpassRead, BufferCreate, CallerInfo, Capabilities, EditorWait, Empty, EventsSubscribe,
    EventsUnsubscribe, Initialize, InitializeParams, InitializeResult, InstanceInfo, Method, Ping,
    ServerInfo, SubscribeParams, SubscribeResult, UnsubscribeParams,
};
use ned_base::{CancelToken, ErrorKind, WireId};
use ned_core::registry::{RegisterError, Registrar};
use ned_platform::ipc::{PeerCred, Stream};
use ned_rpc::framing::ndjson;
use ned_rpc::{Dialect, Incoming, Limits, Notification, Peer, PeerConfig, RawJson, Reply, Request, RpcError};
use parking_lot::Mutex;
use rustc_hash::FxHashMap;

use super::identity::session_name;
use super::policy::{self, Answer, Caller, CallerClass, Policy};
use super::question::{Question, Subject};
use super::{Shared, VERSION, instance_info, ring};
use crate::methods::{ApiMethod, Exec, MethodCx, decode, encode, gone, refused, settled};

pub const EOF_GRACE: Duration = Duration::from_secs(1);

const BUILTIN: [(&str, &[CallerClass]); 7] = [
    (
        Initialize::NAME,
        &[CallerClass::User, CallerClass::Agent, CallerClass::Job],
    ),
    (
        Ping::NAME,
        &[CallerClass::User, CallerClass::Agent, CallerClass::Job],
    ),
    (
        InstanceInfo::NAME,
        &[CallerClass::User, CallerClass::Agent, CallerClass::Job],
    ),
    (
        Startup::NAME,
        &[CallerClass::User, CallerClass::Agent, CallerClass::Job],
    ),
    (RestartDisplay::NAME, &[CallerClass::User]),
    (EventsSubscribe::NAME, &[CallerClass::User, CallerClass::Agent]),
    (EventsUnsubscribe::NAME, &[CallerClass::User, CallerClass::Agent]),
];

pub(crate) fn builtin_classes(method: &str) -> Option<&'static [CallerClass]> {
    BUILTIN
        .iter()
        .find(|(name, _)| *name == method)
        .map(|(_, classes)| *classes)
}

pub(crate) async fn serve(shared: Arc<Shared>, stream: Stream, cred: PeerCred) {
    if !cred.is_current_user() {
        tracing::warn!(target: "ned_api", user = %cred.user, "a connection of another user was refused");
        return;
    }
    // Parent lookups can block on `/proc` reads on Linux.
    let (roles, inspector, ned) = (shared.roles.clone(), Arc::clone(&shared.inspector), shared.pid);
    let identified = shared
        .rt
        .spawn_blocking(move || roles.identify(cred.pid, ned, |pid| inspector.parent(pid)))
        .await;
    let identified = match identified {
        Ok(identified) => identified,
        Err(err) => {
            tracing::warn!(target: "ned_api", %err, "a connection's caller could not be identified");
            return;
        }
    };
    let registration = shared
        .roles
        .register_caller(identified.session, identified.terminal);
    let id = registration.id();
    let caller = Caller {
        id,
        class: identified.class,
        session: identified.session,
        pid: cred.pid,
        profile: Arc::from(identified.class.name()),
    };
    let conn = Arc::new(Conn {
        shared: Arc::clone(&shared),
        caller: Mutex::new(caller),
        registration,
        subscriptions: Mutex::default(),
        next_subscription: AtomicU64::new(0),
        closing: CancelToken::detached(),
    });
    let (reader, writer) = stream.into_split();
    let limits = Limits::API;
    let config = PeerConfig::new("ned-api", Dialect::NED_API, limits)
        .with_eof_grace(EOF_GRACE)
        .with_offload(shared.offload.clone());
    let peer = Peer::start(
        &shared.rt,
        config,
        ndjson::reader(reader, &limits),
        ndjson::writer(writer),
        Handler(Arc::clone(&conn)),
    );
    let reason = peer.closed().await;
    tracing::debug!(target: "ned_api", ?reason, "a connection ended");
    conn.closing.cancel();
    shared.edit_clients.lock().remove(&id);
    shared.fifos.forget(id);
    shared.limits.forget(id);
    shared.allowances.forget(id);
    shared.core.apply("locations stream closed", move |cx| {
        let _ = crate::methods::frame::take_offer(cx.editor(), id);
        super::ext::host::link(cx.editor()).detach(id);
        crate::methods::locations::disconnected(cx, id)
    });
}

struct Verdict {
    policy: Policy,
    subject: Subject,
    /// A method-supplied subject needs approval before review can access it.
    vetted: bool,
    /// The user chose `always`.
    allowed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Decided {
    Allowed,
    ByUser,
    Reviewed,
}

struct Conn {
    shared: Arc<Shared>,
    caller: Mutex<Caller>,
    registration: super::identity::Registration,
    subscriptions: Mutex<FxHashMap<u64, CancelToken>>,
    next_subscription: AtomicU64,
    closing: CancelToken,
}

struct Handler(Arc<Conn>);

impl Incoming for Handler {
    fn request(&self, peer: &Peer, request: Request, cancel: CancelToken) -> BoxFuture<'static, Reply> {
        let conn = Arc::clone(&self.0);
        let Request { method, params, .. } = request;
        if let Some(classes) = builtin_classes(&method) {
            if !classes.contains(&conn.caller().class) {
                let refusal = denied(&method, conn.caller().class);
                return Box::pin(async move { Err(refusal) });
            }
            if method == Initialize::NAME {
                // Apply the grant in reader order, before the next request samples the caller.
                let caller = conn.initialize(params);
                return Box::pin(async move { conn.initialize_result(caller?) });
            }
            if method == Startup::NAME {
                return Box::pin(async move {
                    let files_ok = conn.startup_files(&cancel).await?;
                    encode(&StartupAck {
                        pid: conn.shared.pid,
                        files_ok,
                    })
                });
            }
            if method == RestartDisplay::NAME {
                return Box::pin(async move {
                    conn.startup_files(&cancel).await?;
                    crate::methods::frame::restart_display(
                        &conn.shared.core,
                        conn.registration.id(),
                        cancel,
                        decode(params)?,
                    )
                    .await?;
                    encode(&Empty {})
                });
            }
            let peer = peer.clone();
            return Box::pin(async move { conn.builtin(&method, params, peer) });
        }
        if method == EditorWait::NAME {
            conn.shared
                .edit_clients
                .lock()
                .insert(conn.registration.id(), peer.clone());
        }
        conn.dispatch(method, params, cancel)
    }

    fn notification(&self, _peer: &Peer, _notification: Notification) -> BoxFuture<'static, ()> {
        Box::pin(async {})
    }
}

fn denied(method: &str, class: CallerClass) -> RpcError {
    refused(
        ErrorKind::PermissionDenied,
        format!("{method} is not allowed for this caller ({})", class.name()),
    )
}

impl Conn {
    /// Startup idle follows the visits and delivery of their queued keyboard input.
    async fn startup_files(&self, cancel: &CancelToken) -> Result<bool, RpcError> {
        let mut visits = self.shared.startup_files_ok.subscribe();
        tokio::select! {
            result = visits.wait_for(Option::is_some) => Ok(*result.map_err(|_| RpcError::cancelled())? == Some(true)),
            () = cancel.cancelled() => Err(RpcError::cancelled()),
            () = self.shared.stop.cancelled() => Err(RpcError::cancelled()),
        }
    }

    fn caller(&self) -> Caller {
        self.caller.lock().clone()
    }

    fn builtin(self: &Arc<Self>, method: &str, params: Option<RawJson>, peer: Peer) -> Reply {
        match method {
            Ping::NAME => encode(&Empty {}),
            InstanceInfo::NAME => encode(&instance_info(self.shared.listening_endpoint())),
            EventsSubscribe::NAME => self.subscribe(peer, params),
            _ => self.unsubscribe(params),
        }
    }

    fn initialize(&self, params: Option<RawJson>) -> Result<Caller, RpcError> {
        let params: InitializeParams = decode(params)?;
        if let Some(token) = params.token.as_deref() {
            self.narrow(token);
        }
        Ok(self.caller())
    }

    fn initialize_result(&self, caller: Caller) -> Reply {
        let table = self.shared.methods.load();
        let mut methods: Vec<String> = BUILTIN
            .iter()
            // Only the launcher needs these handshakes.
            .filter(|(name, _)| !matches!(*name, Startup::NAME | RestartDisplay::NAME))
            .map(|(name, _)| (*name).to_owned())
            .chain(table.names().into_iter().map(str::to_owned))
            .collect();
        methods.sort_unstable();
        methods.dedup();
        let lua = table
            .get("lua.eval")
            .is_some_and(|m| self.shared.policies.decide(&caller, &m.spec()) == Policy::Allow);
        let endpoint = self.shared.listening_endpoint();
        encode(&InitializeResult {
            protocol_version: PROTOCOL_VERSION,
            server: ServerInfo {
                name: "ned".to_owned(),
                version: VERSION.to_owned(),
                instance: endpoint.map(|e| e.instance.clone()).unwrap_or_default(),
                pid: self.shared.pid,
            },
            caller: CallerInfo {
                class: caller.class.name().to_owned(),
                profile: caller.profile.to_string(),
                pid: caller.pid,
                session: caller.session.map(WireId::to_wire),
            },
            methods,
            events: KNOWN.iter().map(|(name, _)| (*name).to_owned()).collect(),
            capabilities: Capabilities { lua },
        })
    }

    /// `NED_TOKEN` may bind a session but must never raise the caller's privilege rank.
    fn narrow(&self, token: &str) {
        let Some(grant) = self.shared.roles.grant(token) else {
            return;
        };
        let mut caller = self.caller.lock();
        if grant.class.privilege() <= caller.class.privilege() {
            caller.class = grant.class;
            caller.session = grant.session.or(caller.session);
            if let Some(session) = grant.session {
                self.registration.bind(session);
            }
            caller.profile = Arc::from(grant.class.name());
        }
    }

    /// `since` is the last event seen. Omit it to receive only new events.
    fn subscribe(self: &Arc<Self>, peer: Peer, params: Option<RawJson>) -> Reply {
        let params: SubscribeParams = decode(params)?;
        let head = self.shared.ring.head();
        let id = self.next_subscription.fetch_add(1, Ordering::Relaxed) + 1;
        let stop = self.closing.child();
        self.subscriptions.lock().insert(id, stop.clone());
        let subscription = ring::Subscription {
            id,
            from: params.since.unwrap_or(head).saturating_add(1),
            names: params.names,
            stop,
        };
        let conn = Arc::clone(self);
        self.shared.rt.spawn(async move {
            ring::stream(conn.shared.ring.clone(), peer, subscription).await;
            conn.subscriptions.lock().remove(&id);
        });
        encode(&SubscribeResult {
            subscription: id,
            seq: head,
        })
    }

    fn unsubscribe(&self, params: Option<RawJson>) -> Reply {
        let params: UnsubscribeParams = decode(params)?;
        let stop = self.subscriptions.lock().remove(&params.subscription);
        stop.ok_or_else(|| refused(ErrorKind::NotFound, "no such subscription"))?
            .cancel();
        encode(&Empty {})
    }

    fn dispatch(
        self: Arc<Self>,
        name: String,
        params: Option<RawJson>,
        cancel: CancelToken,
    ) -> BoxFuture<'static, Reply> {
        let caller = self.caller();
        let Some(method) = self.shared.methods.load().get(&name).cloned() else {
            return Box::pin(async move { Err(RpcError::method_not_found(&name)) });
        };
        if method.spec().exec != Exec::Background {
            return Box::pin(async move { self.run(&method, caller, params, cancel).await });
        }
        // The turn is taken here, on the reader, so the caller's calls keep their arrival order.
        let mut turn = self.shared.fifos.enter(caller.id);
        let rt = self.shared.rt.clone();
        // The task keeps the turn until the command ends, even after cancellation.
        let task = rt.spawn(async move {
            tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(RpcError::cancelled()),
                () = turn.wait() => {}
            }
            let reply = self.run(&method, caller, params, cancel).await;
            drop(turn);
            reply
        });
        Box::pin(async move {
            task.await
                .unwrap_or_else(|err| Err(RpcError::internal(format!("the call's task failed: {err}"))))
        })
    }

    async fn run(
        &self,
        method: &Arc<dyn ApiMethod>,
        caller: Caller,
        params: Option<RawJson>,
        cancel: CancelToken,
    ) -> Reply {
        let spec = method.spec();
        let shared = &self.shared;
        // A second launch must not take the opening view. SSH itself needs askpass to finish.
        if spec.name != AskpassRead::NAME && shared.startup_files_ok.borrow().is_none() {
            self.startup_files(&cancel).await?;
        }
        if caller.class == CallerClass::User
            && matches!(spec.name, EditorWait::NAME | BufferCreate::NAME)
            && let Some(mut layout) = shared.startup_layout.clone()
        {
            tokio::select! {
                _ = layout.changed() => {}
                () = cancel.cancelled() => return Err(RpcError::cancelled()),
                () = shared.stop.cancelled() => return Err(RpcError::cancelled()),
            }
        }
        let cx = MethodCx {
            caller: caller.clone(),
            view: shared.views.latest(),
            core: shared.core.clone(),
            cancel: cancel.clone(),
            offload: shared.offload.clone(),
        };
        let mut params = params;
        let verdict = match self.decide(method, &cx, &mut params).await {
            Ok(verdict) => verdict,
            Err(err) => {
                shared
                    .audit
                    .record(&caller, spec.name, params.as_ref(), &refusal(&err));
                return Err(err);
            }
        };
        let name = verdict.subject.name.clone();
        if let Err(err) = shared.limits.check(&caller, spec.name, Instant::now()) {
            shared
                .audit
                .record(&caller, &name, params.as_ref(), "rate limited");
            return Err(err);
        }
        // Keep auditing calls covered by an `always` answer.
        let audited = caller.class == CallerClass::Agent && (spec.mutates || verdict.policy != Policy::Allow);
        let audit_params = params.clone();
        let (outcome, how) = match verdict.policy {
            Policy::Allow => (method.call(cx, params).await, Decided::Allowed),
            Policy::Deny => (Err(denied(spec.name, caller.class)), Decided::Allowed),
            Policy::Prompt if verdict.allowed => (method.call(cx, params).await, Decided::Allowed),
            Policy::Prompt => match self
                .confirm(&cx, spec.name, &verdict.subject, params.as_ref())
                .await
            {
                Ok(()) => (method.call(cx, params).await, Decided::ByUser),
                Err(err) => (Err(err), Decided::ByUser),
            },
            Policy::Review => self.review(method, &verdict, cx, params).await,
        };
        if spec.exec != Exec::View {
            settled(&shared.core, &cancel).await;
        }
        if audited {
            let decision = match (&outcome, how) {
                (Ok(_), Decided::Allowed) => "allowed".to_owned(),
                (Ok(_), Decided::ByUser) => "allowed by the user".to_owned(),
                (Ok(_), Decided::Reviewed) => "reviewed".to_owned(),
                (Err(err), _) => refusal(err),
            };
            shared
                .audit
                .record(&caller, &name, audit_params.as_ref(), &decision);
        }
        outcome
    }

    async fn decide(
        &self,
        method: &Arc<dyn ApiMethod>,
        cx: &MethodCx,
        params: &mut Option<RawJson>,
    ) -> Result<Verdict, RpcError> {
        let spec = method.spec();
        let shared = &self.shared;
        let mut policy = shared.policies.decide(&cx.caller, &spec);
        let checked = if cx.caller.class == CallerClass::Agent && policy != Policy::Deny {
            method.agent_check(cx.clone(), params).await?
        } else {
            None
        };
        let vetted = checked.is_some();
        if vetted && policy == Policy::Allow {
            policy = Policy::Prompt;
        }
        let subject = checked.unwrap_or_else(|| Subject::new(spec.name));
        let allowed = matches!(policy, Policy::Prompt | Policy::Review)
            && shared.allowances.allows(&cx.caller, &subject);
        Ok(Verdict {
            policy,
            subject,
            vetted,
            allowed,
        })
    }

    async fn confirm(
        &self,
        cx: &MethodCx,
        method: &str,
        subject: &Subject,
        params: Option<&RawJson>,
    ) -> Result<(), RpcError> {
        let named = match cx.caller.session {
            Some(id) => cx
                .core
                .call("ned-api caller", move |cx| session_name(cx.editor(), id))
                .await
                .map_err(gone)?,
            None => None,
        };
        let who = named.unwrap_or_else(|| cx.caller.describe());
        let method = method.to_owned();
        let (asked, raw) = (subject.clone(), params.cloned());
        let question = cx
            .offload
            .run(params.map_or(0, RawJson::len), &cx.cancel, move || {
                Question::of(&who, &method, &asked, raw.as_ref())
            })
            .await
            .map_err(|_| RpcError::cancelled())?;
        if policy::confirm(&self.shared.core, cx.caller.id, question, &cx.cancel).await? == Answer::Always {
            self.shared.allowances.allow(&cx.caller, subject.clone());
        }
        Ok(())
    }

    async fn review(
        &self,
        method: &Arc<dyn ApiMethod>,
        verdict: &Verdict,
        cx: MethodCx,
        params: Option<RawJson>,
    ) -> (Reply, Decided) {
        let name = method.spec().name;
        let reviewing = self
            .shared
            .core
            .call("ned-api review", |cx| {
                cx.editor().reg.hooks.proposal_sink.is_some()
            })
            .await;
        let proposal = match reviewing {
            Err(gone_core) => return (Err(gone(gone_core)), Decided::Reviewed),
            Ok(true) => method.propose(cx.clone(), params.clone()),
            Ok(false) => None,
        };
        // `always` lets a call without a review run. It never stands in for a review.
        let ask = !verdict.allowed && (verdict.vetted || proposal.is_none());
        if ask && let Err(err) = self.confirm(&cx, name, &verdict.subject, params.as_ref()).await {
            return (Err(err), Decided::ByUser);
        }
        match proposal {
            Some(proposal) => (proposal.await, Decided::Reviewed),
            None if ask => (method.call(cx, params).await, Decided::ByUser),
            None => (method.call(cx, params).await, Decided::Allowed),
        }
    }
}

fn refusal(err: &RpcError) -> String {
    format!("refused: {}", err.data_kind().unwrap_or("error"))
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::disallowed_methods,
        reason = "the test thread prepares files and waits for the editor"
    )]

    use super::*;

    fn connection() -> (ned_app::headless::Harness, Arc<Conn>) {
        let (h, server) = crate::server::unavailable_listener();
        let registration = server.shared.roles.register_caller(None, None);
        let caller = Caller {
            id: registration.id(),
            class: CallerClass::User,
            session: None,
            pid: None,
            profile: "user".into(),
        };
        let conn = Arc::new(Conn {
            shared: server.shared,
            caller: Mutex::new(caller),
            registration,
            subscriptions: Mutex::default(),
            next_subscription: AtomicU64::new(0),
            closing: CancelToken::detached(),
        });
        (h, conn)
    }

    fn pipe(conn: &Arc<Conn>) -> (Peer, tokio::io::DuplexStream) {
        let (client, server) = tokio::io::duplex(4096);
        let (reader, writer) = tokio::io::split(server);
        let limits = Limits {
            queue_messages: 1,
            ..Limits::API
        };
        let peer = Peer::start(
            &tokio::runtime::Handle::current(),
            PeerConfig::new("test", Dialect::NED_API, limits),
            ndjson::reader(reader, &limits),
            ndjson::writer(writer),
            Handler(conn.clone()),
        );
        (peer, client)
    }

    #[test]
    fn a_pipelined_call_sees_the_grant_before_the_initialize_reply_is_polled() {
        let (h, conn) = connection();
        h.services_runtime().block_on(async {
            let token = conn
                .shared
                .roles
                .issue_token(crate::server::identity::Grant {
                    class: CallerClass::Job,
                    session: None,
                })
                .expect("a token");
            let (peer, _client) = pipe(&conn);
            let handler = Handler(conn);
            let request = |method: &str, params: serde_json::Value| Request {
                method: method.to_owned(),
                params: Some(RawJson::encode(&params).unwrap()),
                id: ned_rpc::Id::Int(1),
            };
            let init = handler.request(
                &peer,
                request("initialize", serde_json::json!({"token":token})),
                CancelToken::never(),
            );
            let next = handler.request(
                &peer,
                request("events.subscribe", serde_json::json!({})),
                CancelToken::never(),
            );
            assert_eq!(next.await.unwrap_err().data_kind(), Some("permission_denied"));
            assert_eq!(
                init.await
                    .unwrap()
                    .decode::<InitializeResult>()
                    .unwrap()
                    .caller
                    .class,
                "job"
            );
            peer.close();
        });
    }

    #[test]
    fn a_lost_stream_releases_its_subscription_id() {
        let (h, conn) = connection();
        h.services_runtime().block_on(async {
            let (peer, _client) = pipe(&conn);
            for _ in 0..=ring::CAPACITY {
                conn.shared.ring.publish(ring::ApiEvent {
                    name: "test.fired".into(),
                    params: RawJson::null(),
                });
            }
            conn.subscribe(
                peer.clone(),
                Some(RawJson::encode(&serde_json::json!({"since":0})).unwrap()),
            )
            .unwrap();
            tokio::time::timeout(Duration::from_secs(3), async {
                while !conn.subscriptions.lock().is_empty() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            peer.close();
        });
    }

    #[test]
    fn the_loss_notice_waits_for_a_full_queue_and_unsubscribe_cancels_it() {
        use tokio::io::{AsyncBufReadExt, BufReader};
        let (_h, conn) = connection();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let (peer, client) = pipe(&conn);
            let ring = ring::ApiEvents::default();
            ring.publish(ring::ApiEvent {
                name: "test.fired".into(),
                params: RawJson::null(),
            });
            // On this runtime no writer runs between filling the queue and polling the stream.
            peer.try_notify("full", &()).unwrap();
            let sub = |id, stop| ring::Subscription {
                id,
                from: 1,
                names: vec![],
                stop,
            };
            let stop = CancelToken::detached();
            let mut cancelled = Box::pin(ring::stream(ring.clone(), peer.clone(), sub(1, stop.clone())));
            assert!(futures_util::poll!(&mut cancelled).is_pending());
            stop.cancel();
            assert!(futures_util::poll!(cancelled).is_ready());
            let mut stream = Box::pin(ring::stream(ring, peer.clone(), sub(2, CancelToken::never())));
            assert!(futures_util::poll!(&mut stream).is_pending());
            tokio::time::timeout(Duration::from_secs(3), async {
                stream.await;
                let mut lines = BufReader::new(client).lines();
                assert!(lines.next_line().await.unwrap().unwrap().contains("full"));
                let line = lines.next_line().await.unwrap().unwrap();
                let notice: serde_json::Value = serde_json::from_str(&line).unwrap();
                assert_eq!(notice["method"], "events.lost");
                assert_eq!(notice["params"]["subscription"], 2);
                assert_eq!(notice["params"]["next_expected"], 1);
            })
            .await
            .unwrap();
            peer.close();
        });
    }
}
