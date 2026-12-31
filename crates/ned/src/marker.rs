// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! An unlocked `starting` marker counts toward safe mode. The owner holds
//! `startup.lock` through a restart. No fsync is needed because the marker
//! only has to survive a process crash.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ned_app::runtime::StartupReport;
use ned_base::{Role, spawn_named};
use ned_core::session::restore::{PreviousRun, announce_previous_run};
use ned_lua::unit::UnitStatus;
use ned_platform::autostart::Primary;
use serde::{Deserialize, Serialize};

const FILE: &str = "startup.json";
const LOCK: &str = "startup.lock";

/// How long after `startup.done` a start counts as running.
pub const RUNNING_AFTER: Duration = Duration::from_secs(5);

pub const CRASH_LOOP: u32 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Starting,
    Running,
    Exited,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UnitLine {
    pub unit: String,
    pub status: UnitStatus,
    pub ms: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub format: String,
    pub version: u32,
    pub phase: Phase,
    pub pid: u32,
    /// When it started, in seconds since the Unix epoch.
    pub started_at: u64,
    /// Excludes the current start, even while its phase is `starting`.
    pub consecutive_failed_starts: u32,
    /// The glob of the Vulkan driver manifest that gave the adapter.
    #[serde(default)]
    pub vulkan_driver: Option<String>,
    /// In order of first failure. These drivers must never be cached again.
    #[serde(default)]
    pub failed_vulkan_drivers: Vec<FailedDriver>,
    /// The startup files of the last start that reached `startup.done`.
    #[serde(default)]
    pub last_report: Vec<UnitLine>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailedDriver {
    pub glob: String,
    /// False if the adapter was on the wrong GPU.
    pub no_adapter: bool,
}

#[derive(Debug)]
pub struct Marker {
    dir: PathBuf,
    /// The GUI keeps a copy until it can pass the lock to the next process.
    pub lock: Primary,
    record: Record,
}

impl Marker {
    pub fn open(state: &Path) -> Option<Marker> {
        fs::create_dir_all(state).ok()?;
        let restarting = std::env::var_os(ned_app::server::RESTARTED_ENV).is_some();
        let Some(lock) = Primary::session(&state.join(LOCK), restarting).ok()? else {
            announce_previous_run(PreviousRun {
                other_running: true,
                ..PreviousRun::default()
            });
            return None;
        };
        let previous: Option<Record> = fs::read(state.join(FILE))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok());
        announce_previous_run(previous_run(previous.as_ref()));
        Some(Marker {
            dir: state.to_path_buf(),
            lock,
            record: Record::after(previous.as_ref()),
        })
    }

    pub fn crash_loop(&self) -> bool {
        self.record.consecutive_failed_starts >= CRASH_LOOP
    }

    pub fn cached_driver(&self) -> Option<&str> {
        self.record.vulkan_driver.as_deref()
    }

    pub fn failed_drivers(&self) -> &[FailedDriver] {
        &self.record.failed_vulkan_drivers
    }

    pub fn path(&self) -> PathBuf {
        self.dir.join(FILE)
    }

    pub fn start(self, running_after: Duration) -> io::Result<MarkerWriter> {
        let (events, rx) = mpsc::channel();
        let thread = spawn_named("ned-marker".to_owned(), Role::Io, move || {
            self.serve(&rx, running_after);
        })?;
        Ok(MarkerWriter { events, thread })
    }

    fn serve(mut self, events: &mpsc::Receiver<Event>, running_after: Duration) {
        self.write();
        let mut running_at: Option<Instant> = None;
        loop {
            let event = match running_at {
                Some(at) => match events.recv_timeout(at.saturating_duration_since(Instant::now())) {
                    Ok(event) => event,
                    Err(RecvTimeoutError::Timeout) => {
                        running_at = None;
                        self.record.phase = Phase::Running;
                        self.record.consecutive_failed_starts = 0;
                        self.write();
                        continue;
                    }
                    Err(RecvTimeoutError::Disconnected) => return,
                },
                None => match events.recv() {
                    Ok(event) => event,
                    Err(_) => return,
                },
            };
            match event {
                Event::Driver(glob) => {
                    self.record.vulkan_driver = Some(glob);
                    self.write();
                }
                Event::DriverFailed { glob, no_adapter } => {
                    self.record.vulkan_driver = None;
                    let failed = &mut self.record.failed_vulkan_drivers;
                    match failed.iter_mut().find(|f| f.glob == glob) {
                        Some(known) => known.no_adapter |= no_adapter,
                        None => failed.push(FailedDriver { glob, no_adapter }),
                    }
                    self.write();
                }
                Event::Started(units) => {
                    self.record.last_report = units;
                    running_at = Some(Instant::now() + running_after);
                }
                Event::Exited => {
                    self.record.phase = Phase::Exited;
                    self.record.consecutive_failed_starts = 0;
                    self.write();
                    return;
                }
                Event::Failed => return,
            }
        }
    }

    fn write(&self) {
        let path = self.dir.join(FILE);
        let fresh = self.dir.join(format!("{FILE}.{}", self.record.pid));
        let written = serde_json::to_vec_pretty(&self.record)
            .map_err(io::Error::other)
            .and_then(|json| fs::write(&fresh, json))
            .and_then(|()| fs::rename(&fresh, &path));
        if let Err(err) = written {
            tracing::warn!(target: "ned", "cannot write {}: {err}", path.display());
        }
    }
}

