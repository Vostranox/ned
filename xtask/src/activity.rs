// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The benchmarks raise the load average themselves, so measure competing work by CPU time.
//! Battery power can throttle the CPU and distort absolute timings.

use std::fs;
use std::path::Path;
use std::sync::OnceLock;
use std::thread;
use std::time::Duration;

use ned_platform::machine_load::{self, Descendants};

pub const LOAD_SAMPLE: Duration = Duration::from_secs(5);

pub fn on_battery() -> bool {
    if let Some(battery) = machine_load::on_battery() {
        return battery;
    }
    let Ok(supplies) = fs::read_dir("/sys/class/power_supply") else {
        return false;
    };
    supplies
        .filter_map(Result::ok)
        .any(|supply| discharging(&supply.path()))
}

fn discharging(dir: &Path) -> bool {
    let read = |name: &str| fs::read_to_string(dir.join(name)).unwrap_or_default();
    read("type").trim() == "Battery" && read("status").trim() == "Discharging"
}

/// Windows and macOS wait for `LOAD_SAMPLE` and report the average number of busy CPUs.
pub fn load_average() -> Option<(f64, &'static str)> {
    let loadavg = fs::read_to_string("/proc/loadavg")
        .ok()
        .and_then(|text| text.split_whitespace().next()?.parse().ok());
    if let Some(load) = loadavg {
        return Some((load, "the load average"));
    }
    let before = machine_load::machine_times()?;
    thread::sleep(LOAD_SAMPLE);
    let after = machine_load::machine_times()?;
    let elapsed = after.total.saturating_sub(before.total);
    if elapsed == 0 {
        return None;
    }
    let busy = after.busy.saturating_sub(before.busy) as f64 * after.cpus as f64 / elapsed as f64;
    Some((busy, "the CPUs kept busy"))
}

/// CPU time counters at one moment, in clock ticks (Linux and macOS) or 100 ns units (Windows).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CpuTimes {
    busy: u64,
    total: u64,
    cpus: u64,
    /// Includes children we have waited for, or the whole job on Windows.
    own: u64,
}

impl CpuTimes {
    /// On Windows the first reading puts xtask in its job. Take it before starting the benches.
    pub fn now() -> Option<CpuTimes> {
        if let (Ok(machine), Ok(own)) = (
            fs::read_to_string("/proc/stat"),
            fs::read_to_string("/proc/self/stat"),
        ) {
            return parse(&machine, &own);
        }
        static JOB: OnceLock<Option<Descendants>> = OnceLock::new();
        let own = JOB
            .get_or_init(|| Descendants::join().ok())
            .as_ref()?
            .cpu_time()?;
        let machine = machine_load::machine_times()?;
        Some(CpuTimes {
            busy: machine.busy,
            total: machine.total,
            cpus: machine.cpus.max(1),
            own,
        })
    }

    /// Average CPUs kept busy by other processes. Linux and macOS count children only
    /// after xtask waits for them, so take both readings while none runs.
    pub fn others_since(&self, earlier: &CpuTimes) -> f64 {
        let elapsed = self.total.saturating_sub(earlier.total);
        if elapsed == 0 {
            return 0.0;
        }
        let busy = self.busy.saturating_sub(earlier.busy);
        let own = self.own.saturating_sub(earlier.own);
        busy.saturating_sub(own) as f64 * self.cpus as f64 / elapsed as f64
    }
}

fn parse(machine: &str, own: &str) -> Option<CpuTimes> {
    let mut lines = machine.lines();
    let ticks: Vec<u64> = lines
        .next()?
        .strip_prefix("cpu ")?
        .split_whitespace()
        .map(|field| field.parse().ok())
        .collect::<Option<_>>()?;
    // The guest fields that may follow are already part of user and nice.
    let [user, nice, system, idle, iowait, irq, softirq, steal] = ticks.get(..8)?.try_into().ok()?;
    let cpus = lines.filter(|line| line.starts_with("cpu")).count() as u64;
    // The command may contain spaces and parentheses. After its last `)` come fields 3 onward.
    // Fields 14–17 are utime, stime, cutime and cstime.
    let fields: Vec<&str> = own.rsplit_once(')')?.1.split_whitespace().collect();
    let own = fields
        .get(11..15)?
        .iter()
        .map(|field| field.parse::<u64>().ok())
        .sum::<Option<u64>>()?;
    let busy = user + nice + system + irq + softirq + steal;
    Some(CpuTimes {
        busy,
        total: busy + idle + iowait,
        cpus: cpus.max(1),
        own,
    })
}
