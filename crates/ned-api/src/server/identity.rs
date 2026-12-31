// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Classify callers by process ancestry. A loop or depth limit can hide an agent,
//! so treat an incomplete chain as an agent without a session. Reparenting can erase
//! that evidence entirely. On Linux ned adopts its orphaned descendants as jobs.
//! A process started by an outside service for an agent has no agent in its ancestry.

use std::fmt::Write as _;
use std::sync::Arc;

use ned_base::{CallerId, SessionId, TermId};
use ned_core::Editor;
use ned_core::registry::{RegisterError, Registrar};
use parking_lot::RwLock;
use rustc_hash::{FxHashMap, FxHashSet};

use super::policy::CallerClass;

pub const MAX_ANCESTRY: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Grant {
    pub class: CallerClass,
    pub session: Option<SessionId>,
}

#[derive(Debug, Default)]
struct RoleTable {
    callers: slotmap::SlotMap<CallerId, (Option<SessionId>, Option<TermId>)>,
    agents: FxHashMap<u32, SessionId>,
    terminals: FxHashMap<u32, TermId>,
    commands: FxHashSet<u32>,
    tokens: FxHashMap<String, Grant>,
    entropy: Option<Entropy>,
}

/// If system randomness fails, abort the launch. Never substitute a predictable token.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TokenError(getrandom::Error);

impl std::fmt::Display for TokenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "cannot issue an access token: the system's randomness failed ({})",
            self.0
        )
    }
}

impl std::error::Error for TokenError {}

pub type Entropy = fn(&mut [u8]) -> Result<(), getrandom::Error>;

pub(crate) fn random_token_from(fill: Entropy) -> Result<String, TokenError> {
    let mut bytes = [0u8; 16];
    fill(&mut bytes).map_err(TokenError)?;
    Ok(bytes.iter().fold(String::with_capacity(32), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    }))
}

#[derive(Clone, Debug, Default)]
pub struct Roles(Arc<RwLock<RoleTable>>);

/// A live caller id shared by API and IDE connections. The last owner releases the slot.
pub struct Registration {
    roles: Roles,
    id: CallerId,
}

impl Registration {
    pub(super) fn bind(&self, session: SessionId) {
        if let Some((agent, _)) = self.roles.0.write().callers.get_mut(self.id) {
            *agent = Some(session);
        }
    }

    pub fn id(&self) -> CallerId {
        self.id
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.roles.0.write().callers.remove(self.id);
    }
}

impl Roles {
    pub fn register_caller(&self, session: Option<SessionId>, terminal: Option<TermId>) -> Registration {
        let id = self.0.write().callers.insert((session, terminal));
        Registration {
            roles: self.clone(),
            id,
        }
    }

    pub fn caller(&self, id: CallerId) -> Option<(Option<SessionId>, Option<TermId>)> {
        self.0.read().callers.get(id).copied()
    }

    pub fn register_agent(&self, pid: u32, session: SessionId) {
        self.0.write().agents.insert(pid, session);
    }

    pub fn register_terminal(&self, shell: u32, term: TermId) {
        self.0.write().terminals.insert(shell, term);
    }

    /// Descendants of user-typed commands inherit user access, just like terminal commands.
    pub fn register_command(&self, pid: u32) {
        self.0.write().commands.insert(pid);
    }

    pub fn forget(&self, pid: u32) {
        let mut table = self.0.write();
        table.agents.remove(&pid);
        table.terminals.remove(&pid);
        table.commands.remove(&pid);
    }

    /// `NED_TOKEN` carries 32 hexadecimal digits.
    pub fn issue_token(&self, grant: Grant) -> Result<String, TokenError> {
        let fill = self.0.read().entropy.unwrap_or(getrandom::fill);
        self.issue_token_from(grant, fill)
    }

    /// Used to exercise launch failures when system randomness is unavailable.
    pub fn take_randomness_from(&self, fill: Entropy) {
        self.0.write().entropy = Some(fill);
    }

    fn issue_token_from(&self, grant: Grant, fill: Entropy) -> Result<String, TokenError> {
        let token = random_token_from(fill)?;
        self.0.write().tokens.insert(token.clone(), grant);
        Ok(token)
    }

    pub fn revoke_token(&self, token: &str) {
        self.0.write().tokens.remove(token);
    }

    pub fn grant(&self, token: &str) -> Option<Grant> {
        self.0.read().tokens.get(token).copied()
    }

    /// Process lookups can block. Run them off the core and service workers,
    /// outside the registry lock.
    pub fn identify(&self, peer: Option<u32>, ned: u32, parent: impl Fn(u32) -> Option<u32>) -> Identified {
        let settles = |pid: u32| pid == ned || self.0.read().agents.contains_key(&pid);
        let (chain, whole) = walk(peer, parent, settles);
        let table = self.0.read();
        let mut found = classify(&chain, ned, &table.agents, &table.terminals, &table.commands);
        if !whole {
            found.class = CallerClass::Agent;
        }
        found
    }
}

pub fn roles(ed: &Editor) -> Option<Roles> {
    ed.ext.get::<Roles>().cloned()
}

pub struct SessionNames(pub fn(&Editor, SessionId) -> Option<String>);

