// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Hooks can miss dialogs. A visible blocker overrides a non-blocked report if the screen
//! reading is at least as recent. Process exit always wins.
//! External sessions have no window to visit, so successful turns go straight to `idle`.

use std::cmp::Ordering;
use std::sync::Arc;
use std::time::Instant;

use ned_core::registry::{RegisterError, Registrar};

use crate::session::{AgentSession, AgentState, StateSource, Surface, WaitFor};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct View {
    pub state: AgentState,
    pub wait_for: Option<WaitFor>,
    pub reason: Option<Arc<str>>,
    /// Native identity of a permission or input request, when known.
    pub request_id: Option<Arc<str>>,
    pub at: Instant,
    /// A blocker shows on the screen (screen views only).
    pub visible_blocker: bool,
}

const PRECEDENCE: [StateSource; 5] = [
    StateSource::Process,
    StateSource::Acp,
    StateSource::Registry,
    StateSource::Hooks,
    StateSource::Screen,
];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Views([Option<View>; 5]);

impl Views {
    fn slot(source: StateSource) -> usize {
        match source {
            StateSource::Screen => 0,
            StateSource::Hooks => 1,
            StateSource::Registry => 2,
            StateSource::Acp => 3,
            StateSource::Process => 4,
        }
    }

    pub fn set(&mut self, source: StateSource, view: View) {
        // The registry records activity, but has no field for a failed turn. A new
        // busy transition retires the previous turn's failure.
        if source == StateSource::Registry
            && view.state == AgentState::Working
            && self
                .get(StateSource::Hooks)
                .is_some_and(|hook| hook.state == AgentState::Error && hook.at <= view.at)
        {
            self.clear(StateSource::Hooks);
        }
        self.0[Views::slot(source)] = Some(view);
    }

    pub fn get(&self, source: StateSource) -> Option<&View> {
        self.0[Views::slot(source)].as_ref()
    }

    pub fn clear(&mut self, source: StateSource) {
        self.0[Views::slot(source)] = None;
    }

    /// A conflicting hook may be stale. Recheck the screen before dismissing the blocker.
    pub fn disputes_blocker(&self, source: StateSource, state: AgentState) -> bool {
        source != StateSource::Screen
            && state != AgentState::Blocked
            && self
                .get(StateSource::Screen)
                .is_some_and(|screen| screen.visible_blocker && screen.state == AgentState::Blocked)
    }

