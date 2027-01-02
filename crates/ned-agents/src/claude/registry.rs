// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Watch Claude Code's session registry. A rejected diff or interrupt can end a turn
//! without a `Stop` hook. Keep the last report while a live process's file is half written.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::select;
use ned_api::server::identity::Roles;
use ned_base::{CancelToken, Prio, SessionId, TermId};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{Cx, Editor};
use ned_platform::ipc;
use ned_platform::proc::ProcessInspector;
use ned_platform::watch::{Depth, FsBatch, WatchSpec, WatchSub};
use rustc_hash::{FxHashMap, FxHashSet};
use serde::Deserialize;
use tokio::sync::Notify;

use crate::detect;
use crate::hub::{self, StateReport};
use crate::session::{AgentState, StateSource, Surface, WaitFor};

const DEBOUNCE: Duration = Duration::from_millis(100);

const RECHECK: Duration = Duration::from_secs(5);

pub fn dir(config: &Path) -> PathBuf {
    config.join("sessions")
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    pub pid: u32,
    pub session_id: String,
    pub cwd: PathBuf,
    /// Process start in milliseconds since the Unix epoch, when recorded.
    pub started_at: Option<u64>,
    pub version: String,
    pub status: String,
    #[serde(default)]
    pub waiting_for: Option<String>,
}

/// The registry is undocumented. Accept only known formats.
pub fn supported(version: &str) -> bool {
    let mut parts = version.split(['.', '-']).map(str::parse::<u32>);
    match (parts.next(), parts.next(), parts.next()) {
        (Some(Ok(2)), Some(Ok(minor)), Some(Ok(patch))) => minor > 1 || (minor == 1 && patch >= 200),
        _ => false,
    }
}

pub fn parse(json: &str) -> Option<Entry> {
    serde_json::from_str::<Entry>(json)
        .ok()
        .filter(|e| supported(&e.version) && !e.session_id.is_empty())
}

pub fn state_of(entry: &Entry, previous: Option<&str>) -> Option<(AgentState, Option<String>)> {
    Some(match entry.status.as_str() {
        "busy" => (AgentState::Working, None),
        "waiting" => (AgentState::Blocked, entry.waiting_for.clone()),
        "idle" if matches!(previous, Some("busy" | "waiting")) => (AgentState::Done, None),
        "idle" => (AgentState::Idle, None),
        _ => return None,
    })
}

#[derive(Clone, Debug)]
struct Live {
    token: Option<u64>,
    entry: Entry,
    session: Option<SessionId>,
    terminal: Option<TermId>,
}

#[derive(Debug, Default)]
struct Scan {
    incomplete: bool,
    /// Keep a recorded start token while the file exists, even across a gap between processes.
    present: FxHashSet<u32>,
    live: Vec<Live>,
    unreadable: Vec<u32>,
}

#[expect(
    clippy::disallowed_methods,
    reason = "runs on the CPU pool's I/O class, never on the core"
)]
fn scan(dir: &Path, roles: Option<&Roles>, inspector: &dyn ProcessInspector) -> Scan {
    let listing = match std::fs::read_dir(dir) {
        Ok(listing) => listing,
        Err(err) => {
            return Scan {
                incomplete: err.kind() != std::io::ErrorKind::NotFound,
                ..Scan::default()
            };
        }
    };
    let ned = std::process::id();
    let mut scan = Scan::default();
    for item in listing {
        let Ok(item) = item else {
            scan.incomplete = true;
            continue;
        };
        let file = item.path();
        if file.extension().is_none_or(|x| x != "json") {
            continue;
        }
        let read = std::fs::read_to_string(&file).ok().and_then(|json| parse(&json));
        let Some(entry) = read else {
            let pid = file
                .file_stem()
                .and_then(|stem| stem.to_str())
                .and_then(|stem| stem.parse::<u32>().ok());
            if let Some(pid) = pid {
                scan.present.insert(pid);
                if ipc::process_alive(pid) {
                    scan.unreadable.push(pid);
                }
            }
            continue;
        };
        scan.present.insert(entry.pid);
        if !ipc::process_alive(entry.pid) {
            continue;
        }
        let found = roles.map(|r| r.identify(Some(entry.pid), ned, |p| inspector.parent(p)));
        let (session, terminal) = found.map_or((None, None), |f| (f.session, f.terminal));
        scan.live.push(Live {
            token: inspector.start_token(entry.pid),
            entry,
            session,
            terminal,
        });
    }
    scan
}

