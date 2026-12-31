// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Publish visible evidence immediately. Weak idle matches must survive redraws to end a turn.
//! The start-up grace and the held turn end follow herdr's `src/pane/agent_detection.rs`, written anew from
//! its behaviour (Apache-2.0, `docs/legal/THIRD_PARTY.d/agent-detection.md`).

use std::sync::Arc;
use std::time::{Duration, Instant};

use ned_core::registry::{RegisterError, Registrar};

use super::manifest::Detection;
use crate::session::AgentState;

pub const STARTUP_GRACE: Duration = Duration::from_secs(3);

pub const PENDING_IDLE_RECHECK: Duration = Duration::from_millis(100);

pub const PENDING_IDLE_CONFIRMATIONS: u8 = 3;

/// After this long from the first sighting, the next agreeing recheck suffices to publish the turn end.
pub const PENDING_IDLE_CAP: Duration = Duration::from_millis(700);

pub const UNKNOWN_SCREEN_HOLD: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Published {
    pub state: AgentState,
    pub visible_idle: bool,
    pub visible_blocker: bool,
    pub visible_working: bool,
}

impl From<&Detection> for Published {
    fn from(d: &Detection) -> Published {
        Published {
            state: d.state,
            visible_idle: d.visible_idle,
            visible_blocker: d.visible_blocker,
            visible_working: d.visible_working,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Publish(Published),
    /// Schedule a scan for this time unless another event triggers one sooner.
    Recheck(Instant),
    Keep,
}

#[derive(Clone, Debug, Default)]
pub struct Hysteresis {
    published: Option<Published>,
    rule: Option<Arc<str>>,
    wait_for: Option<crate::session::WaitFor>,
    grace_until: Option<Instant>,
    /// When a held turn end was first seen, and the rechecks that agreed since.
    pending_idle: Option<(Instant, u8)>,
}

impl Hysteresis {
    pub fn identified(now: Instant) -> Hysteresis {
        Hysteresis {
            published: None,
            rule: None,
            wait_for: None,
            grace_until: Some(now + STARTUP_GRACE),
            pending_idle: None,
        }
    }

    pub fn published(&self) -> Option<Published> {
        self.published
    }

    pub fn pending(&self, now: Instant) -> bool {
        self.grace_until.is_some_and(|end| now < end) || self.pending_idle.is_some()
    }

    pub fn decide(&mut self, detection: &Detection, now: Instant) -> Decision {
        if let Some(end) = self.grace_until {
            if now < end
                && !(detection.visible_idle
                    || detection.visible_working
                    || detection.visible_blocker
                    || matches!(detection.state, AgentState::Done | AgentState::Error))
            {
                return Decision::Recheck(end);
            }
            self.grace_until = None;
        }
        // An unfamiliar prompt may mean the agent changed versions. Allow time for a redraw
        // before treating it as idle.
        let unknown = detection.state == AgentState::Unknown && self.published.is_some();
        let previous = self.published.unwrap_or_default();
        let running = matches!(previous.state, AgentState::Working | AgentState::Blocked);
        if detection.skip || unknown && !running {
            self.pending_idle = None;
            return Decision::Keep;
        }
        let mut next = Published::from(detection);
        if unknown {
            next.state = AgentState::Idle;
        }
        if let Some(recheck) = self.hold(previous, next, unknown, now) {
            return Decision::Recheck(recheck);
        }
        if self.published == Some(next)
            && self.rule == detection.reason
            && self.wait_for == detection.wait_for
        {
            return Decision::Keep;
        }
        self.wait_for = detection.wait_for;
        self.rule.clone_from(&detection.reason);
        self.published = Some(next);
        Decision::Publish(next)
    }

    /// Only elapsed time can confirm an unknown screen.
    fn hold(&mut self, previous: Published, next: Published, unknown: bool, now: Instant) -> Option<Instant> {
        let plain_turn_end = matches!(previous.state, AgentState::Working | AgentState::Blocked)
            && next.state == AgentState::Idle
            && !next.visible_idle
            && !next.visible_blocker;
        if !plain_turn_end {
            self.pending_idle = None;
            return None;
        }
        let (since, agreed) = match self.pending_idle {
            None if unknown => {
                self.pending_idle = Some((now, 0));
                return Some(now + UNKNOWN_SCREEN_HOLD);
            }
            None => {
                self.pending_idle = Some((now, 0));
                return Some(now + PENDING_IDLE_RECHECK);
            }
            Some(pending) => pending,
        };
        if unknown {
            let end = since + UNKNOWN_SCREEN_HOLD;
            if now < end {
                return Some(end);
            }
            self.pending_idle = None;
            return None;
        }
        let agreed = agreed.saturating_add(1);
        if now.duration_since(since) >= PENDING_IDLE_CAP || agreed >= PENDING_IDLE_CONFIRMATIONS {
            self.pending_idle = None;
            return None;
        }
        self.pending_idle = Some((since, agreed));
        Some(now + PENDING_IDLE_RECHECK)
    }
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seen(state: AgentState, evidence: bool) -> Detection {
        Detection {
            state,
            visible_idle: evidence && state == AgentState::Idle,
            visible_blocker: evidence && state == AgentState::Blocked,
            visible_working: evidence && state == AgentState::Working,
            wait_for: None,
            skip: false,
            reason: Some(Arc::from("rule")),
        }
    }

    fn settled(now: Instant) -> Hysteresis {
        let mut h = Hysteresis::identified(now - STARTUP_GRACE);
        assert!(matches!(
            h.decide(&seen(AgentState::Working, true), now),
            Decision::Publish(_)
        ));
        h
    }

    #[test]
    fn work_seen_again_drops_the_held_turn_end() {
        let t0 = Instant::now();
        let mut h = settled(t0);
        let idle = seen(AgentState::Idle, false);
        assert!(matches!(h.decide(&idle, t0), Decision::Recheck(_)));
        assert_eq!(
            h.decide(&seen(AgentState::Working, true), t0 + PENDING_IDLE_RECHECK),
            Decision::Keep
        );
        assert!(!h.pending(t0 + PENDING_IDLE_RECHECK));
    }

    #[test]
    fn a_screen_no_rule_knows_ends_a_turn_only_when_it_stays() {
        let t0 = Instant::now();
        let strange = seen(AgentState::Unknown, false);
        for before in [AgentState::Working, AgentState::Blocked] {
            let mut h = settled(t0);
            h.decide(&seen(before, true), t0);
            assert!(
                matches!(h.decide(&strange, t0), Decision::Recheck(_)),
                "{before:?}"
            );
            assert_eq!(h.decide(&seen(before, true), t0), Decision::Keep, "{before:?}");
            assert!(
                matches!(h.decide(&strange, t0), Decision::Recheck(_)),
                "{before:?}"
            );
            let end = t0 + UNKNOWN_SCREEN_HOLD;
            for tenth in 1..30 {
                assert_eq!(
                    h.decide(&strange, t0 + PENDING_IDLE_RECHECK * tenth),
                    Decision::Recheck(end),
                    "{before:?} {tenth}"
                );
            }
            assert!(
                matches!(
                    h.decide(&strange, end),
                    Decision::Publish(p) if p.state == AgentState::Idle && !p.visible_idle
                ),
                "{before:?}"
            );
            assert_eq!(h.decide(&strange, end), Decision::Keep);
        }
    }
}
