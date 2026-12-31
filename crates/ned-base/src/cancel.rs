// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Explicit cancellation propagates down the token tree. Backgrounding detaches a subtree
//! from later quits. A [`QuitOffer`] lets the interrupt key stop work even after its root detaches.

use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};

use futures_util::future;
use tokio::sync::Notify;

use crate::error::{ErrorKind, Kinded};

/// The quit command, interrupt keys and watchdog share this generation.
#[derive(Debug, Default)]
pub struct QuitGen {
    current: AtomicU64,
    notify: Notify,
}

impl QuitGen {
    pub fn new() -> Self {
        Self::default()
    }

    #[inline]
    pub fn get(&self) -> u64 {
        self.current.load(Ordering::SeqCst)
    }

    pub fn bump(&self) -> u64 {
        let next = self.current.fetch_add(1, Ordering::SeqCst) + 1;
        self.notify.notify_waiters();
        next
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, thiserror::Error)]
#[error("cancelled")]
pub struct Cancelled;

impl Kinded for Cancelled {
    fn kind(&self) -> ErrorKind {
        ErrorKind::Cancelled
    }
}

/// Clones share a node. Long operations poll roughly once per KB, chunk or entry.
/// Polling costs a few atomic loads per tree level.
/// Keep polling lock-free. The `tokio-util` token takes a mutex in `is_cancelled`.
#[derive(Clone, Debug)]
pub struct CancelToken(Arc<TokenNode>);

const LIVE: u8 = 0;
const CANCELLED: u8 = 1;
const COMMITTED: u8 = 2;

#[derive(Debug)]
struct TokenNode {
    scope: Scope,
    state: AtomicU8,
    detached: AtomicBool,
    /// Remember observed quits across a racing `detach` without cancelling detached descendants.
    quit_seen: AtomicBool,
    offers: AtomicUsize,
    parent: Option<Arc<TokenNode>>,
    /// Shared by every node of one tree: a `cancel` anywhere wakes the tree's waiters, which re-check.
    wake: Arc<Notify>,
}

#[derive(Debug)]
enum Scope {
    Never,
    Plain,
    Quit { quit: Arc<QuitGen>, at: AtomicU64 },
}

impl CancelToken {
    fn root(scope: Scope) -> Self {
        Self(Arc::new(TokenNode {
            scope,
            state: AtomicU8::new(LIVE),
            detached: AtomicBool::new(false),
            quit_seen: AtomicBool::new(false),
            offers: AtomicUsize::new(0),
            parent: None,
            wake: Arc::new(Notify::new()),
        }))
    }

    pub fn quit_scoped(quit: &Arc<QuitGen>) -> Self {
        Self::root(Scope::Quit {
            quit: Arc::clone(quit),
            at: AtomicU64::new(quit.get()),
        })
    }

    /// Git writes must survive quit but still allow explicit cancellation.
    pub fn detached() -> Self {
        Self::root(Scope::Plain)
    }

    /// Children can still be cancelled individually.
    /// Use for saves and recovery writes that must finish even after a quit.
    pub fn never() -> Self {
        Self::root(Scope::Never)
    }

    #[must_use]
    pub fn child(&self) -> Self {
        Self(Arc::new(TokenNode {
            scope: Scope::Plain,
            state: AtomicU8::new(LIVE),
            detached: AtomicBool::new(false),
            quit_seen: AtomicBool::new(false),
            offers: AtomicUsize::new(0),
            parent: Some(Arc::clone(&self.0)),
            wake: Arc::clone(&self.0.wake),
        }))
    }

    pub fn cancel(&self) {
        if matches!(self.0.scope, Scope::Never) {
            return;
        }
        let cancelled = self
            .0
            .state
            .compare_exchange(LIVE, CANCELLED, Ordering::SeqCst, Ordering::SeqCst);
        if cancelled.is_ok() {
            self.0.wake.notify_waiters();
        }
    }