#[derive(Default)]
struct Watcher {
    /// The first observed process for a registry record. A reused PID cannot revive a stale record.
    starts: FxHashMap<u32, (String, u64)>,
    seen: FxHashMap<u32, Observed>,
    _sub: Option<WatchSub>,
}

struct Observed {
    session: SessionId,
    native_id: String,
    status: String,
    waiting_for: Option<String>,
}

fn apply(cx: &mut Cx<'_>, scan: Scan) -> bool {
    let watcher = cx.editor().ext.get_or_default::<Watcher>();
    if !scan.incomplete {
        watcher.starts.retain(|pid, _| scan.present.contains(pid));
    }
    let mut seen = std::mem::take(&mut watcher.seen);
    let mut pending = scan.incomplete;
    let mut now = FxHashMap::default();
    for pid in scan.unreadable {
        if let Some(kept) = seen.remove(&pid) {
            now.insert(pid, kept);
        }
    }
    for live in scan.live {
        if let Some(token) = live.token {
            let starts = &mut cx.editor().ext.get_or_default::<Watcher>().starts;
            let (native, start) = starts
                .entry(live.entry.pid)
                .or_insert_with(|| (live.entry.session_id.clone(), token));
            if *native != live.entry.session_id {
                native.clone_from(&live.entry.session_id);
                *start = token;
            } else if *start != token {
                if let Some(old) = seen.remove(&live.entry.pid) {
                    lost_entry(cx, old.session);
                }
                continue;
            }
        }
        // Rebinding the same terminal retires all of its old reports together.
        // Withdrawing just the registry first could publish a stale screen.
        let (previous, switching) = match seen.remove(&live.entry.pid) {
            Some(old) if old.native_id != live.entry.session_id => {
                if matches!(
                    hub::surface_of(cx.editor(), old.session),
                    Some(Surface::Terminal(_))
                ) {
                    (None, Some(old.session))
                } else {
                    lost_entry(cx, old.session);
                    (None, None)
                }
            }
            old => (old, None),
        };
        let placed = place(cx, &live, previous.as_ref().map(|old| old.session));
        if let Some(old) = switching
            && placed != Some(old)
        {
            lost_entry(cx, old);
        }
        let Some(id) = placed else {
            pending = true;
            if let Some(old) = previous {
                now.insert(live.entry.pid, old);
            }
            continue;
        };
        let entry = live.entry;
        let same_session = previous.as_ref().filter(|old| old.session == id);
        let last = same_session.map(|old| old.status.as_str());
        if (last != Some(entry.status.as_str())
            || same_session.is_some_and(|old| old.waiting_for != entry.waiting_for))
            && let Some((state, reason)) = state_of(&entry, last)
        {
            let report = StateReport {
                session: id,
                source: StateSource::Registry,
                state,
                reason: reason.map(|r| Arc::from(r.as_str())),
            };
            let wait = if entry.waiting_for.as_deref() == Some("permission prompt") {
                WaitFor::Permission
            } else {
                WaitFor::Input
            };
            if let Err(err) = hub::report_request(cx, report, wait, None) {
                tracing::debug!(target: "ned_agents", %err, "a registry report found no session");
            }
        }
        now.insert(
            entry.pid,
            Observed {
                session: id,
                native_id: entry.session_id,
                status: entry.status,
                waiting_for: entry.waiting_for,
            },
        );
    }
    if scan.incomplete {
        now.extend(seen);
    } else {
        for old in seen.into_values() {
            lost_entry(cx, old.session);
        }
    }
    let live = pending || !now.is_empty();
    if let Some(watcher) = cx.editor().ext.get_mut::<Watcher>() {
        watcher.seen = now;
    }
    live
}

