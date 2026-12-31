// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The `SIGSYS` handler can interrupt the allocator, so it unwinds into preallocated slots.
//! The supervisor requests a stack by tid. Only that thread may claim the slot for writing.

#![allow(
    unsafe_code,
    reason = "the signal handler, errno and the C runtime's unwinder"
)]

use std::ffi::{c_int, c_void};
use std::io;
use std::mem;
use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};

use super::Tid;

const FRAMES_KEPT: usize = 64;
/// All audits in the process share these slots for outstanding stack requests.
const SLOTS: usize = 16;

pub(super) fn current_tid() -> Tid {
    // SAFETY: gettid(2) has no preconditions and cannot fail.
    unsafe { libc::gettid() }
}

#[derive(Clone, Copy)]
pub(super) struct Stack {
    frames: [usize; FRAMES_KEPT],
    depth: usize,
}

impl Stack {
    pub(super) const EMPTY: Stack = Stack {
        frames: [0; FRAMES_KEPT],
        depth: 0,
    };

    pub(super) fn frames(&self) -> &[usize] {
        &self.frames[..self.depth]
    }
}

/// Claim by tid before writing. A late signal can arrive after the slot has been reassigned.
pub(super) struct Slot {
    /// Positive while requested, holding the exact tid the handler must claim.
    state: AtomicI32,
    depth: AtomicUsize,
    /// Number of leading frames to skip for the handler and the signal trampoline.
    skip: AtomicUsize,
    frames: [AtomicUsize; FRAMES_KEPT],
}

const FREE: i32 = 0;
const WRITING: i32 = -1;
const READY: i32 = -2;
const RELEASED: i32 = -3;

static STACKS: [Slot; SLOTS] = [const { Slot::new() }; SLOTS];

impl Slot {
    const fn new() -> Slot {
        Slot {
            state: AtomicI32::new(FREE),
            depth: AtomicUsize::new(0),
            skip: AtomicUsize::new(0),
            frames: [const { AtomicUsize::new(0) }; FRAMES_KEPT],
        }
    }

    pub(super) fn claim(tid: Tid) -> Option<&'static Slot> {
        let slot = STACKS.iter().find(|slot| {
            slot.state
                .compare_exchange(0, tid, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
        })?;
        Some(slot)
    }

    pub(super) fn take(&self) -> Option<Stack> {
        if self.state.load(Ordering::Acquire) != READY {
            return None;
        }
        let depth = self.depth.load(Ordering::Relaxed).min(FRAMES_KEPT);
        let skip = self.skip.load(Ordering::Relaxed).min(depth);
        let mut stack = Stack::EMPTY;
        for (to, from) in stack.frames.iter_mut().zip(&self.frames[skip..depth]) {
            *to = from.load(Ordering::Relaxed);
        }
        stack.depth = depth - skip;
        self.free();
        Some(stack)
    }

