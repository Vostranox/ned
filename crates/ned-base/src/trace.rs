// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The panic hook saves the location and backtrace in thread-local storage. Build the report
//! on the same thread immediately after `catch_unwind`. Reuse reports carried from CPU workers.

use std::any::Any;
use std::backtrace::Backtrace;
use std::cell::RefCell;
use std::fmt;
use std::panic::{self, AssertUnwindSafe};
use std::sync::{Arc, Once};

#[derive(Clone, Debug)]
pub struct PanicReport {
    pub message: String,
    pub location: Option<String>,
    pub backtrace: Option<Arc<Backtrace>>,
}

impl fmt::Display for PanicReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)?;
        if let Some(location) = &self.location {
            write!(f, " at {location}")?;
        }
        Ok(())
    }
}

struct PanicSite {
    message: String,
    location: Option<String>,
    backtrace: Arc<Backtrace>,
}

thread_local! {
    static LAST_PANIC: RefCell<Option<PanicSite>> = const { RefCell::new(None) };
}

pub fn install_panic_hook() {
    static INSTALLED: Once = Once::new();
    INSTALLED.call_once(|| {
        let previous = panic::take_hook();
        panic::set_hook(Box::new(move |info| {
            let site = PanicSite {
                message: panic_message(info.payload()),
                location: info.location().map(|l| l.to_string()),
                backtrace: Arc::new(Backtrace::force_capture()),
            };
            // During thread teardown the report may lack a site.
            let _ = LAST_PANIC.try_with(|last| *last.borrow_mut() = Some(site));
            previous(info);
        }));
    });
}

pub fn panic_message(payload: &(dyn Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&'static str>() {
        (*s).to_owned()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else if let Some(report) = payload.downcast_ref::<PanicReport>() {
        report.message.clone()
    } else {
        "panic with a non-string payload".to_owned()
    }
}

pub fn report(payload: &(dyn Any + Send)) -> PanicReport {
    if let Some(carried) = payload.downcast_ref::<PanicReport>() {
        return carried.clone();
    }
    let message = panic_message(payload);
    // An unreported panic can leave a stale site. Discard it if the message differs.
    let site = LAST_PANIC
        .try_with(|last| last.borrow_mut().take())
        .ok()
        .flatten()
        .filter(|site| site.message == message);
    PanicReport {
        message,
        location: site.as_ref().and_then(|s| s.location.clone()),
        backtrace: site.map(|s| s.backtrace),
    }
}

/// The caller must restore its own invariants on `Err`.
pub fn catch<R>(f: impl FnOnce() -> R) -> Result<R, PanicReport> {
    // A resumed payload does not invoke the hook. It must not inherit a site from before
    // this boundary, even if the earlier panic had the same message.
    let _ = LAST_PANIC.try_with(|last| last.borrow_mut().take());
    panic::catch_unwind(AssertUnwindSafe(f)).map_err(|payload| report(&*payload))
}
