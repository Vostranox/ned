// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod dist {
    use std::process::{Command, Output};

    fn xtask(args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_xtask"))
            .args(args)
            .output()
            .expect("xtask runs")
    }

    #[test]
    fn a_tag_that_names_another_version_stops_the_release() {
        let out = xtask(&["dist", "--tag", "v0.0.0-not-this"]);
        assert_eq!(out.status.code(), Some(1));
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("the tag `v0.0.0-not-this` does not name the workspace version"),
            "{err}"
        );
    }

    #[test]
    fn app_needs_the_dist_lock_before_it_can_build() {
        if !ned_platform::RUNNING_ON_MACOS {
            return;
        }
        let target = ned_platform::test_tools::Scratch::new("app-lock").expect("scratch target");
        std::fs::create_dir_all(target.join("xtask/dist.lock")).expect("block the lock file");
        let out = Command::new(env!("CARGO_BIN_EXE_xtask"))
            .arg("app")
            .env("CARGO_TARGET_DIR", target.as_os_str())
            .env("CARGO", target.join("no-cargo"))
            .output()
            .expect("xtask runs");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success() && err.contains("dist.lock"), "{err}");
    }
}