/// A missing registry file cannot tell us when a terminal changed hands or an ACP connection ended.
fn lost_entry(cx: &mut Cx<'_>, id: SessionId) {
    if matches!(
        hub::surface_of(cx.editor(), id),
        Some(Surface::Terminal(_) | Surface::Acp(_))
    ) {
        hub::withdraw(cx, id, StateSource::Registry);
    }
    hub::end(cx, id);
}

/// Detection may still need to identify a process in a ned terminal. Wait for a later scan.
fn place(cx: &mut Cx<'_>, live: &Live, before: Option<SessionId>) -> Option<SessionId> {
    let entry = &live.entry;
    let ed = cx.editor();
    let terminal = live.terminal.and_then(|t| super::terminal_buffer(ed, t));
    let placed = live
        .session
        .filter(|&id| hub::live_kind(ed, id, "claude"))
        .or_else(|| {
            terminal
                .and_then(|b| hub::session_in(ed, b))
                .filter(|&id| hub::live_kind(ed, id, "claude"))
        });
    if let (Some(placed), Some(before)) = (placed, before)
        && placed != before
        && hub::surface_of(ed, before) == Some(Surface::External)
    {
        // Recorded outside ned before its terminal's session was found: the agent keeps one row.
        hub::end(cx, before);
    }
    let ed = cx.editor();
    let known = placed
        .or(before)
        .filter(|&id| hub::live_kind(ed, id, "claude"))
        .or_else(|| hub::find_native(ed, "claude", &entry.session_id));
    let id = match (known, live.terminal) {
        (Some(id), _) => {
            hub::link_native(cx, id, &entry.session_id);
            id
        }
        (None, Some(_)) => {
            if let Some(b) = terminal {
                detect::recheck(cx, b);
            }
            return None;
        }
        (None, None) => {
            let project = hub::project_of(cx.editor(), &entry.cwd);
            let id = hub::register_external(cx, "claude", &entry.session_id, project);
            hub::set_cwd(cx, id, &entry.cwd);
            id
        }
    };
    if let Some(start) = entry
        .started_at
        .and_then(|ms| std::time::UNIX_EPOCH.checked_add(Duration::from_millis(ms)))
    {
        hub::set_started_at(cx.editor(), id, start);
    }
    Some(id)
}

pub fn watch(cx: &mut Cx<'_>, dir: PathBuf) {
    if watching(cx.editor()) {
        return;
    }
    let sv = cx.services().clone();
    let wake = Arc::new(Notify::new());
    let sink_wake = Arc::clone(&wake);
    let sub = sv.watch.subscribe(
        WatchSpec {
            root: dir.clone(),
            depth: Depth::Dir,
            filter: None,
            debounce: DEBOUNCE,
            max_latency: DEBOUNCE * 5,
        },
        Arc::new(move |_: FsBatch| sink_wake.notify_one()),
    );
    let roles = ned_api::server::identity::roles(cx.editor());
    cx.editor().ext.insert(Watcher {
        starts: FxHashMap::default(),
        seen: FxHashMap::default(),
        _sub: Some(sub),
    });
    // Sessions already running at startup may never trigger a directory change.
    wake.notify_one();
    sv.rt.spawn(async move {
        let mut live = false;
        loop {
            if live {
                // A Claude killed outside ned can leave its file behind without a directory event.
                let changed = std::pin::pin!(wake.notified());
                select(changed, sv.clock.sleep(RECHECK)).await;
            } else {
                wake.notified().await;
            }
            let (dir, roles, inspector) = (dir.clone(), roles.clone(), Arc::clone(&sv.inspector));
            let scanned = sv
                .cpu
                .run(Prio::Io, CancelToken::detached(), move |_| {
                    scan(&dir, roles.as_ref(), &*inspector)
                })
                .await;
            let Ok(scan) = scanned else {
                return;
            };
            match sv.core.call("claude registry", move |cx| apply(cx, scan)).await {
                Ok(seen) => live = seen,
                Err(_) => return,
            }
        }
    });
}