    /// If cancellation won, return `false` and skip the work. After commit, direct cancellation
    /// has no effect, but ancestor cancellation and quits still apply.
    #[must_use]
    pub fn commit(&self) -> bool {
        let claimed = self
            .0
            .state
            .compare_exchange(LIVE, COMMITTED, Ordering::SeqCst, Ordering::SeqCst);
        claimed != Err(CANCELLED) && !self.is_cancelled()
    }

    /// Detach this subtree from future quits. A root with a live offer still receives quits.
    pub fn detach(&self) {
        // `is_cancelled` records a quit that already fired in this node before the flag goes up.
        let _ = self.is_cancelled();
        self.0.detached.store(true, Ordering::SeqCst);
    }

    /// A detached root counts only quits from the first live offer onward.
    /// Returns `None` outside a quit-scoped tree.
    pub fn offer_quit(&self) -> Option<QuitOffer> {
        let mut root = &self.0;
        while let Some(parent) = &root.parent {
            root = parent;
        }
        let Scope::Quit { quit, at } = &root.scope else {
            return None;
        };
        if root.detached.load(Ordering::SeqCst) && root.offers.load(Ordering::SeqCst) == 0 {
            // The new base goes in first, so a reader that sees the offer also sees it.
            at.store(quit.get(), Ordering::SeqCst);
        }
        root.offers.fetch_add(1, Ordering::SeqCst);
        Some(QuitOffer(Self(Arc::clone(root))))
    }

    /// Once true, this stays true even if the token or an ancestor later detaches.
    #[inline]
    pub fn is_cancelled(&self) -> bool {
        let mut node = &*self.0;
        // Check `quit_seen` before applying each node's detachment. Earlier quits still count.
        let mut ignore_quit = false;
        loop {
            if node.state.load(Ordering::SeqCst) == CANCELLED {
                return true;
            }
            if !ignore_quit && node.quit_seen.load(Ordering::SeqCst) {
                return self.saw_quit();
            }
            ignore_quit |= node.detached.load(Ordering::SeqCst) && node.offers.load(Ordering::SeqCst) == 0;
            if let Scope::Quit { quit, at } = &node.scope
                && !ignore_quit
                && quit.get() != at.load(Ordering::SeqCst)
            {
                return self.saw_quit();
            }
            match &node.parent {
                Some(parent) => node = parent,
                None => return false,
            }
        }
    }

    #[inline]
    pub fn check(&self) -> Result<(), Cancelled> {
        if self.is_cancelled() {
            Err(Cancelled)
        } else {
            Ok(())
        }
    }

    /// Register waits before checking cancellation to avoid losing a wake.
    pub async fn cancelled(&self) {
        let quit = self.quit_scope();
        loop {
            let mut tree = pin!(self.0.wake.notified());
            tree.as_mut().enable();
            match quit {
                Some(quit) => {
                    let mut bumped = pin!(quit.notify.notified());
                    bumped.as_mut().enable();
                    if self.is_cancelled() {
                        return;
                    }
                    future::select(tree, bumped).await;
                }
                None => {
                    if self.is_cancelled() {
                        return;
                    }
                    tree.await;
                }
            }
        }
    }

    pub fn same(&self, other: &CancelToken) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// Children share their root's wake-up, even when cancelled independently.
    pub fn same_tree(&self, other: &CancelToken) -> bool {
        Arc::ptr_eq(&self.0.wake, &other.0.wake)
    }

    fn saw_quit(&self) -> bool {
        self.0.quit_seen.store(true, Ordering::SeqCst);
        true
    }

    fn quit_scope(&self) -> Option<&Arc<QuitGen>> {
        let mut node = &*self.0;
        while let Some(parent) = &node.parent {
            node = parent;
        }
        match &node.scope {
            Scope::Quit { quit, .. } => Some(quit),
            Scope::Never | Scope::Plain => None,
        }
    }
}

/// Keep the interrupt key active for background work that tells users they can stop it.
#[derive(Debug)]
#[must_use]
pub struct QuitOffer(CancelToken);

impl Drop for QuitOffer {
    fn drop(&mut self) {
        // Record any quit before the last offer expires.
        let _ = self.0.is_cancelled();
        self.0.0.offers.fetch_sub(1, Ordering::SeqCst);
    }
}