/// Only valid while holding the lock, which rules out a still-running instance.
fn previous_run(previous: Option<&Record>) -> PreviousRun {
    PreviousRun {
        crashed: previous.is_some_and(|r| r.phase != Phase::Exited),
        other_running: false,
        pid: previous.map_or(0, |r| r.pid),
    }
}

impl Record {
    fn after(previous: Option<&Record>) -> Record {
        let failed = previous
            .filter(|r| r.phase == Phase::Starting)
            .map_or(0, |r| r.consecutive_failed_starts.saturating_add(1));
        let started_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_secs());
        Record {
            format: "ned.startup".to_owned(),
            version: 1,
            phase: Phase::Starting,
            pid: std::process::id(),
            started_at,
            consecutive_failed_starts: failed,
            vulkan_driver: previous.and_then(|r| r.vulkan_driver.clone()),
            failed_vulkan_drivers: previous
                .map(|r| r.failed_vulkan_drivers.clone())
                .unwrap_or_default(),
            last_report: previous.map(|r| r.last_report.clone()).unwrap_or_default(),
        }
    }
}

enum Event {
    Driver(String),
    DriverFailed { glob: String, no_adapter: bool },
    Started(Vec<UnitLine>),
    Exited,
    Failed,
}

#[derive(Debug)]
pub struct MarkerWriter {
    events: mpsc::Sender<Event>,
    thread: JoinHandle<()>,
}

impl MarkerWriter {
    pub fn reporter(&self) -> MarkerReporter {
        MarkerReporter(self.events.clone())
    }

    pub fn exited(self) {
        let _ = self.events.send(Event::Exited);
        let _ = self.thread.join();
    }

    /// Keep the last phase so an early failure counts toward safe mode.
    pub fn failed(self) {
        let _ = self.events.send(Event::Failed);
        let _ = self.thread.join();
    }

    /// A retry with other drivers counts as a clean exit.
    pub fn forget_driver(self, glob: &str) {
        let _ = self.events.send(Event::DriverFailed {
            glob: glob.to_owned(),
            no_adapter: true,
        });
        self.exited();
    }
}

#[derive(Clone, Debug)]
pub struct MarkerReporter(mpsc::Sender<Event>);

impl MarkerReporter {
    pub fn driver(&self, glob: String) {
        let _ = self.0.send(Event::Driver(glob));
    }

