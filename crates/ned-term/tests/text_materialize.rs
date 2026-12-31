// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "this thread waits for real programs, never on the core"
)]

mod common;

mod text {
    use std::sync::Arc;
    use std::time::Duration;

    use ned_app::headless::Harness;
    use ned_base::BufferId;
    use ned_core::buffer::external::materialize;
    use ned_display::{TermState, UiMsg};
    use ned_term::manager::{self, Placement, TermInput, TermKind, TermSpec};

    use crate::common::{LIMIT, engine, harness, name_of, open, wait_screen};

    fn fresh(h: &mut Harness, b: BufferId) -> String {
        let (text, _) = h
            .run(
                "materialize",
                move |core| async move { materialize(&core, b).await },
            )
            .expect("the read ends")
            .expect("the read succeeds");
        text.slice(0..text.len()).to_cow().into_owned()
    }

    fn numbers(text: &str) -> Vec<u32> {
        text.lines().filter_map(|l| l.trim().parse().ok()).collect()
    }

    fn send(h: &mut Harness, b: BufferId, line: &str) {
        let text = format!("{line}\n");
        h.update(|cx| manager::send(cx, b, TermInput::Text(Arc::from(text.as_str()))))
            .expect("the program reads");
    }

    fn regrid(h: &mut Harness, b: BufferId, rows: u32, fits: impl Fn(u16) -> bool) -> u16 {
        let frame = h.snapshot().frames[0].id;
        h.send(UiMsg::Resize {
            frame,
            size_px: (80 * 8, rows * 20),
            scale: 1.0,
        });
        let shared = h.update(|cx| manager::terminal(cx.editor(), b).expect("a terminal"));
        let started = std::time::Instant::now();
        while !fits(shared.size().rows) && started.elapsed() < LIMIT {
            h.settle();
            std::thread::sleep(Duration::from_millis(5));
        }
        shared.size().rows
    }

    #[test]
    fn history_pulled_back_between_two_looks_is_read_again() {
        let mut h = harness();
        if !engine(&mut h) {
            return;
        }
        let spec = TermSpec {
            name: Arc::from("regrown"),
            kind: TermKind::Command,
            argv: ned_platform::test_tools::posix_argv(&[
                "/bin/sh",
                "-c",
                "i=0; while [ $i -lt 1000 ]; do echo n$i; i=$((i+1)); done; echo printed; read x; \
                 printf '\\033[H\\033[2J'; i=0; while [ $i -lt 600 ]; do echo m$i; i=$((i+1)); done; \
                 echo after; exec sleep 60",
            ]),
            cwd: h.fixture().dir().to_path_buf(),
            env: crate::common::posix_env(),
            placement: Placement::Window,
            state: TermState::Char,
            follow: false,
        };
        let b = h.update(|cx| manager::spawn(cx, spec)).expect("a terminal");
        h.settle();
        assert!(wait_screen(&mut h, b, "printed"));
        assert!(fresh(&mut h, b).contains("\nn900\n"), "the history is read");
        let shared = h.update(|cx| manager::terminal(cx.editor(), b).expect("a terminal"));
        let rows = shared.size().rows;
        // Growing at the bottom pulls history onto the screen, where the program can erase it.
        // Shrinking hides the resize from the next read.
        let tall = regrid(&mut h, b, 400, |r| r > rows + 300);
        assert!(tall > rows + 300, "a taller grid: {tall}");
        assert!(
            shared.pulled_back() >= 300,
            "{} rows pulled back",
            shared.pulled_back()
        );
        send(&mut h, b, "go");
        assert!(wait_screen(&mut h, b, "after"));
        assert_eq!(regrid(&mut h, b, 24, |r| r == rows), rows, "the grid is back");
        let text = fresh(&mut h, b);
        let lines: Vec<&str> = text.lines().collect();
        let first_m = lines.iter().position(|l| *l == "m0").expect("m0 is read");
        let kept: Vec<String> = (0..first_m).map(|n| format!("n{n}")).collect();
        assert_eq!(
            lines[..first_m],
            kept[..],
            "the history the program did not erase"
        );
        let written: Vec<String> = (0..600).map(|n| format!("m{n}")).collect();
        assert_eq!(
            lines[first_m..first_m + 600],
            written[..],
            "the rows written where history rows came back"
        );
        assert_eq!(lines[first_m + 600], "after");
    }

    #[test]
    fn concurrent_fresh_reads_keep_the_history() {
        let mut h = harness();
        if !engine(&mut h) {
            return;
        }
        let b = open(
            &mut h,
            "readers",
            "i=1; while [ $i -le 3000 ]; do echo $i; i=$((i+1)); done; echo filled; \
             while read l; do echo got-$l; done",
        );
        assert!(wait_screen(&mut h, b, "filled"));
        fresh(&mut h, b);
        let name = name_of(&mut h, b);
        for round in 0..4 {
            send(&mut h, b, &format!("r{round}"));
            assert!(wait_screen(&mut h, b, &format!("got-r{round}")));
            // Agents and API clients can read the same terminal at once.
            let reads = h
                .run("readers", move |core| async move {
                    let reads = (0..8).map(|_| materialize(&core, b));
                    futures_util::future::join_all(reads).await
                })
                .expect("the reads end");
            for read in reads {
                read.expect("each read succeeds");
            }
            let kept = numbers(&h.buffer(&name)).len();
            assert_eq!(
                kept, 3000,
                "round {round}: every line of the history is still there"
            );
        }
    }
}
