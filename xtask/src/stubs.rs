// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Generate LuaLS stubs in `runtime/lua/meta/` from an assembled headless editor.

use anyhow::Result;

use crate::args::Args;
use crate::cargo::Build;
use crate::isolated::Isolation;
use crate::repo::Repo;
use crate::report::Status;

const TEST: [&str; 5] = ["test", "-p", "ned-lua", "--test", "api_runtime_stubs"];

pub fn run(repo: &Repo, mut args: Args) -> Result<Status> {
    let check = args.flag("check");
    args.finish()?;
    let isolation = Isolation::new(repo)?;
    let mut build = Build::new(repo, TEST)?;
    if check {
        build
            .command()
            .env_remove("NED_BLESS")
            .env("NED_STUBS_CHECK", "1");
    } else {
        build.command().env("NED_BLESS", "1");
    }
    isolation.apply(build.command());
    let passed = build.succeeds()?;
    let what = if check { "stubs --check" } else { "stubs" };
    println!("{what}: {}", if passed { "ok" } else { "failed" });
    Ok(Status::from_success(passed))
}