    /// Once the handler starts writing, use [`Slot::take`] when it finishes.
    pub(super) fn abandon(&self) -> bool {
        let tid = self.state.load(Ordering::Acquire);
        tid > 0
            && self
                .state
                .compare_exchange(tid, FREE, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
    }

    /// The handler frees a slot still being written when the supervisor leaves.
    pub(super) fn release(&self) -> Option<Stack> {
        if self.abandon()
            || self
                .state
                .compare_exchange(WRITING, RELEASED, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            return None;
        }
        self.take()
    }

    fn free(&self) {
        self.state.store(FREE, Ordering::Release);
    }

    fn begin(&self, tid: Tid) -> bool {
        self.state
            .compare_exchange(tid, WRITING, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
    }

    fn finish(&self) {
        if self
            .state
            .compare_exchange(WRITING, READY, Ordering::Release, Ordering::Relaxed)
            .is_err()
        {
            self.free();
        }
    }
}

#[test]
fn a_late_handler_cannot_claim_a_reused_slot_or_strand_a_write() {
    let slot = Slot::new();
    slot.state.store(100, Ordering::Release);
    assert!(slot.abandon());
    slot.state.store(101, Ordering::Release);
    assert!(!slot.begin(100));
    assert!(slot.begin(101));
    assert!(slot.release().is_none());
    slot.finish();
    assert_eq!(slot.state.load(Ordering::Acquire), FREE);
}

extern "C" fn on_sigsys(_: c_int, _: *mut libc::siginfo_t, _: *mut c_void) {
    // SAFETY: errno is this thread's own; the handler gives the interrupted code its value back.
    let errno = unsafe { *libc::__errno_location() };
    let me = current_tid();
    let asking = STACKS.iter().find(|slot| slot.begin(me));
    if let Some(slot) = asking {
        let (depth, skip) = unwind_into(&slot.frames);
        slot.depth.store(depth, Ordering::Relaxed);
        slot.skip.store(skip, Ordering::Relaxed);
        slot.finish();
    }
    // SAFETY: as above.
    unsafe { *libc::__errno_location() = errno };
}

#[repr(C)]
struct UnwindContext {
    _opaque: [u8; 0],
}

/// `_Unwind_Reason_Code` values returned by the frame callback.
const UNWIND_CONTINUE: c_int = 0;
const UNWIND_STOP: c_int = 4;

type UnwindVisit = extern "C" fn(*mut UnwindContext, *mut c_void) -> c_int;

// The C runtime's unwinder, which std links on Linux (libgcc_s): with the C library's
// `_dl_find_object` it neither allocates nor locks, so the `SIGSYS` handler may use it.
unsafe extern "C" {
    fn _Unwind_Backtrace(visit: UnwindVisit, walk: *mut c_void) -> c_int;
    fn _Unwind_GetIPInfo(context: *mut UnwindContext, exact: *mut c_int) -> usize;
}

struct Walk<'a> {
    frames: &'a [AtomicUsize; FRAMES_KEPT],
    depth: usize,
    interrupted: Option<usize>,
}

fn unwind_into(frames: &[AtomicUsize; FRAMES_KEPT]) -> (usize, usize) {
    let mut walk = Walk {
        frames,
        depth: 0,
        interrupted: None,
    };
    // SAFETY: `_Unwind_Backtrace` calls `visit` once per frame with the pointer to `walk`, which
    // outlives the call and is used by nothing else meanwhile.
    unsafe { _Unwind_Backtrace(visit, (&raw mut walk).cast()) };
    (walk.depth, walk.interrupted.unwrap_or(0))
}

extern "C" fn visit(context: *mut UnwindContext, walk: *mut c_void) -> c_int {
    // SAFETY: `walk` is the `Walk` that `unwind_into` passed to `_Unwind_Backtrace`.
    let walk = unsafe { &mut *walk.cast::<Walk<'_>>() };
    if walk.depth == FRAMES_KEPT {
        return UNWIND_STOP;
    }
    let mut exact: c_int = 0;
    // SAFETY: the unwinder passes the context of the frame it visits.
    let ip = unsafe { _Unwind_GetIPInfo(context, &raw mut exact) };
    if ip == 0 {
        return UNWIND_STOP;
    }
    // The interrupted code's frame is the first with an exact address (a signal frame); every other
    // address is a return address, one past its call.
    if exact != 0 && walk.interrupted.is_none() {
        walk.interrupted = Some(walk.depth);
    }
    let at = if exact != 0 { ip } else { ip - 1 };
    walk.frames[walk.depth].store(at, Ordering::Relaxed);
    walk.depth += 1;
    UNWIND_CONTINUE
}

/// Run the unwinder once before installing any filter so it never initializes in the handler.
pub(super) fn prepare() -> io::Result<()> {
    install_handler()?;
    let _ = unwind_into(&[const { AtomicUsize::new(0) }; FRAMES_KEPT]);
    Ok(())
}

fn install_handler() -> io::Result<()> {
    // SAFETY: a zeroed sigaction is a valid starting point; the handler has the three-argument
    // signature `SA_SIGINFO` requires and touches only atomics, errno and the unwinder.
    unsafe {
        let mut action: libc::sigaction = mem::zeroed();
        action.sa_sigaction = on_sigsys as *const () as usize;
        action.sa_flags = libc::SA_SIGINFO | libc::SA_RESTART;
        libc::sigemptyset(&raw mut action.sa_mask);
        if libc::sigaction(libc::SIGSYS, &raw const action, std::ptr::null_mut()) != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}