    pub fn blocker_gone(&mut self) -> bool {
        match &mut self.0[Views::slot(StateSource::Screen)] {
            Some(screen) if screen.visible_blocker => {
                screen.visible_blocker = false;
                true
            }
            _ => false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Verdict {
    /// The deciding source's state, before [`shown`] accounts for the previous state.
    pub state: AgentState,
    pub wait_for: Option<WaitFor>,
    pub source: StateSource,
    pub reason: Option<Arc<str>>,
    pub request_id: Option<Arc<str>>,
}

pub fn decide(views: &Views) -> Option<Verdict> {
    let (source, view) = PRECEDENCE
        .iter()
        .find_map(|&source| views.get(source).map(|view| (source, view)))?;
    let (source, view) = match (source, views.get(StateSource::Hooks)) {
        (StateSource::Registry, Some(hook))
            if hook.state == AgentState::Error
                && (matches!(view.state, AgentState::Idle | AgentState::Done) || hook.at >= view.at) =>
        {
            (StateSource::Hooks, hook)
        }
        _ => (source, view),
    };
    let (source, view) = if !matches!(source, StateSource::Screen | StateSource::Process)
        && let Some(screen) = views.get(StateSource::Screen)
        && screen.visible_blocker
        && screen.state == AgentState::Blocked
        && view.state != AgentState::Blocked
        && screen.at >= view.at
    {
        (StateSource::Screen, screen)
    } else {
        (source, view)
    };
    Some(Verdict {
        state: view.state,
        wait_for: view.wait_for,
        source,
        reason: view.reason.clone(),
        request_id: view.request_id.clone(),
    })
}

/// A ready prompt ends an active turn. Its result survives further ready screens and visits.
pub fn shown(previous: AgentState, verdict: AgentState) -> AgentState {
    use AgentState::*;
    match (previous, verdict) {
        (state, Unknown) => state,
        (Error, Idle) => Error,
        (Working | Blocked | Done, Idle) => Done,
        (_, state) => state,
    }
}

/// Updates the result and its generation together. Returns whether a subscriber can observe a change.
pub(crate) fn update(session: &mut AgentSession, verdict: Verdict, now: Instant, looking: bool) -> bool {
    use AgentState::*;
    let previous = session.state;
    let acp = matches!(session.surface, Surface::Acp(_));
    if (verdict.state == Unknown && previous != Unknown)
        || (!acp && verdict.state == Idle && previous == Error)
    {
        return false;
    }
    // ACP has explicit turn boundaries. Returning to idle after login completes no prompt.
    let state = if acp {
        verdict.state
    } else {
        shown(previous, verdict.state)
    };
    let state = if state == Done && session.surface == Surface::External {
        Idle
    } else {
        state
    };
    let reason_changed = session.reason != verdict.reason || session.wait_for != verdict.wait_for;
    let different_request = match (&session.request_id, &verdict.request_id) {
        (Some(old), Some(new)) => old != new,
        (Some(_), None) => false,
        _ => reason_changed && session.source == Some(verdict.source),
    };
    let new_request = state == Blocked && (state != previous || different_request);
    // The registry and a follow-up notification may only confirm the same permission prompt.
    let keep_detail = state == Blocked
        && !new_request
        && session.wait_for == Some(WaitFor::Permission)
        && verdict.wait_for == session.wait_for
        && session.reason.is_some()
        && matches!(
            verdict.reason.as_deref().map(str::trim),
            None | Some("" | "waiting" | "permission prompt")
        );
    if state != Blocked || (new_request && verdict.request_id.is_none()) {
        session.request_id = None;
    } else if let Some(key) = verdict.request_id {
        session.request_id = Some(key);
    }
    if previous == state
        && (!reason_changed || keep_detail)
        && !new_request
        && session.source == Some(verdict.source)
    {
        return false;
    }
    let new_turn = matches!(state, Working | Blocked) && !matches!(previous, Working | Blocked);
    if !acp && (new_turn || (session.turn == 0 && matches!(state, Done | Error))) {
        session.turn += 1;
    }
    if new_request {
        session.request += 1;
    }
    if state != previous || new_request {
        session.since = now;
        session.seen = state.wants_attention() && looking;
    }
    session.state = state;
    session.wait_for = verdict.wait_for;
    if !keep_detail {
        session.reason = verdict.reason;
    }
    session.source = Some(verdict.source);
    true
}

pub fn attention_order(a: &AgentSession, b: &AgentSession) -> Ordering {
    let outside = |s: &AgentSession| s.surface == Surface::External;
    outside(a)
        .cmp(&outside(b))
        .then_with(|| b.state.attention().cmp(&a.state.attention()))
        .then_with(|| b.since.cmp(&a.since))
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn view(state: AgentState, at: Instant, visible_blocker: bool) -> View {
        View {
            state,
            wait_for: (state == AgentState::Blocked).then_some(WaitFor::Input),
            reason: Some(Arc::from(state.name())),
            request_id: None,
            at,
            visible_blocker,
        }
    }

    #[test]
    fn a_newer_visible_screen_blocker_wins_over_a_higher_source() {
        let t0 = Instant::now();
        let later = t0 + Duration::from_millis(5);
        let mut views = Views::default();
        views.set(StateSource::Hooks, view(AgentState::Working, t0, false));
        views.set(StateSource::Screen, view(AgentState::Blocked, later, true));
        let verdict = decide(&views).unwrap();
        assert_eq!(
            (verdict.state, verdict.source),
            (AgentState::Blocked, StateSource::Screen)
        );
        views.set(
            StateSource::Hooks,
            view(AgentState::Idle, later + Duration::from_millis(1), false),
        );
        assert_eq!(
            decide(&views).map(|v| v.state),
            Some(AgentState::Idle),
            "an older blocker loses"
        );
        views.set(
            StateSource::Screen,
            view(AgentState::Blocked, later + Duration::from_secs(1), false),
        );
        assert_eq!(
            decide(&views).map(|v| v.state),
            Some(AgentState::Idle),
            "a blocker without visible evidence never overrides"
        );
    }
}
