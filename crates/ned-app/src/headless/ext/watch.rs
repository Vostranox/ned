// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Watch debounces use the harness clock, but `wait_idle` uses wall time.
//! Batches waiting for debounce count as idle. Injection also works on the inert hub.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use ned_core::value::Value;
use ned_platform::watch::{ChangeKind, FsBatch, FsChange, WatchHub};

use crate::assemble::{ServiceContext, ServiceOverrides};
use crate::headless::harness::Harness;

const IDLE_LIMIT: Duration = Duration::from_secs(5);

pub fn services() -> ServiceOverrides {
    ServiceOverrides {
        watch: Some(Arc::new(|cx: &ServiceContext<'_>| {
            WatchHub::start(Arc::clone(cx.clock)).unwrap_or_else(|err| {
                tracing::warn!(target: "ned_app", "the watch scenarios run on the inert hub: {err}");
                WatchHub::inert()
            })
        })),
        ..ServiceOverrides::default()
    }
}

pub fn call(h: &mut Harness, call: &str, args: Vec<Value>) -> Result<Value, String> {
    let hub = &h.core().services().watch;
    match call {
        "inject" => {
            hub.inject(FsBatch {
                changes: vec![change(&args)?],
                rescan: false,
            });
            Ok(Value::Nil)
        }
        "idle" => Ok(Value::Bool(hub.is_idle())),
        "wait_idle" => {
            let limit = match args.first() {
                None | Some(Value::Nil) => IDLE_LIMIT,
                Some(ms) => ms
                    .as_int()
                    .and_then(|ms| u64::try_from(ms).ok())
                    .map(Duration::from_millis)
                    .ok_or("wait_idle takes milliseconds")?,
            };
            Ok(Value::Bool(wait_idle(hub, limit)))
        }
        "stats" => {
            let stats = hub.stats();
            let count = |n: usize| Value::Int(i64::try_from(n).unwrap_or(i64::MAX));
            let fields = BTreeMap::from([
                (Arc::from("subscriptions"), count(stats.subscriptions)),
                (Arc::from("watched"), count(stats.watched)),
                (Arc::from("polled"), count(stats.polled)),
                (
                    Arc::from("overflows"),
                    Value::Int(i64::try_from(stats.overflows).unwrap_or(i64::MAX)),
                ),
            ]);
            Ok(Value::Map(Rc::new(fields)))
        }
        _ => Err(super::unknown("watch", call)),
    }
}

fn change(args: &[Value]) -> Result<FsChange, String> {
    let text = |at: usize, what: &str| {
        args.get(at)
            .and_then(Value::as_str)
            .map(PathBuf::from)
            .ok_or_else(|| format!("inject takes {what} as argument {}", at + 1))
    };
    let path = text(0, "a path")?;
    let kind = match args.get(1).and_then(Value::as_str) {
        Some("created") => ChangeKind::Created,
        Some("modified") => ChangeKind::Modified,
        Some("removed") => ChangeKind::Removed,
        Some("metadata") => ChangeKind::Metadata,
        Some("renamed") => ChangeKind::Renamed {
            from: text(2, "the old path of a rename")?,
        },
        other => {
            return Err(format!(
                "inject takes created, modified, removed, metadata or renamed, not {other:?}"
            ));
        }
    };
    Ok(FsChange { path, kind })
}

/// Flush once to include changes still buffered by the OS (e.g. FSEvents).
fn wait_idle(hub: &WatchHub, limit: Duration) -> bool {
    let mut flush = Some(hub);
    super::poll_until(limit, Duration::from_millis(1), |_| {
        if let Some(hub) = flush.take() {
            hub.flush();
        }
        hub.is_idle()
    })
}
