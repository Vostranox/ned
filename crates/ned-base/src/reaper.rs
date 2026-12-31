// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Dropping a large tree can stall the core or UI for hundreds of milliseconds.
//! The reaper contains panics so later drops stay off the caller's thread.

use std::fmt;
use std::mem::ManuallyDrop;
use std::ops::{Deref, DerefMut};
use std::sync::OnceLock;

use crossbeam_channel::{Receiver, Sender, bounded, unbounded};

use crate::thread::{self, Role, spawn_named};
use crate::trace;

enum Garbage {
    Value(Box<dyn Send>),
    Barrier(Sender<()>),
}

fn reaper() -> Option<&'static Sender<Garbage>> {
    static REAPER: OnceLock<Option<Sender<Garbage>>> = OnceLock::new();
    REAPER
        .get_or_init(|| {
            let (tx, rx) = unbounded::<Garbage>();
            let started = spawn_named("ned-reaper".into(), Role::Reaper, move || reap(&rx));
            started.is_ok().then_some(tx)
        })
        .as_ref()
}

fn reap(garbage: &Receiver<Garbage>) {
    for item in garbage {
        match item {
            Garbage::Value(value) => {
                if let Err(panic) = trace::catch(|| drop(value)) {
                    thread::report_contained(Role::Reaper, &panic);
                }
            }
            Garbage::Barrier(done) => {
                let _ = done.send(());
            }
        }
    }
}

/// Start on the main thread to avoid inheriting a background worker's nice +5 on first use.
pub fn start() {
    let _ = reaper();
}

/// Falls back to dropping inline if the reaper is unavailable.
pub fn defer_drop<T: Send + 'static>(value: T) {
    if let Some(reaper) = reaper() {
        // A failed send returns the value in the error, so dropping the error drops it here.
        let _ = reaper.send(Garbage::Value(Box::new(value)));
    }
}

/// Wait for all earlier drops. Never block the core or UI thread here.
pub fn barrier() {
    let Some(reaper) = reaper() else {
        return;
    };
    let (done, wait) = bounded(1);
    if reaper.send(Garbage::Barrier(done)).is_ok() {
        let _ = wait.recv();
    }
}

pub struct Deferred<T: Send + 'static>(ManuallyDrop<T>);

impl<T: Send + 'static> Deferred<T> {
    pub fn new(value: T) -> Self {
        Self(ManuallyDrop::new(value))
    }

    pub fn into_inner(self) -> T {
        let mut this = ManuallyDrop::new(self);
        // SAFETY: `this` is never dropped (it is a `ManuallyDrop`) and never used again, so the value is
        // taken out exactly once.
        #[allow(unsafe_code, reason = "ManuallyDrop::take of a value nothing reads again")]
        unsafe {
            ManuallyDrop::take(&mut this.0)
        }
    }
}

impl<T: Send + 'static> Deref for Deferred<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T: Send + 'static> DerefMut for Deferred<T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.0
    }
}

impl<T: Send + fmt::Debug + 'static> fmt::Debug for Deferred<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Deferred").field(&*self.0).finish()
    }
}

impl<T: Send + 'static> Drop for Deferred<T> {
    fn drop(&mut self) {
        // SAFETY: this is the drop of `self`, so `self.0` is never used again after the value is taken.
        #[allow(unsafe_code, reason = "ManuallyDrop::take in the drop of its owner")]
        let value = unsafe { ManuallyDrop::take(&mut self.0) };
        defer_drop(value);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use parking_lot::Mutex;

    use super::*;

    struct Probe(Arc<Mutex<Option<String>>>);

    impl Drop for Probe {
        fn drop(&mut self) {
            *self.0.lock() = std::thread::current().name().map(str::to_owned);
        }
    }

    #[test]
    fn a_panicking_drop_leaves_the_reaper_serving() {
        struct Faulty;
        impl Drop for Faulty {
            fn drop(&mut self) {
                panic!("a deferred drop failed");
            }
        }
        defer_drop(Faulty);
        let seen = Arc::new(Mutex::new(None));
        defer_drop(Probe(Arc::clone(&seen)));
        barrier();
        assert_eq!(
            seen.lock().as_deref(),
            Some("ned-reaper"),
            "later values still drop on the reaper, never on the caller"
        );
    }
}
