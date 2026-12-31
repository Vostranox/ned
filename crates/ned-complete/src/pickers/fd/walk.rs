// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! A watched directory shared by its prompts and visible project. Only owners hold the cancellation
//! guard. A worker can finish publishing a batch without keeping an abandoned walk alive.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{OnceLock, PoisonError};
use std::time::Instant;

use super::*;

const PROGRESS_INTERVAL: Duration = Duration::from_millis(40);

#[derive(Default)]
struct Directories(HashMap<(PathBuf, IgnoreMode), Weak<Directory>>);

pub(super) struct Directory {
    root: PathBuf,
    mode: IgnoreMode,
    cancel: CancelToken,
    lease: Arc<OnceLock<Lease>>,
    current: RefCell<Option<Walk>>,
}

impl Drop for Directory {
    fn drop(&mut self) {
        self.cancel.cancel();
        if let Some(walk) = self.current.take() {
            ned_base::defer_drop(walk);
        }
    }
}

/// Store the final result before waking readers.
#[derive(Clone)]
pub(super) enum Walk {
    Ready(Arc<Arena>),
    Listing(Arc<Flight>),
}

type Work = Box<dyn FnOnce(&Flight) -> Result<Arc<Arena>, WalkError> + Send>;

pub(super) struct Flight {
    pending: Mutex<Option<Work>>,
    foreground: AtomicBool,
    state: Mutex<Progress>,
    ready: Condvar,
}

#[derive(Default)]
struct Progress {
    batches: Vec<Arc<Arena>>,
    files: usize,
    last_report: Option<Instant>,
    done: Option<Result<Arc<Arena>, WalkError>>,
}

impl Directory {
    pub(super) fn get(cx: &mut Cx<'_>, root: &Path, mode: IgnoreMode) -> Rc<Self> {
        let dirs = &mut cx.editor().ext.get_or_default::<Directories>().0;
        let key = (root.to_owned(), mode);
        if let Some(dir) = dirs.get(&key).and_then(Weak::upgrade) {
            return dir;
        }
        dirs.retain(|_, dir| dir.strong_count() > 0);
        let dir = Rc::new(Self {
            root: root.to_owned(),
            mode,
            cancel: CancelToken::detached(),
            lease: Arc::default(),
            current: RefCell::default(),
        });
        dirs.insert(key, Rc::downgrade(&dir));
        dir
    }

    pub(super) fn start(self: &Rc<Self>, cx: &mut Cx<'_>, priority: Prio) -> Walk {
        let mut current = self.current.borrow_mut();
        match current.as_ref() {
            Some(Walk::Listing(flight)) => {
                // An open prompt can start a warm-up still waiting for a background CPU permit.
                if priority == Prio::Io
                    && !flight.foreground.swap(true, Ordering::Relaxed)
                    && lock(&flight.pending).is_some()
                {
                    self.submit(cx, flight, priority);
                }
                return Walk::Listing(Arc::clone(flight));
            }
            Some(Walk::Ready(arena)) if self.lease.get().is_some_and(|l| l.verified(&arena.listing)) => {
                return Walk::Ready(Arc::clone(arena));
            }
            _ => {}
        }
        let old = current.take();
        let cache = listings(cx);
        let (root, mode, lease) = (self.root.clone(), self.mode, Arc::clone(&self.lease));
        let core = cx.services().core.clone();
        let cancel = self.cancel.clone();
        let work: Work = Box::new(move |writer| {
            cancel.check().map_err(|_| WalkError::Cancelled)?;
            lease.get_or_init(|| cache.lease(&root, mode));
            cache
                .stream(&root, mode, &cancel, &|listing| writer.push(listing, &core))
                .map(|listing| match old {
                    Some(Walk::Ready(arena)) if Arc::ptr_eq(&arena.listing, &listing) => arena,
                    _ => Arc::new(Arena::build(listing)),
                })
        });
        let flight = Arc::new(Flight {
            pending: Mutex::new(Some(work)),
            foreground: AtomicBool::new(priority == Prio::Io),
            state: Mutex::default(),
            ready: Condvar::new(),
        });
        let walk = Walk::Listing(Arc::clone(&flight));
        *current = Some(walk.clone());
        self.submit(cx, &flight, priority);
        walk
    }

