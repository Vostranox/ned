// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::fmt;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use ned_base::{Clock, Role, spawn_named};
use parking_lot::Mutex;
use tokio::sync::mpsc;

use super::engine::{self, Command, LiveState, WatchStats};
use super::sub::{FsBatch, FsSink, SubFlags, WatchSpec, WatchSub};

#[derive(Clone, Default)]
pub struct WatchHub(Arc<HubShared>);

#[derive(Default)]
pub(super) struct HubShared {
    next_id: AtomicU64,
    mode: Mode,
}

/// Keeps native watches out of a tree while a filesystem operation needs its handles closed.
#[must_use]
pub struct WatchPause {
    hub: WatchHub,
    id: u64,
}

impl Drop for WatchPause {
    fn drop(&mut self) {
        self.hub.0.send(Command::Resume(self.id));
    }
}

type InertSubscription = (u64, WatchSpec, FsSink, Arc<SubFlags>);

enum Mode {
    Inert(Mutex<Vec<InertSubscription>>),
    Live {
        commands: mpsc::UnboundedSender<Command>,
        live: Arc<LiveState>,
    },
}

impl Default for Mode {
    fn default() -> Self {
        Mode::Inert(Mutex::new(Vec::new()))
    }
}

impl HubShared {
    pub(super) fn send(&self, command: Command) {
        if let Mode::Live { commands, live } = &self.mode {
            live.commands.fetch_add(1, Ordering::SeqCst);
            if commands.send(command).is_err() {
                live.commands.fetch_sub(1, Ordering::SeqCst);
            }
        }
    }

    pub(super) fn unsubscribe(&self, id: u64) {
        match &self.mode {
            Mode::Inert(subs) => subs.lock().retain(|(sub, _, _, _)| *sub != id),
            Mode::Live { live, .. } => {
                live.subscriptions.fetch_sub(1, Ordering::SeqCst);
                self.send(Command::Unsubscribe(id));
            }
        }
    }

    pub(super) fn visibility_changed(&self, id: u64) {
        self.send(Command::Visibility(id));
    }
}

impl fmt::Debug for WatchHub {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WatchHub")
            .field("live", &matches!(self.0.mode, Mode::Live { .. }))
            .field("subscriptions", &self.subscriptions())
            .finish_non_exhaustive()
    }
}

impl WatchHub {
    pub fn inert() -> Self {
        Self::default()
    }

    /// Subscriptions hold weak references, so dropping the last hub handle stops the thread.
    /// Linux polls if it cannot open an inotify instance.
    pub fn start(clock: Arc<dyn Clock>) -> io::Result<WatchHub> {
        let (commands, receiver) = mpsc::unbounded_channel();
        let live = Arc::new(LiveState::new(Arc::clone(&clock)));
        let state = Arc::clone(&live);
        spawn_hub(clock, receiver, state)?;
        Ok(WatchHub(Arc::new(HubShared {
            next_id: AtomicU64::new(0),
            mode: Mode::Live { commands, live },
        })))
    }

    /// Subscribing does not wait for the hub thread to walk the tree.
    /// Dropping the handle unsubscribes. The first rescan covers changes before watch setup.
    /// Missing roots wait until they appear, except for shallow subscriptions on recursive backends.
    pub fn subscribe(&self, s: WatchSpec, sink: FsSink) -> WatchSub {
        let id = self.0.next_id.fetch_add(1, Ordering::SeqCst);
        let flags = Arc::new(SubFlags::default());
        match &self.0.mode {
            Mode::Inert(subs) => subs.lock().push((id, s, sink, Arc::clone(&flags))),
            Mode::Live { live, .. } => {
                live.subscriptions.fetch_add(1, Ordering::SeqCst);
                self.0.send(Command::Subscribe {
                    id,
                    spec: s,
                    sink,
                    flags: Arc::clone(&flags),
                });
            }
        }
        WatchSub {
            hub: Arc::downgrade(&self.0),
            id,
            flags,
        }
    }

    /// Subscriptions stay live while the guard holds off native watches. On Windows the wait
    /// for a cancelled read to release its volume handle is bounded.
    pub async fn pause_tree(&self, path: &Path) -> WatchPause {
        let id = self.0.next_id.fetch_add(1, Ordering::SeqCst);
        let guard = WatchPause {
            hub: self.clone(),
            id,
        };
        let (send, recv) = tokio::sync::oneshot::channel();
        self.0.send(Command::Pause(id, path.to_owned(), send));
        let _ = recv.await;
        guard
    }

    /// With `rescan` set, simulate lost writes even for subscriptions with no matching changes.
    /// The inert hub runs the sinks on the calling thread at once. The real hub debounces each
    /// subscription's changes.
    pub fn inject(&self, b: FsBatch) {
        let subs = match &self.0.mode {
            Mode::Inert(subs) => subs,
            Mode::Live { .. } => return self.0.send(Command::Inject(b)),
        };
        let targets: Vec<_> = subs
            .lock()
            .iter()
            .filter_map(|(_, spec, sink, flags)| {
                let changes: Vec<_> = b.changes.iter().flat_map(|c| spec.changes_seen(c)).collect();
                (b.rescan || !changes.is_empty()).then(|| {
                    let batch = FsBatch {
                        changes,
                        rescan: b.rescan,
                    };
                    (Arc::clone(sink), batch, Arc::clone(flags))
                })
            })
            .collect();
        // Sinks run without the lock, so they may subscribe or unsubscribe.
        for (sink, batch, flags) in targets {
            if !flags.dropped.load(Ordering::SeqCst) {
                if batch.rescan {
                    flags.missed_writes.store(true, Ordering::Relaxed);
                }
                sink(batch);
            }
        }
    }