pub(crate) fn session_name(ed: &Editor, id: SessionId) -> Option<String> {
    ed.ext.get::<SessionNames>()?.0(ed, id)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identified {
    pub class: CallerClass,
    pub session: Option<SessionId>,
    pub terminal: Option<TermId>,
    /// Its ancestry, the peer first.
    pub chain: Vec<u32>,
}

pub fn ancestry(peer: Option<u32>, parent: impl Fn(u32) -> Option<u32>) -> Vec<u32> {
    walk(peer, parent, |_| false).0
}

/// The flag is false only when a loop or the depth limit cut the walk short.
fn walk(
    peer: Option<u32>,
    parent: impl Fn(u32) -> Option<u32>,
    last: impl Fn(u32) -> bool,
) -> (Vec<u32>, bool) {
    let mut chain = Vec::new();
    let mut seen = FxHashSet::default();
    let mut next = peer.filter(|&pid| pid > 1);
    while let Some(pid) = next {
        if chain.len() == MAX_ANCESTRY || !seen.insert(pid) {
            return (chain, false);
        }
        chain.push(pid);
        if last(pid) {
            break;
        }
        next = parent(pid).filter(|&pid| pid > 1);
    }
    (chain, true)
}

/// The editor's own clients connect as the user.
fn classify(
    chain: &[u32],
    ned: u32,
    agents: &FxHashMap<u32, SessionId>,
    terminals: &FxHashMap<u32, TermId>,
    commands: &FxHashSet<u32>,
) -> Identified {
    let identified = |class, session, terminal| Identified {
        class,
        session,
        terminal,
        chain: chain.to_vec(),
    };
    if chain.first() == Some(&ned) {
        return identified(CallerClass::User, None, None);
    }
    for (depth, pid) in chain.iter().enumerate() {
        if let Some(session) = agents.get(pid) {
            return identified(CallerClass::Agent, Some(*session), None);
        }
        if *pid == ned {
            let terminal = chain[..depth].iter().find_map(|p| terminals.get(p).copied());
            let typed = chain[..depth].iter().any(|p| commands.contains(p));
            return match terminal {
                Some(term) => identified(CallerClass::User, None, Some(term)),
                None if typed => identified(CallerClass::User, None, None),
                None => identified(CallerClass::Job, None, None),
            };
        }
    }
    identified(CallerClass::User, None, None)
}

/// Features can register processes before the server starts.
pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.extension(Roles::default());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parents(edges: &[(u32, u32)]) -> impl Fn(u32) -> Option<u32> + '_ {
        move |pid| edges.iter().find(|(child, _)| *child == pid).map(|(_, p)| *p)
    }

    #[test]
    fn a_chain_cut_before_its_end_is_not_the_users() {
        let roles = Roles::default();
        // Both walks fill the limit. Only the first reaches init, ruling out a hidden agent.
        let whole: Vec<(u32, u32)> = (2..=65).map(|p| (p, p - 1)).collect();
        let found = roles.identify(Some(65), 900, parents(&whole));
        assert_eq!(
            (found.chain.len(), found.class),
            (MAX_ANCESTRY, CallerClass::User)
        );
        let deep: Vec<(u32, u32)> = (2..=66).map(|p| (p, p - 1)).collect();
        let found = roles.identify(Some(66), 900, parents(&deep));
        assert_eq!(
            (found.chain.len(), found.class, found.session),
            (MAX_ANCESTRY, CallerClass::Agent, None)
        );
        let found = roles.identify(Some(5), 900, parents(&[(5, 4), (4, 5)]));
        assert_eq!((found.class, found.session), (CallerClass::Agent, None));
        let session: SessionId = slotmap::KeyData::from_ffi(1 << 32 | 2).into();
        roles.register_agent(40, session);
        let found = roles.identify(Some(66), 900, parents(&deep));
        assert_eq!((found.class, found.session), (CallerClass::Agent, Some(session)));
    }

    #[test]
    fn a_command_the_user_typed_calls_as_the_user() {
        // ned (10) launches a compilation shell (20) that runs `ned -c` (30), and a Git helper (40).
        let roles = Roles::default();
        roles.register_command(20);
        let tree = parents(&[(30, 20), (20, 10), (40, 10), (10, 2)]);
        assert_eq!(roles.identify(Some(30), 10, &tree).class, CallerClass::User);
        assert_eq!(roles.identify(Some(40), 10, &tree).class, CallerClass::Job);
        roles.forget(20);
        assert_eq!(
            roles.identify(Some(30), 10, &tree).class,
            CallerClass::Job,
            "forgotten at its exit"
        );
    }

    #[test]
    fn tokens_are_32_hex_digits_and_revocable() {
        let roles = Roles::default();
        let grant = Grant {
            class: CallerClass::Agent,
            session: None,
        };
        let token = roles.issue_token(grant).expect("a token");
        assert_eq!(token.len(), 32);
        assert!(token.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(roles.grant(&token), Some(grant));
        roles.revoke_token(&token);
        assert_eq!(roles.grant(&token), None);
    }

    #[test]
    fn a_randomness_failure_issues_no_token_and_grants_nothing() {
        let roles = Roles::default();
        let grant = Grant {
            class: CallerClass::Agent,
            session: None,
        };
        let err = roles
            .issue_token_from(grant, |_| Err(getrandom::Error::UNSUPPORTED))
            .expect_err("no token without randomness");
        assert!(err.to_string().contains("randomness"), "{err}");
        assert!(roles.0.read().tokens.is_empty(), "no grant was recorded");
    }

    #[test]
    fn active_callers_share_one_namespace_and_drop_their_identity() {
        let roles = Roles::default();
        let api = roles.register_caller(Some(SessionId::default()), None);
        let ide = roles.clone().register_caller(None, None);
        assert_ne!(api.id(), ide.id());
        let old = api.id();
        ide.bind(SessionId::default());
        assert_eq!(roles.caller(ide.id()), Some((Some(SessionId::default()), None)));
        assert_eq!(roles.caller(old), Some((Some(SessionId::default()), None)));
        drop(api);
        assert!(roles.caller(old).is_none());
        assert_ne!(roles.register_caller(None, None).id(), old);
    }
}