    /// The cached driver gave an adapter on the wrong GPU.
    pub fn driver_failed(&self, glob: String) {
        let _ = self.0.send(Event::DriverFailed {
            glob,
            no_adapter: false,
        });
    }

    pub fn started(&self, report: &StartupReport) {
        let _ = self.0.send(Event::Started(unit_lines(report)));
    }
}

fn unit_lines(report: &StartupReport) -> Vec<UnitLine> {
    report
        .units
        .iter()
        .map(|unit| UnitLine {
            unit: unit.name.to_string(),
            status: unit.outcome.status(),
            ms: unit.millis(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(phase: Phase, failed: u32) -> Record {
        Record {
            phase,
            consecutive_failed_starts: failed,
            vulkan_driver: Some("*intel*".to_owned()),
            ..Record::after(None)
        }
    }

    fn state_dir(what: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ned-marker-test-{what}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn starts_that_never_ran_are_counted_until_one_runs() {
        assert_eq!(Record::after(None).consecutive_failed_starts, 0);
        let crashed_once = Record::after(Some(&record(Phase::Starting, 0)));
        assert_eq!(crashed_once.consecutive_failed_starts, 1);
        assert_eq!(crashed_once.vulkan_driver.as_deref(), Some("*intel*"));
        assert_eq!(
            Record::after(Some(&record(Phase::Starting, 1))).consecutive_failed_starts,
            2
        );
        assert_eq!(
            Record::after(Some(&record(Phase::Running, 3))).consecutive_failed_starts,
            0,
            "a crash after the start ran is not a crash loop"
        );
        assert_eq!(
            Record::after(Some(&record(Phase::Exited, 3))).consecutive_failed_starts,
            0
        );
        assert_eq!(
            Record::after(Some(&record(Phase::Starting, u32::MAX))).consecutive_failed_starts,
            u32::MAX,
            "a saved count at its maximum stays a crash loop"
        );
    }

    fn no_adapter(glob: &str) -> FailedDriver {
        FailedDriver {
            glob: glob.to_owned(),
            no_adapter: true,
        }
    }

    #[test]
    fn every_failed_driver_is_remembered_across_starts() {
        let dir = state_dir("failed-set");
        for glob in ["*intel*", "*radeon*"] {
            let writer = Marker::open(&dir)
                .expect("the lock is free")
                .start(RUNNING_AFTER)
                .expect("the writer starts");
            writer.reporter().driver(glob.to_owned());
            writer.forget_driver(glob);
        }
        let writer = Marker::open(&dir)
            .expect("the lock is free")
            .start(RUNNING_AFTER)
            .expect("the writer starts");
        writer.reporter().driver_failed("*intel*".to_owned());
        writer.reporter().driver_failed("*nvidia*".to_owned());
        writer.exited();
        let next = Marker::open(&dir).expect("the lock went with the writer");
        assert_eq!(next.cached_driver(), None, "no start selects either alone");
        let elsewhere = FailedDriver {
            glob: "*nvidia*".to_owned(),
            no_adapter: false,
        };
        assert_eq!(
            next.failed_drivers(),
            [no_adapter("*intel*"), no_adapter("*radeon*"), elsewhere],
            "the second failure keeps the first, and a repeated one is kept once"
        );
        assert_eq!(
            crate::vulkan::left_out(next.failed_drivers()).as_deref(),
            Some("*intel*,*radeon*"),
            "the run that tries every driver leaves out both that gave no adapter"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_lock_tells_a_running_instance_from_a_crashed_one() {
        let dir = state_dir("lock");
        let first = Marker::open(&dir).expect("the first instance takes the lock");
        assert!(Marker::open(&dir).is_none(), "a second instance finds it held");
        first.write();
        drop(first);
        let again = Marker::open(&dir).expect("the lock went with its holder");
        assert_eq!(
            again.record.consecutive_failed_starts, 1,
            "the first never reached running"
        );
        assert!(!again.crash_loop());
        let _ = fs::remove_dir_all(&dir);
    }
}
