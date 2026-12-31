// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::fmt::{self, Write as _};
use std::fs::File;
use std::io::IsTerminal;
use std::sync::Mutex;

use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::fmt::writer::BoxMakeWriter;
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Layer, filter};

use crate::marker::MarkerReporter;
use crate::vulkan;

const LOG_ENV: &str = "NED_LOG";
/// The driver cache depends on this exact message from ned-render.
const GPU_READY: &str = "gpu ready";

#[derive(Debug)]
pub struct DriverCache {
    pub reporter: MarkerReporter,
    pub cached: Option<String>,
    pub failed: Vec<String>,
}

pub fn init(driver: Option<DriverCache>, file: Option<File>) {
    let ansi = file.is_none() && std::io::stderr().is_terminal();
    let writer = match file {
        Some(file) => BoxMakeWriter::new(Mutex::new(file)),
        None => BoxMakeWriter::new(std::io::stderr),
    };
    let stderr = tracing_subscriber::fmt::layer()
        .with_writer(writer)
        .with_ansi(ansi)
        .with_filter(EnvFilter::try_from_env(LOG_ENV).unwrap_or_else(|_| EnvFilter::new("warn")));
    // The watch needs "gpu ready" at INFO without enabling debug or trace events.
    let watch = driver.map(|cache| {
        DriverWatch(cache).with_filter(filter::Targets::new().with_target("ned_render", Level::INFO))
    });
    // Tests may initialize logging twice. Keep the first subscriber.
    let _ = tracing_subscriber::registry().with(stderr).with(watch).try_init();
}

struct DriverWatch(DriverCache);

impl<S: Subscriber> Layer<S> for DriverWatch {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let mut fields = GpuReady::default();
        event.record(&mut fields);
        let Some(glob) = fields
            .driver
            .filter(|_| fields.ready)
            .and_then(|driver| vulkan::manifest_glob(&driver))
        else {
            return;
        };
        match verdict(glob, fields.drives, self.0.cached.as_deref(), &self.0.failed) {
            Verdict::Cache => self.0.reporter.driver(glob.to_owned()),
            Verdict::Forget => self.0.reporter.driver_failed(glob.to_owned()),
            Verdict::Keep => {}
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    Cache,
    /// The cached driver may expose only the wrong GPU. Try all drivers next time.
    Forget,
    Keep,
}

/// `drives` is `None` when the display's GPU is unknown.
fn verdict(glob: &str, drives: Option<bool>, cached: Option<&str>, failed: &[String]) -> Verdict {
    if cached == Some(glob) {
        if drives == Some(false) {
            Verdict::Forget
        } else {
            Verdict::Keep
        }
    } else if failed.iter().any(|f| f == glob) {
        Verdict::Keep
    } else {
        Verdict::Cache
    }
}

#[derive(Default)]
struct GpuReady {
    ready: bool,
    driver: Option<String>,
    drives: Option<bool>,
}

impl Visit for GpuReady {
    fn record_bool(&mut self, field: &Field, value: bool) {
        if field.name() == "drives" {
            self.drives = Some(value);
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        match field.name() {
            "message" => self.ready = Expect::matches(GPU_READY, value),
            "driver" => self.driver = Some(format!("{value:?}")),
            _ => {}
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "message" => self.ready = value == GPU_READY,
            "driver" => self.driver = Some(value.to_owned()),
            _ => {}
        }
    }
}

/// Compare formatted output without allocating.
struct Expect<'a> {
    rest: &'a str,
}

impl Expect<'_> {
    fn matches(expected: &str, value: &dyn fmt::Debug) -> bool {
        let mut expect = Expect { rest: expected };
        write!(expect, "{value:?}").is_ok() && expect.rest.is_empty()
    }
}

impl fmt::Write for Expect<'_> {
    fn write_str(&mut self, printed: &str) -> fmt::Result {
        self.rest = self.rest.strip_prefix(printed).ok_or(fmt::Error)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cached_driver_on_another_gpu_than_the_display_s_is_forgotten() {
        let failed = ["*lvp*".to_owned(), "*radeon*".to_owned()];
        let verdict = |glob, drives| verdict(glob, drives, Some("*intel*"), &failed);
        assert_eq!(verdict("*intel*", Some(false)), Verdict::Forget);
        assert_eq!(verdict("*intel*", Some(true)), Verdict::Keep);
        assert_eq!(
            verdict("*intel*", None),
            Verdict::Keep,
            "the display's GPU is unknown"
        );
        assert_eq!(verdict("*nvidia*", Some(true)), Verdict::Cache);
        assert_eq!(verdict("*nvidia*", Some(false)), Verdict::Cache);
        for glob in ["*lvp*", "*radeon*"] {
            assert_eq!(
                verdict(glob, None),
                Verdict::Keep,
                "a failed driver is never cached"
            );
        }
    }
}