    /// Call before `is_idle` to include buffered OS events and changes only a poll can see.
    pub fn flush(&self) {
        self.0.send(Command::Flush);
    }

    pub fn subscriptions(&self) -> usize {
        match &self.0.mode {
            Mode::Inert(subs) => subs.lock().len(),
            Mode::Live { live, .. } => live.subscriptions.load(Ordering::SeqCst),
        }
    }

    pub fn set_max_watches(&self, max: usize) {
        self.0.send(Command::Budget(max));
    }

    /// The current subscription count and the watch, poll and overflow counts from the last turn.
    pub fn stats(&self) -> WatchStats {
        match &self.0.mode {
            Mode::Inert(subs) => WatchStats {
                subscriptions: subs.lock().len(),
                ..WatchStats::default()
            },
            Mode::Live { live, .. } => live.stats(),
        }
    }

    /// Debouncing batches count as idle so the harness can advance its manual clock.
    pub fn is_idle(&self) -> bool {
        match &self.0.mode {
            Mode::Inert(_) => true,
            Mode::Live { live, .. } => live.is_idle(),
        }
    }
}

#[cfg(target_os = "linux")]
fn spawn_hub(
    clock: Arc<dyn Clock>,
    receiver: mpsc::UnboundedReceiver<Command>,
    live: Arc<LiveState>,
) -> io::Result<()> {
    spawn_named("ned-watch-hub".to_owned(), Role::Watch, move || {
        run_linux(super::linux::Inotify::new(), clock, receiver, live);
    })?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn run_linux(
    instance: io::Result<super::linux::Inotify>,
    clock: Arc<dyn Clock>,
    receiver: mpsc::UnboundedReceiver<Command>,
    live: Arc<LiveState>,
) {
    use super::unwatched::Unwatched;

    let inotify = match instance {
        Ok(instance) => Arc::new(instance),
        // Reuse the permanent polling fallback for a failed event reader.
        Err(err) => return engine::run(Unwatched, || Err::<Unwatched, _>(err), clock, receiver, live),
    };
    let events = Arc::clone(&inotify);
    engine::run(
        inotify,
        move || super::linux::Events::new(events),
        clock,
        receiver,
        live,
    );
}

#[cfg(target_os = "macos")]
fn spawn_hub(
    clock: Arc<dyn Clock>,
    receiver: mpsc::UnboundedReceiver<Command>,
    live: Arc<LiveState>,
) -> io::Result<()> {
    let (watcher, events) = super::macos::FsEvents::new();
    spawn_named("ned-watch-hub".to_owned(), Role::Watch, move || {
        engine::run(watcher, move || Ok(events), clock, receiver, live);
    })?;
    Ok(())
}

#[cfg(windows)]
fn spawn_hub(
    clock: Arc<dyn Clock>,
    receiver: mpsc::UnboundedReceiver<Command>,
    live: Arc<LiveState>,
) -> io::Result<()> {
    let (watcher, events) = super::windows::Rdcw::new()?;
    spawn_named("ned-watch-hub".to_owned(), Role::Watch, move || {
        engine::run(watcher, move || Ok(events), clock, receiver, live);
    })?;
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn spawn_hub(
    clock: Arc<dyn Clock>,
    receiver: mpsc::UnboundedReceiver<Command>,
    live: Arc<LiveState>,
) -> io::Result<()> {
    use super::unwatched::Unwatched;
    spawn_named("ned-watch-hub".to_owned(), Role::Watch, move || {
        engine::run(Unwatched, || Ok(Unwatched), clock, receiver, live);
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::Duration;

    use super::*;
    use crate::watch::sub::Depth;

    fn spec(root: &str, depth: Depth) -> WatchSpec {
        WatchSpec {
            root: PathBuf::from(root),
            depth,
            filter: None,
            debounce: Duration::from_millis(50),
            max_latency: Duration::from_millis(500),
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_exhausted_inotify_limit_still_starts_polling() {
        let clock: Arc<dyn Clock> = Arc::new(ned_base::ManualClock::new());
        let live = Arc::new(LiveState::new(Arc::clone(&clock)));
        let (tx, rx) = mpsc::unbounded_channel();
        live.commands.store(1, Ordering::SeqCst);
        tx.send(Command::Subscribe {
            id: 1,
            spec: spec(env!("CARGO_MANIFEST_DIR"), Depth::Dir),
            sink: Arc::new(|_| {}),
            flags: Arc::default(),
        })
        .unwrap();
        drop(tx);
        let refused = io::Error::from_raw_os_error(libc::EMFILE);
        run_linux(Err(refused), clock, rx, Arc::clone(&live));
        assert_eq!(live.stats().polled, 1);
    }

    #[test]
    fn an_earlier_sink_can_withdraw_a_later_one() {
        let hub = WatchHub::inert();
        let next = Arc::new(Mutex::new(None));
        let other = Arc::clone(&next);
        let _first = hub.subscribe(
            spec("/p", Depth::Dir),
            Arc::new(move |_| {
                other.lock().take();
            }),
        );
        *next.lock() = Some(hub.subscribe(spec("/p", Depth::Dir), Arc::new(|_| panic!("dropped sink"))));
        hub.inject(FsBatch {
            changes: vec![],
            rescan: true,
        });
    }
}
