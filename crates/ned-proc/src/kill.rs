// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Kill escalation must outlive the leader. Shell commands can survive it in separate process
//! groups, so rescan the session before declaring the job gone.

use std::sync::Arc;
use std::time::Duration;

use ned_platform::proc::{Group, Pid};
use ned_platform::pty::PtyIo;
use smallvec::{SmallVec, smallvec};
use tokio::sync::watch;
use tokio::time::Instant;

pub use ned_platform::proc::GroupSignal;

use crate::remote::RemoteGroup;

/// The kernel reports the leader's exit, not when its groups empty.
const GROUP_POLL: Duration = Duration::from_millis(20);

/// Signals with the time to wait after each before the next.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct KillPolicy {
    pub steps: SmallVec<[(GroupSignal, Duration); 3]>,
}

impl KillPolicy {
    pub fn terminal() -> Self {
        let step = Duration::from_millis(250);
        Self {
            steps: smallvec![
                (GroupSignal::HangUp, step),
                (GroupSignal::Terminate, step),
                (GroupSignal::Kill, step)
            ],
        }
    }

    pub fn compile() -> Self {
        Self {
            steps: smallvec![
                (GroupSignal::Interrupt, Duration::from_secs(1)),
                (GroupSignal::Kill, Duration::from_secs(1))
            ],
        }
    }

    pub fn immediate() -> Self {
        Self {
            steps: smallvec![(GroupSignal::Kill, Duration::from_secs(1))],
        }
    }

    pub fn git_write() -> Self {
        Self {
            steps: smallvec![
                (GroupSignal::Interrupt, Duration::from_secs(2)),
                (GroupSignal::Terminate, Duration::from_secs(5)),
                (GroupSignal::Kill, Duration::from_secs(1)),
            ],
        }
    }

    pub fn server(grace: Duration) -> Self {
        Self {
            steps: smallvec![
                (GroupSignal::Terminate, grace),
                (GroupSignal::Kill, Duration::from_secs(1))
            ],
        }
    }

