// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The terminal commands use a stand-in for `wsl.exe`. Each test needs its own process.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod common;

use std::sync::Arc;

use ned_app::headless::Harness;
use ned_core::option::OptScope;
use ned_core::value::Value;
use ned_platform::remote::wsl;
use ned_platform::test_tools::{FakeWsl, in_own_process};

use common::{LIMIT, harness};

/// These tests supply their own Windows launcher on every host.
fn wsl_harness() -> Harness {
    let mut h = harness();
    h.update(|cx| {
        let commands = &mut cx.editor().reg.commands;
        let id = commands.id("terminal.new_wsl").expect("the WSL command");
        commands.get_mut(id).expect("registered").unavailable = None;
    });
    h
}

#[test]
fn async_shell_announces_a_lookup_at_once_and_stops_it_on_quit() {
    const NAME: &str = "async_shell_announces_a_lookup_at_once_and_stops_it_on_quit";
    in_own_process(NAME, || {
        let hung = FakeWsl::hanging("wsl-shell").expect("a stand-in");
        let mut h = harness();
        h.run("shell", |core| async move {
            let vm = ned_lua::Vm::of(&core).expect("a VM");
            let source = r#"ned.spawn(function()
                local spec = { command = "wsl pwd", cwd = "/wsl:ned-test-none:/work" }
                ned.command.run("shell.async_run", { spec })
            end)"#;
            vm.eval(&core, "shell.lua", source).map(drop)
        })
        .expect("the evaluation ends")
        .expect("the command starts");
        h.wait_for(|_| hung.is_running(), LIMIT).expect("wsl.exe runs");
        let echo = h.echo().unwrap_or_default();
        assert!(echo.contains("Checking WSL distributions"), "{echo:?}");
        h.interrupt();
        h.wait_for(|_| !hung.is_running(), LIMIT)
            .expect("quit stops wsl.exe");
        assert!(h.update(|cx| ned_term::manager::buffers(cx.editor()).is_empty()));
    });
}

#[test]
fn new_wsl_shares_a_hanging_listing_until_the_last_waiter_leaves() {
    let hung = FakeWsl::hanging("wsl-hung").expect("a stand-in");
    let mut h = wsl_harness();
    let new_wsl = "M-x terminal.new_wsl RET";

    let mut others: Vec<_> = (0..2)
        .map(|_| h.services_runtime().spawn(wsl::distros()))
        .collect();
    h.wait_for(|_| hung.is_running(), LIMIT).expect("wsl.exe runs");
    for _ in 0..2 {
        h.keys(new_wsl);
        let echo = h.echo().unwrap_or_default();
        assert!(echo.contains("Checking WSL distributions"), "{echo:?}");
        h.interrupt();
        assert!(hung.is_running(), "the others still wait");
    }
    others.pop().expect("a waiter").abort();
    h.settle();
    assert!(hung.is_running(), "one still waits");
    assert_eq!(hung.runs(), 1, "one wsl.exe for all of them");
    others.pop().expect("a waiter").abort();
    h.wait_for(|_| !hung.is_running(), LIMIT)
        .expect("the last one ends wsl.exe and what it started");

    h.keys(new_wsl);
    h.wait_for(|_| hung.is_running(), LIMIT)
        .expect("a new wsl.exe runs");
    h.interrupt();
    h.wait_for(|_| !hung.is_running(), LIMIT)
        .expect("quitting ends it");
    assert_eq!(hung.runs(), 2);
}

#[test]
fn failed_discovery_can_retry_and_use_only_visible_cached_names() {
    const NAME: &str = "failed_discovery_can_retry_and_use_only_visible_cached_names";
    in_own_process(NAME, || {
        let failed = FakeWsl::failing("wsl-offline").expect("a stand-in");
        let mut h = wsl_harness();
        let new_wsl = "M-x terminal.new_wsl RET";
        let offline = |h: &Harness| h.echo().is_some_and(|s| s.contains("WSL offline"));
        let choice = |h: &Harness| h.screen().contains("WSL distribution (default Debian)");
        h.keys(new_wsl);
        h.wait_for(offline, LIMIT).expect("the error reaches the user");
        assert_eq!(failed.runs(), 1);

        let good = FakeWsl::listing("wsl-back", &["Debian"]).expect("a stand-in");
        h.keys(new_wsl);
        h.wait_for(choice, LIMIT).expect("a retry succeeds");
        h.interrupt();
        assert_eq!(good.runs(), 1);

        let failed = FakeWsl::failing("wsl-offline-again").expect("a stand-in");
        h.keys(new_wsl);
        h.wait_for(choice, LIMIT).expect("the last list still works");
        h.interrupt();
        hide_all(&mut h);
        h.keys(new_wsl);
        h.wait_for(offline, LIMIT).expect("the cached name is now hidden");
        assert!(!choice(&h));
        assert_eq!(failed.runs(), 2);
    });
}

fn hide_all(h: &mut Harness) {
    h.run("hide", |core| async move {
        let option = core.read(|r| r.editor().reg.options.id("wsl.hidden_distros"));
        let names = ["docker-desktop", "debian"].map(|name| Value::Str(Arc::from(name)));
        let option = option.expect("the editor is free").expect("the option");
        let hidden = Value::List(names.into_iter().collect());
        core.set_option(option, OptScope::Global, hidden).await
    })
    .expect("set at once")
    .expect("a valid value");
}
