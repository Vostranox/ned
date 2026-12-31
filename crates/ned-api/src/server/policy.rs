// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Profiles override method defaults within the limits of [`USER_ONLY`] and [`AGENT_NEVER`].
//! Ancestry is no sandbox. A process outside ned's tree can appear to be the user's,
//! and on Linux an orphan adopted as a job can call `editor.wait` and `askpass.read`.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ned_api_proto::methods::{
    CommandRegister, ExtensionAttach, ExtensionNext, ExtensionReply, KeymapBind, Method, OptionDefine,
};
use ned_base::{BufferId, CallerId, CancelToken, ErrorKind, SessionId};
use ned_core::buffer::{BufferFlags, BufferSpec};
use ned_core::mode::{self, activate};
use ned_core::option::store::{SetRequest, set_now};
use ned_core::option::{OptScope, Source};
use ned_core::prompt::notify;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::CoreSender;
use ned_core::value::Value;
use ned_core::view::display_rule::{DisplayAction, DisplayParams, Fit, display_buffer};
use ned_core::view::view::TRUNCATE_LINES;
use ned_core::{AsyncCx, BufferKind, Cx};
use ned_rpc::RpcError;
use ned_text::Text;
use parking_lot::{Mutex, RwLock};
use rustc_hash::{FxHashMap, FxHashSet};

use super::question::{Question, Subject};
use crate::methods::{MethodSpec, failure, prompting, refused};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Policy {
    Allow,
    Prompt,
    /// Falls back to `Prompt` without a proposal sink or a reviewable method.
    Review,
    Deny,
}

