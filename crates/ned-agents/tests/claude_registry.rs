// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "this thread waits for the CPU pool, never on the core"
)]

mod claude {
    mod registry {
        use std::path::Path;
        use std::process::Command;
        use std::time::{Duration, Instant};

        use ned_agents::claude::registry;
        use ned_agents::hub;
        use ned_app::headless::{Harness, HarnessOpts};
        use ned_base::SessionId;
        use ned_platform::watch::FsBatch;
        use serde_json::json;

        const LIMIT: Duration = Duration::from_secs(20);

        fn until<T>(h: &mut Harness, what: &str, mut f: impl FnMut(&mut Harness) -> Option<T>) -> T {
            let started = Instant::now();
            loop {
                h.settle();
                if let Some(value) = f(h) {
                    return value;
                }
                assert!(started.elapsed() < LIMIT, "never: {what}");
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        fn write(dir: &Path, pid: u32, session: &str, cwd: &Path, status: &str) {
            let entry = json!({
                "pid": pid, "sessionId": session, "cwd": cwd, "startedAt": 1_791_943_727_090_u64,
                "version": "2.1.296", "peerProtocol": 1, "kind": "interactive", "entrypoint": "cli",
                "status": status, "updatedAt": 1_791_943_737_201_u64,
            });
            std::fs::write(dir.join(format!("{pid}.json")), entry.to_string()).expect("written");
        }

        fn changed(h: &mut Harness) {
            h.update(|cx| {
                cx.services().watch.inject(FsBatch {
                    changes: Vec::new(),
                    rescan: true,
                });
            });
        }

        fn claude() -> std::process::Child {
            Command::new(ned_platform::test_tools::posix_tool("sleep"))
                .arg("60")
                .spawn()
                .expect("sleep runs")
        }

        fn registry(h: &Harness) -> std::path::PathBuf {
            let dir = h.isolation().root().join("claude").join("sessions");
            std::fs::create_dir_all(&dir).expect("the registry");
            dir
        }

        fn native(h: &mut Harness, id: &str) -> Option<SessionId> {
            h.update(|cx| hub::find_native(cx.editor(), "claude", id))
        }

        #[test]
        fn a_file_caught_half_written_keeps_its_session() {
            let mut h = Harness::new(HarnessOpts::default()).expect("a harness");
            let dir = registry(&h);
            let cwd = h.fixture().dir().to_path_buf();
            let (mut first, mut second) = (claude(), claude());
            write(&dir, first.id(), "first", &cwd, "busy");
            h.update(|cx| registry::watch(cx, dir.clone()));
            let id = until(&mut h, "the session is recorded", |h| native(h, "first"));
            std::fs::write(dir.join(format!("{}.json", first.id())), "{\"pid\":").expect("half written");
            // Seeing the second process confirms the watcher scanned the half-written file.
            write(&dir, second.id(), "second", &cwd, "idle");
            changed(&mut h);
            until(&mut h, "the next look", |h| native(h, "second"));
            assert!(
                h.update(|cx| hub::session(cx.editor(), id).is_some()),
                "the session stays"
            );
            assert_eq!(native(&mut h, "first"), Some(id));
            for process in [&mut first, &mut second] {
                let _ = process.kill();
                let _ = process.wait();
            }
        }
    }
}