pub fn watching(ed: &Editor) -> bool {
    ed.ext.get::<Watcher>().is_some()
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Captured from Claude Code 2.1.296.
    const CAPTURED: &str = r#"{"pid":2062036,"sessionId":"00000006-0000-4000-8000-000000000000","cwd":"/p/proj","startedAt":1791943727090,
 "procStart":"59839006","version":"2.1.296","peerProtocol":1,"peerFeatures":["notify_idle"],
 "kind":"interactive","entrypoint":"cli","messagingSocketPath":"/tmp/cc-socks-1000/2062036.sock","name":"proj-43",
 "nameSource":"derived","status":"waiting","waitingFor":"permission prompt","updatedAt":1791943737201}"#;

    fn one(token: u64, terminal: Option<TermId>) -> Scan {
        let entry = parse(CAPTURED).unwrap();
        Scan {
            present: std::iter::once(entry.pid).collect(),
            live: vec![Live {
                entry,
                token: Some(token),
                terminal,
                session: None,
            }],
            ..Scan::default()
        }
    }

    #[test]
    fn incomplete_scans_preserve_sessions_and_reused_pids_cannot_revive_them() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        h.update(|cx| {
            cx.editor().ext.insert(Watcher::default());
            let native = parse(CAPTURED).unwrap().session_id;
            assert!(apply(cx, one(1, None)));
            let id = hub::find_native(cx.editor(), "claude", &native).unwrap();
            assert!(apply(
                cx,
                Scan {
                    incomplete: true,
                    ..Scan::default()
                }
            ));
            assert_eq!(hub::find_native(cx.editor(), "claude", &native), Some(id));
            let mut gap = one(1, None);
            gap.live.clear();
            apply(cx, gap);
            assert!(hub::find_native(cx.editor(), "claude", &native).is_none());
            for _ in 0..2 {
                apply(cx, one(2, None));
                assert!(hub::find_native(cx.editor(), "claude", &native).is_none());
            }
        });
    }

    #[test]
    fn switching_conversations_does_not_publish_the_old_screen_between_registry_reports() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        h.update(|cx| {
            let b = cx.editor().buffers.by_name("scratch").expect("scratch");
            let id = hub::attach(cx, b, "claude".into());
            let idle = |native: &str| {
                let mut scan = one(1, None);
                let live = &mut scan.live[0];
                live.session = Some(id);
                live.entry.session_id = native.to_owned();
                live.entry.status = "idle".to_owned();
                live.entry.waiting_for = None;
                scan
            };
            apply(cx, idle("first"));
            hub::report(
                cx,
                StateReport {
                    session: id,
                    state: AgentState::Working,
                    source: StateSource::Screen,
                    reason: None,
                },
            )
            .expect("screen");
            apply(cx, idle("second"));
            let session = hub::session_ref(cx.editor(), id).expect("terminal");
            assert_eq!(session.native_id.as_deref(), Some("second"));
            assert_eq!(session.state, AgentState::Idle);
            assert_eq!(session.turn, 0);
        });
    }

    #[test]
    fn a_claude_under_an_acp_adapter_is_the_adapters_session_and_never_ends_it() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        h.update(|cx| {
            cx.editor().ext.insert(Watcher::default());
            let b = cx.editor().buffers.by_name("scratch").expect("scratch");
            let acp = hub::start_acp(cx, b, Arc::from("claude"), None, PathBuf::from("/p/proj"));
            // The registry finds the process by its ancestry, under the adapter's.
            let mut scan = one(1, None);
            scan.live[0].session = Some(acp);
            apply(cx, scan);
            assert_eq!(hub::each(cx.editor()).count(), 1, "one row for one agent");
            // The adapter may stop its Claude and start another: the session goes on.
            apply(cx, Scan::default());
            assert_eq!(hub::surface_of(cx.editor(), acp), Some(Surface::Acp(b)));
        });
    }
}
