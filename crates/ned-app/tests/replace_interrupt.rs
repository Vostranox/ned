// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::time::Duration;

use ned_app::headless::{ClockMode, Harness, HarnessOpts};
use ned_base::{CancelToken, PoolConfig, Prio};

mod common;

fn interrupt_search(h: &mut Harness) {
    // Keep the file search queued until the editor receives the quit.
    let services = h.core().services();
    let quit = CancelToken::quit_scoped(&services.interrupt.quit);
    let held: Vec<_> = (0..PoolConfig::small().io_workers)
        .map(|_| {
            let rt = services.rt.clone();
            services.cpu.run(Prio::Io, quit.clone(), move |token| {
                #[expect(clippy::disallowed_methods, reason = "only the pool worker waits for quit")]
                rt.block_on(async {
                    let _ = tokio::time::timeout(Duration::from_secs(5), token.cancelled()).await;
                });
            })
        })
        .collect();
    let interrupt = h.core().interrupt_key();
    h.keys(&format!("RET {interrupt}")).settle();
    drop(held);
    assert!(quit.is_cancelled(), "the quit key reached the editor");
    let messages = h.buffer("Messages");
    assert!(messages.contains("⋯ "), "the gate opened before quit: {messages}");
    assert!(!messages.contains("Searching files"), "{messages}");
}

#[test]
fn a_slow_search_of_the_files_ends_at_the_interrupt_key() {
    for command in ["Q hit RET new", "M-x dir.mark_containing RET hit"] {
        let mut h = Harness::new(HarnessOpts {
            clock: ClockMode::Real,
            files: vec![("a.txt".into(), "hit\n".into())],
            ..HarnessOpts::default()
        })
        .unwrap();
        // The configured interrupt also works when it has no quit binding.
        common::eval_lua(
            &mut h,
            "init.lua",
            r#"ned.opt.keys.interrupt_keys = { "<f7>" }"#.into(),
        )
        .unwrap();
        let dir = h.path("");
        h.update(|cx| ned_dir::buffer::open_dir(cx, &dir)).unwrap();
        h.settle();
        h.keys(command);
        interrupt_search(&mut h);
        assert!(!h.screen().contains("Query replacing"), "{}", h.screen());
        assert!(
            !h.buffer("Messages").contains("file marked"),
            "{}",
            h.buffer("Messages")
        );
    }
}