    pub fn first_signal(&self) -> Option<GroupSignal> {
        self.steps.first().map(|(signal, _)| *signal)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Target {
    group: Group,
    /// On Unix the session leader's group ID doubles as the session ID.
    leads_session: bool,
    terminal: Option<PtyIo>,
    /// A remote compilation also has a group on the host.
    pub(crate) host: Option<Arc<RemoteGroup>>,
}

impl Target {
    pub(crate) fn new(
        group: Group,
        leads_session: bool,
        terminal: Option<PtyIo>,
        host: Option<Arc<RemoteGroup>>,
    ) -> Target {
        Target {
            group,
            leads_session,
            terminal,
            host,
        }
    }

    pub(crate) fn signal(&self, signal: GroupSignal) {
        let _ = self.group.signal(signal);
        if let Some(group) = self.foreground_group() {
            let _ = group.signal(signal);
        }
    }

    fn foreground_group(&self) -> Option<Group> {
        self.terminal
            .as_ref()
            .and_then(PtyIo::foreground_group)
            .filter(|group| *group != self.group)
    }

    async fn session_groups(&self) -> Vec<Group> {
        if !self.leads_session {
            return Vec::new();
        }
        let sid = self.group.id();
        // Finding a session's groups can require scanning every process in /proc.
        tokio::task::spawn_blocking(move || groups_in_session(sid))
            .await
            .unwrap_or_else(|_| groups_in_session(sid))
    }
}

fn groups_in_session(sid: Pid) -> Vec<Group> {
    ned_platform::proc::session_groups(sid)
        .into_iter()
        .filter_map(|group| Group::led_by(group).ok())
        .collect()
}

struct Groups(SmallVec<[Group; 4]>);

impl Groups {
    fn of(target: &Target) -> Groups {
        Groups(smallvec![target.group.clone()])
    }

    /// Adds `found`; returns the groups that were new.
    fn add(&mut self, found: impl IntoIterator<Item = Group>) -> SmallVec<[Group; 4]> {
        let mut new = SmallVec::new();
        for group in found {
            if !self.0.contains(&group) {
                self.0.push(group.clone());
                new.push(group);
            }
        }
        new
    }

    fn signal(&self, signal: GroupSignal) {
        for group in &self.0 {
            let _ = group.signal(signal);
        }
    }

    fn emptied(&mut self) -> bool {
        self.0.retain(|group| group.exists());
        self.0.is_empty()
    }
}

/// A local session whose workers must stop even when the leader exits on its own.
/// Keep this guard on the services runtime. Cancellation can require a synchronous process scan.
pub struct SessionGuard {
    target: Target,
    groups: Groups,
    finished: bool,
}

impl SessionGuard {
    pub fn new(leader: Group) -> Self {
        let target = Target::new(leader, true, None, None);
        let groups = Groups::of(&target);
        Self {
            target,
            groups,
            finished: false,
        }
    }

    /// Run the job's policy after the leader has been reaped.
    pub async fn end(mut self, policy: &KillPolicy) {
        let (_, exited) = watch::channel(true);
        self.finished = escalate_local(&self.target, &mut self.groups, policy, exited).await;
    }
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        // The runtime can stop before the first scan returns. No task can be scheduled here.
        self.groups.signal(GroupSignal::Kill);
        for group in self.groups.add(groups_in_session(self.target.group.id())) {
            let _ = group.signal(GroupSignal::Kill);
        }
    }
}

/// Skip the redundant wait when two signals have the same effect on this platform.
fn ladder(
    steps: &[(GroupSignal, Duration)],
    same_act: impl Fn(GroupSignal, GroupSignal) -> bool,
) -> SmallVec<[(GroupSignal, Duration); 3]> {
    steps
        .iter()
        .enumerate()
        .filter(|(at, (signal, _))| {
            steps
                .get(at + 1)
                .is_none_or(|(then, _)| !same_act(*signal, *then))
        })
        .map(|(_, step)| *step)
        .collect()
}

/// The local leader's exit says nothing about the host group.
pub(crate) async fn escalate(target: Target, policy: KillPolicy, exited: watch::Receiver<bool>) -> bool {
    let mut groups = Groups::of(&target);
    let local = escalate_local(&target, &mut groups, &policy, exited);
    match &target.host {
        Some(host) => {
            let (remote, local) = tokio::join!(host.escalate(&policy), local);
            remote && local
        }
        None => local.await,
    }
}

async fn escalate_local(
    target: &Target,
    groups: &mut Groups,
    policy: &KillPolicy,
    mut exited: watch::Receiver<bool>,
) -> bool {
    for (signal, wait) in ladder(&policy.steps, GroupSignal::same_act) {
        groups.add(target.foreground_group());
        if leader_exited(&exited) && groups.emptied() && groups.add(target.session_groups().await).is_empty()
        {
            return true;
        }
        groups.signal(signal);
        for group in groups.add(target.session_groups().await) {
            let _ = group.signal(signal);
        }
        if gone_within(target, groups, signal, &mut exited, wait).await {
            return true;
        }
    }
    false
}

fn leader_exited(exited: &watch::Receiver<bool>) -> bool {
    *exited.borrow() || exited.has_changed().is_err()
}

async fn gone_within(
    target: &Target,
    groups: &mut Groups,
    signal: GroupSignal,
    exited: &mut watch::Receiver<bool>,
    limit: Duration,
) -> bool {
    let deadline = Instant::now() + limit;
    // An early supervisor drop signals `Kill` but we still need to check for survivors.
    // Drop the watch borrow before polling groups so it doesn't hold the lock.
    let leader = exited.wait_for(|exited| *exited);
    if tokio::time::timeout_at(deadline, async { leader.await.map(drop) })
        .await
        .is_err()
    {
        return false;
    }
    loop {
        if groups.emptied() {
            let appeared = groups.add(target.session_groups().await);
            if appeared.is_empty() {
                return true;
            }
            for group in appeared {
                let _ = group.signal(signal);
            }
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        tokio::time::sleep_until((now + GROUP_POLL).min(deadline)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_ladder_skips_the_wait_between_signals_the_platform_carries_out_as_one() {
        // Windows: Terminate and Kill are both `TerminateJobObject`.
        let windows = |signal, then| {
            matches!(
                (signal, then),
                (GroupSignal::Terminate, GroupSignal::Kill) | (GroupSignal::Kill, GroupSignal::Terminate)
            )
        };
        let unix = |_, _| false;
        for policy in [
            KillPolicy::terminal(),
            KillPolicy::git_write(),
            KillPolicy::compile(),
        ] {
            assert_eq!(ladder(&policy.steps, unix), policy.steps, "{policy:?}");
        }
        let step = Duration::from_millis(250);
        assert_eq!(
            ladder(&KillPolicy::terminal().steps, windows).as_slice(),
            [(GroupSignal::HangUp, step), (GroupSignal::Kill, step)]
        );
        assert_eq!(
            ladder(&KillPolicy::git_write().steps, windows).as_slice(),
            [
                (GroupSignal::Interrupt, Duration::from_secs(2)),
                (GroupSignal::Kill, Duration::from_secs(1))
            ]
        );
        assert_eq!(
            ladder(&KillPolicy::compile().steps, windows),
            KillPolicy::compile().steps
        );
    }
}