impl Policy {
    pub fn parse(name: &str) -> Option<Policy> {
        Some(match name {
            "allow" => Policy::Allow,
            "prompt" => Policy::Prompt,
            "review" => Policy::Review,
            "deny" => Policy::Deny,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Policy::Allow => "allow",
            Policy::Prompt => "prompt",
            Policy::Review => "review",
            Policy::Deny => "deny",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CallerClass {
    User,
    /// A job ned started on its own. Commands the user typed count as `User`.
    Job,
    Agent,
}

impl CallerClass {
    /// The class's name (`user`, `job`, `agent`): also its default profile.
    pub fn name(self) -> &'static str {
        match self {
            CallerClass::User => "user",
            CallerClass::Job => "job",
            CallerClass::Agent => "agent",
        }
    }

    pub fn parse(name: &str) -> Option<CallerClass> {
        Some(match name {
            "user" => CallerClass::User,
            "job" => CallerClass::Job,
            "agent" => CallerClass::Agent,
            _ => return None,
        })
    }

    /// The class's rank for token grants. A token may keep or lower this rank.
    pub fn privilege(self) -> u8 {
        match self {
            CallerClass::User => 2,
            CallerClass::Agent => 1,
            CallerClass::Job => 0,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Caller {
    pub id: CallerId,
    pub class: CallerClass,
    pub session: Option<SessionId>,
    pub pid: Option<u32>,
    pub profile: Arc<str>,
}

impl Caller {
    pub fn describe(&self) -> String {
        match self.pid {
            Some(pid) => format!("{} (pid {pid})", self.class.name()),
            None => self.class.name().to_owned(),
        }
    }
}

/// Extensions may connect as jobs before registration. Their tokens identify the run.
pub const JOB_METHODS: &[&str] = &[
    "initialize",
    "ping",
    "editor.wait",
    "askpass.read",
    "git.hook",
    ExtensionAttach::NAME,
    CommandRegister::NAME,
    KeymapBind::NAME,
    OptionDefine::NAME,
    ExtensionNext::NAME,
    ExtensionReply::NAME,
];

pub const AGENT_NEVER: &[&str] = &["lua.eval", "askpass.read", "frame.new", "server.exit"];

pub const USER_ONLY: &[&str] = &["lua.eval", "frame.new", "server.exit"];

/// A profile and a method.
type PolicyKey = (Arc<str>, Arc<str>);

#[derive(Clone, Debug, Default)]
pub struct Policies(Arc<RwLock<FxHashMap<PolicyKey, Policy>>>);

impl Policies {
    pub fn set(&self, profile: &str, method: &str, policy: Option<Policy>) {
        self.replace(profile, method, policy);
    }

    pub(crate) fn replace(&self, profile: &str, method: &str, policy: Option<Policy>) -> Option<Policy> {
        let key = (Arc::from(profile), Arc::from(method));
        let mut table = self.0.write();
        match policy {
            Some(policy) => table.insert(key, policy),
            None => table.remove(&key),
        }
    }

    /// The connection checks its built-in methods separately.
    pub fn decide(&self, caller: &Caller, spec: &MethodSpec) -> Policy {
        let name = spec.name;
        let set = self
            .0
            .read()
            .get(&(Arc::clone(&caller.profile), Arc::from(name)))
            .copied();
        match caller.class {
            CallerClass::User => set.unwrap_or(Policy::Allow),
            CallerClass::Job if USER_ONLY.contains(&name) => Policy::Deny,
            CallerClass::Job => set.unwrap_or(if JOB_METHODS.contains(&name) {
                Policy::Allow
            } else {
                Policy::Deny
            }),
            CallerClass::Agent if AGENT_NEVER.contains(&name) => Policy::Deny,
            CallerClass::Agent => set.unwrap_or(spec.agent),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Answer {
    Once,
    /// `always` covers the same subject for this session or, without one, this connection.
    Always,
}

const CHOICES: [&str; 3] = ["allow", "always", "deny"];

const LOOK_FIRST: [&str; 2] = ["show", "deny"];

const CALL_BUFFER: &str = "Agent call";

pub(crate) async fn confirm(
    core: &CoreSender,
    caller: CallerId,
    question: Question,
    cancel: &CancelToken,
) -> Result<Answer, RpcError> {
    let cancel = cancel.clone();
    prompting(core, caller, move |core| {
        Box::pin(async move { ask(&core, question, &cancel).await })
    })
    .await?
}

fn denied() -> RpcError {
    refused(ErrorKind::PermissionDenied, "denied by the user")
}

/// Offer approval only after the user can see the whole call, opening a buffer if needed.
async fn ask(core: &AsyncCx, question: Question, cancel: &CancelToken) -> Result<Answer, RpcError> {
    if let Some(call) = &question.brief
        && core
            .update(|cx| notify::fits(cx, call))
            .map_err(|err| failure(&err))?
    {
        return choose(core, call, &question.logged, cancel).await;
    }
    let title = question.title;
    let long = format!("{title}, too long to show here");
    let looked = notify::choose_logged_as(core, &long, &LOOK_FIRST, cancel, &question.logged)
        .await
        .map_err(|err| failure(&err))?;
    if looked != Some(0) {
        return Err(denied());
    }
    let (buffer, name) = core
        .update(|cx| show_call(cx, question.whole))
        .map_err(|err| failure(&err))?
        .ok_or_else(|| refused(ErrorKind::Unsupported, "no window to show the call in"))?;
    let shown = format!("{title}, shown in {name}");
    let answer = choose(core, &shown, &question.logged, cancel).await;
    core.update(|cx| cx.editor().kill_buffer(buffer))
        .map_err(|err| failure(&err))?;
    answer
}

async fn choose(core: &AsyncCx, text: &str, logged: &str, cancel: &CancelToken) -> Result<Answer, RpcError> {
    match notify::choose_logged_as(core, text, &CHOICES, cancel, logged)
        .await
        .map_err(|err| failure(&err))?
    {
        Some(0) => Ok(Answer::Once),
        Some(1) => Ok(Answer::Always),
        _ => Err(denied()),
    }
}

/// The popup takes focus because the user explicitly chose to read the full call.
fn show_call(cx: &mut Cx<'_>, text: Text) -> Option<(BufferId, Arc<str>)> {
    let ed = cx.editor();
    let buffer = ed.create_buffer(
        BufferSpec::new(CALL_BUFFER, BufferKind::Special)
            .tool("agent-call")
            .with_text(text)
            .with_flags(BufferFlags::READ_ONLY),
    );
    if let Some(mode) = mode::named(ed, "page") {
        let _ = activate::set_major(cx, buffer, mode);
    }
    // A line cut at the window's edge would hide its rest again.
    if let Some(option) = cx.editor().reg.options.id(TRUNCATE_LINES.name) {
        let wrapped = SetRequest {
            option,
            scope: OptScope::Buffer(buffer),
            value: Some(Value::Bool(false)),
            source: Source::Session,
        };
        let _ = set_now(cx, wrapped);
    }
    // Half the frame: a popup is fitted to the text's lines, and these may each wrap to many rows.
    let shown = DisplayParams {
        height: Fit::Max(50),
        ..DisplayParams::POPUP
    };
    if display_buffer(cx, buffer, DisplayAction::BottomPopup, shown).is_none() {
        cx.editor().kill_buffer(buffer);
        return None;
    }
    let name = Arc::clone(cx.editor().buffers.get(buffer)?.name());
    Some((buffer, name))
}

/// Share allowances and limits across a session's separate `ned` connections.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Account {
    Session(SessionId),
    Caller(CallerId),
}

impl Account {
    fn of(caller: &Caller) -> Account {
        caller
            .session
            .map_or(Account::Caller(caller.id), Account::Session)
    }
}

#[derive(Debug, Default)]
pub struct Allowances(Mutex<FxHashMap<Account, FxHashSet<Subject>>>);

impl Allowances {
    pub fn allows(&self, caller: &Caller, subject: &Subject) -> bool {
        self.0
            .lock()
            .get(&Account::of(caller))
            .is_some_and(|allowed| allowed.contains(subject))
    }

    pub fn allow(&self, caller: &Caller, subject: Subject) {
        self.0
            .lock()
            .entry(Account::of(caller))
            .or_default()
            .insert(subject);
    }

    pub fn forget(&self, caller: CallerId) {
        self.0.lock().remove(&Account::Caller(caller));
    }
}

struct Limit {
    method: &'static str,
    calls: usize,
    window: Duration,
}

const LIMITS: [Limit; 3] = [
    Limit {
        method: "notify.show",
        calls: 1,
        window: Duration::from_secs(10),
    },
    Limit {
        method: "file.open",
        calls: 10,
        window: Duration::from_secs(60),
    },
    Limit {
        method: "prompt.ask",
        calls: 10,
        window: Duration::from_secs(60),
    },
];

#[derive(Debug, Default)]
pub struct RateLimits(Mutex<FxHashMap<(Account, &'static str), VecDeque<Instant>>>);

impl RateLimits {
    pub fn check(&self, caller: &Caller, method: &str, now: Instant) -> Result<(), RpcError> {
        if caller.class != CallerClass::Agent {
            return Ok(());
        }
        let Some(limit) = LIMITS.iter().find(|l| l.method == method) else {
            return Ok(());
        };
        let mut table = self.0.lock();
        let calls = table.entry((Account::of(caller), limit.method)).or_default();
        while calls
            .front()
            .is_some_and(|t| now.duration_since(*t) >= limit.window)
        {
            calls.pop_front();
        }
        if calls.len() >= limit.calls {
            return Err(refused(
                ErrorKind::Busy,
                format!(
                    "{method} is limited to {} per {} s for agents",
                    limit.calls,
                    limit.window.as_secs()
                ),
            ));
        }
        calls.push_back(now);
        Ok(())
    }

    pub fn forget(&self, caller: CallerId) {
        self.0
            .lock()
            .retain(|(who, _), _| *who != Account::Caller(caller));
    }
}

/// Lua can set policies before the server starts.
pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.extension(Policies::default());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::methods::Exec;

    fn caller(class: CallerClass) -> Caller {
        Caller {
            id: CallerId::default(),
            class,
            session: None,
            pid: Some(7),
            profile: Arc::from(class.name()),
        }
    }

    fn spec(name: &'static str, agent: Policy) -> MethodSpec {
        MethodSpec {
            name,
            doc: "",
            exec: Exec::View,
            mutates: false,
            agent,
        }
    }

    #[test]
    fn a_profile_overrides_within_the_bounds() {
        let policies = Policies::default();
        policies.set("agent", "buffer.read", Some(Policy::Prompt));
        policies.set("agent", "lua.eval", Some(Policy::Allow));
        let agent = caller(CallerClass::Agent);
        assert_eq!(
            policies.decide(&agent, &spec("buffer.read", Policy::Allow)),
            Policy::Prompt
        );
        assert_eq!(
            policies.decide(&agent, &spec("lua.eval", Policy::Deny)),
            Policy::Deny
        );
        policies.set("agent", "buffer.read", None);
        assert_eq!(
            policies.decide(&agent, &spec("buffer.read", Policy::Allow)),
            Policy::Allow
        );
    }

    #[test]
    fn always_holds_for_the_agents_session_across_its_connections() {
        let allowances = Allowances::default();
        let session: SessionId = slotmap::KeyData::from_ffi(1 << 32 | 3).into();
        let first = Caller {
            session: Some(session),
            ..caller(CallerClass::Agent)
        };
        let next = Caller {
            id: slotmap::KeyData::from_ffi(1 << 32 | 5).into(),
            ..first.clone()
        };
        let (undo, save) = (Subject::new("command.run edit.undo"), Subject::new("buffer.save"));
        allowances.allow(&first, undo.clone());
        assert!(
            allowances.allows(&next, &undo),
            "another connection of the session"
        );
        assert!(
            !allowances.allows(&next, &Subject::new("command.run file.delete")),
            "only that subject"
        );
        assert!(
            !allowances.allows(&next, &undo.clone().with_detail("twice")),
            "only what the question said it does"
        );
        let alone = caller(CallerClass::Agent);
        allowances.allow(&alone, save.clone());
        allowances.forget(alone.id);
        assert!(
            !allowances.allows(&alone, &save),
            "a sessionless caller's ends with it"
        );
        assert!(allowances.allows(&next, &undo));
    }

    #[test]
    fn agents_get_one_notification_per_ten_seconds() {
        let limits = RateLimits::default();
        let agent = caller(CallerClass::Agent);
        let start = Instant::now();
        assert!(limits.check(&agent, "notify.show", start).is_ok());
        let err = limits.check(&agent, "notify.show", start).unwrap_err();
        assert_eq!(err.data_kind(), Some("busy"));
        assert!(
            limits
                .check(&agent, "notify.show", start + Duration::from_secs(10))
                .is_ok()
        );
        assert!(
            limits
                .check(&caller(CallerClass::User), "notify.show", start)
                .is_ok()
        );
    }
}
