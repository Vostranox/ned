// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Select the cached Vulkan driver before starting threads to avoid probing every driver.
//! Keep the filters out of child processes, including a restarted server.

use std::env;

use ned_platform::env::set_for_itself;

use crate::marker::FailedDriver;

pub const SELECT: &str = "VK_LOADER_DRIVERS_SELECT";
pub const DISABLE: &str = "VK_LOADER_DRIVERS_DISABLE";

/// Ignore the cache on retry to prevent a restart loop.
pub const RETRY: &str = "NED_VK_RETRY";

const USER_CHOICES: &[&str] = &[SELECT, DISABLE, "VK_DRIVER_FILES", "VK_ICD_FILENAMES"];

/// Map Vulkan `driverName` prefixes to manifest globs. Mesa's ANV and HASVK report the same name.
const DRIVERS: &[(&str, &str)] = &[
    ("Intel open-source Mesa driver", "*intel*"),
    ("radv", "*radeon*"),
    ("NVIDIA", "*nvidia*"),
    ("NVK", "*nouveau*"),
    ("llvmpipe", "*lvp*"),
    ("Turnip Adreno", "*freedreno*"),
    ("V3DV", "*broadcom*"),
    ("panvk", "*panfrost*"),
    ("Honeykrisp", "*asahi*"),
    ("Venus", "*virtio*"),
];

pub fn manifest_glob(driver: &str) -> Option<&'static str> {
    DRIVERS
        .iter()
        .find(|(name, _)| driver.starts_with(name))
        .map(|(_, glob)| *glob)
}

pub fn user_chose_drivers() -> bool {
    USER_CHOICES.iter().any(|name| env::var_os(name).is_some())
}

pub fn retrying() -> bool {
    env::var_os(RETRY).is_some()
}

/// Returns `false` if another thread might read the environment during the change.
pub fn select(glob: &str) -> bool {
    set_for_itself(SELECT, glob).is_ok()
}

/// Exclude only drivers that gave no adapter. A driver that chose the wrong GPU still works.
pub fn left_out(failed: &[FailedDriver]) -> Option<String> {
    let globs: Vec<&str> = failed
        .iter()
        .filter(|f| f.no_adapter)
        .map(|f| f.glob.as_str())
        .collect();
    (!globs.is_empty()).then(|| globs.join(","))
}

pub fn disable(globs: &str) -> bool {
    set_for_itself(DISABLE, globs).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_driver_is_never_selected_once_other_threads_run() {
        // The test harness runs this test on a thread of its own.
        let before = env::var_os(SELECT);
        assert!(!select("*nonexistent*"));
        assert_eq!(env::var_os(SELECT), before);
    }
}