    fn submit(self: &Rc<Self>, cx: &mut Cx<'_>, flight: &Arc<Flight>, priority: Prio) {
        let queued = Arc::downgrade(flight);
        let job = cx.services().cpu.run(priority, CancelToken::never(), move |_| {
            let flight = queued.upgrade()?;
            let result = flight.run()?;
            Some((flight, result))
        });
        let owner = Rc::downgrade(self);
        cx.spawn(TaskScope::Detached, "files.listing", move |core| {
            Box::pin(async move {
                let Ok(Some((flight, result))) = job.await else {
                    return;
                };
                if let Some(dir) = owner.upgrade() {
                    *dir.current.borrow_mut() = result.as_ref().ok().map(|a| Walk::Ready(Arc::clone(a)));
                }
                lock(&flight.state).done = Some(result);
                flight.ready.notify_all();
                let _ = core.update(|cx| {
                    session::listing_changed(cx);
                    super::warm::finished(cx, &flight);
                });
                ned_base::defer_drop(flight);
            })
        });
    }

    pub(super) fn progress(&self) -> (usize, bool) {
        match self.current.borrow().as_ref() {
            Some(Walk::Listing(f)) => (lock(&f.state).files, true),
            Some(Walk::Ready(arena)) => (arena.listing.files(), false),
            None => (0, false),
        }
    }
}

impl Flight {
    /// Only the submission that takes the work can finish it. Report panics as failures
    /// so the core still wakes readers and completes the warm-up.
    fn run(&self) -> Option<Result<Arc<Arena>, WalkError>> {
        let work = lock(&self.pending).take()?;
        Some(
            ned_base::trace::catch(|| work(self))
                .unwrap_or_else(|panic| Err(WalkError::Root(panic.message.to_string()))),
        )
    }

    fn push(&self, listing: Listing, core: &CoreSender) {
        let files = listing.files();
        let batch = Arc::new(Arena::build(Arc::new(listing)));
        let mut state = lock(&self.state);
        state.files += files;
        state.batches.push(batch);
        self.ready.notify_all();
        if self.foreground.load(Ordering::Relaxed)
            && state
                .last_report
                .is_none_or(|last| last.elapsed() >= PROGRESS_INTERVAL)
        {
            state.last_report = Some(Instant::now());
            core.apply("files.listing", session::listing_changed);
        }
    }

    /// A new query starts at the first batch. Once it has streamed one, it finishes in that order.
    #[expect(
        clippy::disallowed_methods,
        reason = "only filter jobs wait for directory I/O"
    )]
    fn read(
        &self,
        cancel: &CancelToken,
        mut batch: impl FnMut(Arc<Arena>) -> Result<(), WalkError>,
    ) -> Result<Arc<Arena>, WalkError> {
        let mut at = 0;
        let mut state = lock(&self.state);
        loop {
            cancel.check().map_err(|_| WalkError::Cancelled)?;
            if let Some(result) = &state.done
                && (at == 0 || at == state.batches.len())
            {
                return result.clone();
            }
            if let Some(next) = state.batches.get(at).cloned() {
                drop(state);
                batch(next)?;
                at += 1;
                state = lock(&self.state);
            } else {
                state = self
                    .ready
                    .wait_timeout(state, WAIT_STEP)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
            }
        }
    }
}

impl Walk {
    pub(super) fn read(
        &self,
        cancel: &CancelToken,
        batch: impl FnMut(Arc<Arena>) -> Result<(), WalkError>,
    ) -> Result<Arc<Arena>, WalkError> {
        match self {
            Self::Ready(arena) => Ok(Arc::clone(arena)),
            Self::Listing(flight) => flight.read(cancel, batch),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_panicking_walk_has_one_failure_for_the_owner() {
        let flight = Flight {
            pending: Mutex::new(Some(Box::new(|_| panic!("walk failed")))),
            foreground: AtomicBool::new(false),
            state: Mutex::new(Progress::default()),
            ready: Condvar::new(),
        };
        assert!(matches!(flight.run(), Some(Err(WalkError::Root(_)))));
        assert!(flight.run().is_none());
    }
}
