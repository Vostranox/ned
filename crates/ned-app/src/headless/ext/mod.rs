// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Area extensions provide services and handle `t.ext(area, call, …)` in scenarios.

pub mod api;
pub mod clip;
pub mod git;
pub mod lsp;
pub mod pointer;
pub mod proc;
pub mod term;
pub mod watch;

use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use ned_core::value::Value;
use ned_proc::Jobs;

use super::harness::{Harness, settle_limit, wait_limit};
use crate::assemble::{ServiceContext, ServiceOverrides};

/// Order sets service precedence for integration scenarios.
const EXTENSIONS: [&str; 8] = ["api", "clip", "git", "lsp", "pointer", "proc", "term", "watch"];

pub fn services(area: &str) -> ServiceOverrides {
    match area {
        "compile" => merged(&["proc"]),
        "pickers" => merged(&["git"]),
        "terminal-copy" => merged(&["term"]),
        "dir" => merged(&["proc", "watch"]),
        "integration" => merged(&EXTENSIONS),
        _ => extension(area).unwrap_or_default(),
    }
}

/// The area's services win conflicts, then the first extension declared by `-- ext:`.
/// Only comments before the first line of Lua code can declare extensions.
pub fn for_scenario(area: &str, source: &str) -> Result<ServiceOverrides, String> {
    declared(source).try_fold(services(area), |services, name| {
        extension(name)
            .map(|ext| services.or(ext))
            .ok_or_else(|| format!("no harness extension `{name}` (declared with `-- ext:`)"))
    })
}

fn declared(source: &str) -> impl Iterator<Item = &str> {
    source
        .lines()
        .map(str::trim)
        .take_while(|line| line.is_empty() || line.starts_with("--"))
        .filter_map(|line| line.strip_prefix("--")?.trim_start().strip_prefix("ext:"))
        .flat_map(|names| names.split(','))
        .map(str::trim)
        .filter(|name| !name.is_empty())
}

fn merged(names: &[&str]) -> ServiceOverrides {
    names
        .iter()
        .filter_map(|name| extension(name))
        .fold(ServiceOverrides::default(), ServiceOverrides::or)
}

fn extension(name: &str) -> Option<ServiceOverrides> {
    Some(match name {
        "api" => api::services(),
        "clip" => clip::services(),
        "git" => git::services(),
        "lsp" => lsp::services(),
        "pointer" => pointer::services(),
        "proc" => proc::services(),
        "term" => term::services(),
        "watch" => watch::services(),
        _ => return None,
    })
}

fn process_services(warn: fn(std::io::Error)) -> ServiceOverrides {
    ServiceOverrides {
        jobs: Some(Arc::new(move |cx: &ServiceContext<'_>| {
            Jobs::start(cx.rt.clone(), Arc::clone(cx.env)).unwrap_or_else(|err| {
                warn(err);
                Jobs::null()
            })
        })),
        inspector: Some(Arc::new(|_: &ServiceContext<'_>| ned_platform::proc::inspector())),
        ..ServiceOverrides::default()
    }
}

pub fn call(h: &mut Harness, area: &str, call: &str, args: Vec<Value>) -> Result<Value, String> {
    match area {
        "api" => api::call(h, call, args),
        "clip" => clip::call(h, call, args),
        "git" => git::call(h, call, args),
        "lsp" => lsp::call(h, call, args),
        "pointer" => pointer::call(h, call, args),
        "proc" => proc::call(h, call, args),
        "term" => term::call(h, call, args),
        "watch" => watch::call(h, call, args),
        _ => Err(format!("no harness extension `{area}`")),
    }
}

fn unknown(area: &str, call: &str) -> String {
    format!("the `{area}` harness extension has no call `{call}`")
}

fn map<'a>(fields: impl IntoIterator<Item = (&'a str, Value)>) -> Value {
    Value::Map(Rc::new(
        fields
            .into_iter()
            .map(|(key, value)| (Arc::from(key), value))
            .collect(),
    ))
}

fn count(n: impl TryInto<i64>) -> i64 {
    n.try_into().unwrap_or(i64::MAX)
}

fn duration_from_ms(value: &Value) -> Option<Duration> {
    let duration = match *value {
        Value::Int(ms) => u64::try_from(ms).ok().map(Duration::from_millis),
        Value::Num(ms) if ms.is_finite() && ms >= 0.0 => Duration::try_from_secs_f64(ms / 1e3).ok(),
        _ => None,
    }?;
    std::time::Instant::now().checked_add(duration).map(|_| duration)
}

/// A zero limit still allows one probe. Otherwise even a successful result must arrive on time.
pub(super) fn poll_until(
    limit: Duration,
    interval: Duration,
    mut probe: impl FnMut(Duration) -> bool,
) -> bool {
    let limit = wait_limit(limit, settle_limit());
    let start = std::time::Instant::now();
    loop {
        let ok = probe(limit.saturating_sub(start.elapsed()));
        if ok {
            return limit.is_zero() || start.elapsed() <= limit;
        }
        let left = limit.saturating_sub(start.elapsed());
        if left.is_zero() {
            return false;
        }
        std::thread::sleep(interval.min(left));
        if start.elapsed() >= limit {
            return false;
        }
    }
}
