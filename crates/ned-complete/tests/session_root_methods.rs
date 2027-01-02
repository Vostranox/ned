// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod root_methods {
    use std::cell::Cell;
    use std::ffi::OsString;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::Duration;

    use futures_util::future::BoxFuture;
    use ned_app::assemble::ServiceOverrides;
    use ned_app::headless::{Harness, HarnessOpts};
    use ned_core::value::Value;
    use ned_lua::Vm;
    use ned_platform::RUNNING_ON_WINDOWS;
    use ned_platform::fs::ssh::{self, Hop, Method, Program, Reach};
    use ned_platform::fs::{Bytes, DirEntry, FileKind, SaveRequest, SavedFile, Stat, Vfs};

    const WAIT: Duration = Duration::from_secs(10);

    struct RootVfs {
        inner: Arc<dyn Vfs>,
        extra: Option<&'static str>,
    }

    impl Vfs for RootVfs {
        fn read(&self, p: &Path) -> BoxFuture<'_, io::Result<Bytes>> {
            self.inner.read(p)
        }

        fn stat(&self, p: &Path) -> BoxFuture<'_, io::Result<Stat>> {
            self.inner.stat(p)
        }

        fn canonicalize(&self, p: &Path) -> BoxFuture<'_, io::Result<PathBuf>> {
            self.inner.canonicalize(p)
        }

        fn list_dir(&self, p: &Path) -> BoxFuture<'_, io::Result<Vec<DirEntry>>> {
            let extra = self.extra.filter(|_| p.parent().is_none());
            let path = p.to_path_buf();
            Box::pin(async move {
                let mut entries = self.inner.list_dir(&path).await?;
                if let Some(name) = extra {
                    entries.push(DirEntry {
                        name: OsString::from(name),
                        stat: Stat {
                            kind: FileKind::Dir,
                            ..Stat::default()
                        },
                        link_target: None,
                    });
                }
                Ok(entries)
            })
        }

        fn save(&self, p: &Path, data: Bytes, request: &SaveRequest) -> BoxFuture<'_, io::Result<SavedFile>> {
            self.inner.save(p, data, request)
        }
    }

    thread_local! {
        static LISTED: Cell<bool> = const { Cell::new(false) };
    }

    fn fake_distros() -> BoxFuture<'static, std::io::Result<Vec<String>>> {
        Box::pin(async {
            LISTED.set(true);
            Ok(vec![
                "Fakedistro".to_owned(),
                "Hiddendistro".to_owned(),
                "Otherdistro".to_owned(),
            ])
        })
    }

    fn local_shell(_: &Hop, line: &str) -> Vec<OsString> {
        ["/bin/sh", "-c", line].map(OsString::from).to_vec()
    }

    static FAKE_WSL: Program = Program {
        argv: local_shell,
        env: &[],
        hosts: fake_distros,
    };

    fn harness(extra: Option<&'static str>) -> Harness {
        LISTED.set(false);
        ssh::register_method(Method {
            name: ned_platform::remote::wsl::WSL,
            reach: Reach::Program(&FAKE_WSL),
            default_user: None,
        });
        let mut h = Harness::new(HarnessOpts {
            cols: 100,
            rows: 30,
            files: vec![("alpha.txt".to_owned(), "x\n".to_owned())],
            services: ServiceOverrides {
                vfs: Some(Arc::new(move |inner| {
                    Arc::new(RootVfs { inner, extra }) as Arc<dyn Vfs>
                })),
                ..ServiceOverrides::default()
            },
            ..HarnessOpts::default()
        })
        .expect("the harness starts");
        eval(
            &mut h,
            r#"ned.command.define("test.ask", {
                 doc = "Ask for a file.",
                 run = function(cx) cx.buffer:insert("<" .. tostring(ned.prompt.file{prompt = "File: "}) .. ">") end,
               })
               ned.keymap.set("global", "<f5>", "test.ask")
               ned.opt.wsl.hidden_distros = { "HIDDENDISTRO" }"#,
        );
        h
    }

    fn eval(h: &mut Harness, code: &str) -> Value {
        let source = code.to_owned();
        h.run("test.lua", move |core| async move {
            let vm = Vm::of(&core).expect("the editor has a VM");
            vm.eval(&core, "test.lua", &source)
        })
        .expect("the evaluation ran")
        .unwrap_or_else(|err| panic!("{code}: {err}"))
    }

    #[test]
    fn a_wsl_home_visit_belongs_to_the_expanded_project() {
        if !ned_platform::test_tools::unix_only("the fake distribution runs a local POSIX shell") {
            return;
        }
        let mut h = harness(None);
        h.fixture().write("repo/.project", "").expect("marker");
        h.fixture().write("repo/sub/a.txt", "line").expect("file");
        let home = h.path("");
        eval(
            &mut h,
            &format!(
                r#"ned.env.set("HOME", {:?})
            ned.opt.modeline.path = "project""#,
                home.to_string_lossy()
            ),
        );
        let file = "/wsl:Fakedistro:~/repo/sub/a.txt";
        let root = PathBuf::from(format!("/wsl:Fakedistro:{}", h.path("repo").display()));
        h.keys("M-x file.find RET").type_text(file).keys("RET");
        h.wait_for(
            |h| {
                h.core()
                    .read(|r| {
                        ned_core::project::root::cached_root(
                            r.editor(),
                            Path::new(file).parent().expect("dir"),
                        )
                        .flatten()
                        .is_some_and(|p| p.dir == root)
                    })
                    .unwrap_or(false)
            },
            WAIT,
        )
        .expect("the expanded root");
        h.settle();
        let line = eval(&mut h, "return ned.modeline.format()");
        assert!(
            line.as_str()
                .is_some_and(|s| s.contains("repo/sub/a.txt") && !s.contains("~/")),
            "{line:?}"
        );
        h.update(|cx| {
            let ed = cx.editor();
            let view = ed.focused_view(ed.focused_frame().expect("frame")).expect("view");
            let id = ed.views[view].buffer;
            use ned_core::project::links::{Member, Members};
            assert_eq!(Members::of(ed, &root).member(id), Some(Member::Own));
        });
    }

    fn set_layout(h: &mut Harness, layout: &str) {
        eval(h, &format!("ned.opt.prompt.layout = {layout:?}"));
    }

    fn input(h: &mut Harness) -> Value {
        eval(h, "local s = ned.picker.session() return s and s.input or ''")
    }

    /// Wait for the listing so the distributions appear before the first connection message.
    fn open(h: &mut Harness) {
        h.keys("<f5>");
        h.wait_for(|_| LISTED.get(), WAIT)
            .expect("the prompt lists the distributions before the prefix is typed");
    }

    fn wait_shown(h: &mut Harness, text: &str, what: &str) {
        h.wait_for(|h| h.screen().contains(text), WAIT)
            .unwrap_or_else(|_| panic!("{what}: {text}\n{}", h.screen()));
    }

    const LAYOUTS: [&str; 3] = ["inline", "list", "float"];

    #[test]
    fn a_late_connection_notice_does_not_cover_the_next_file_prompt() {
        let mut h = harness(None);
        set_layout(&mut h, "inline");
        open(&mut h);
        h.type_text("/wsl");
        wait_shown(&mut h, "wsl:", "the method");
        let notify = ned_core::files::remote::events(h.core().services().core.clone());
        notify(ssh::ConnectionEvent {
            host: "Fakedistro".into(),
            kind: ssh::ConnectionEventKind::Opening,
        });
        h.wait_for(
            |h| h.buffer("Messages").contains("Connecting to Fakedistro"),
            WAIT,
        )
        .expect("the connection notice is logged");
        assert!(h.screen().contains("wsl:"), "{}", h.screen());
    }

    #[test]
    fn a_method_completes_to_its_hosts_without_the_hidden_ones() {
        let mut h = harness(None);
        for layout in LAYOUTS {
            for key in ["TAB", "RET"] {
                set_layout(&mut h, layout);
                open(&mut h);
                h.type_text("/wsl");
                wait_shown(&mut h, "wsl:", layout);
                h.record_screens();
                h.keys(key);
                assert_eq!(input(&mut h), Value::from("/wsl:"), "{layout} {key}: the method");
                wait_shown(
                    &mut h,
                    "Fakedistro:",
                    &format!("{layout} {key}: the distributions"),
                );
                for frame in h.screens() {
                    assert!(
                        !frame.contains("Hiddendistro"),
                        "{layout} {key}: a hidden distribution shown\n{frame}"
                    );
                }
                h.keys("C-g");
            }
            if !RUNNING_ON_WINDOWS {
                set_layout(&mut h, layout);
                open(&mut h);
                h.type_text("/ss");
                wait_shown(&mut h, "ssh:", layout);
                h.keys("TAB");
                assert_eq!(input(&mut h), Value::from("/ssh:"), "{layout}: ssh's method");
                h.keys("C-g");
            }
        }
    }

    #[test]
    fn a_drive_root_offers_no_method_and_the_shares_hide_too() {
        if !RUNNING_ON_WINDOWS {
            return;
        }
        let mut h = harness(Some("wsl"));
        let drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".to_owned());
        for layout in ["list", "float"] {
            set_layout(&mut h, layout);
            open(&mut h);
            h.type_text(&format!("{drive}/"));
            wait_shown(&mut h, "wsl/", layout);
            assert!(
                !h.screen().contains("wsl:"),
                "{layout}: no method at {drive}/\n{}",
                h.screen()
            );
            h.keys("C-g");
            for share in ["//wsl.localhost/", r"\\wsl$\"] {
                open(&mut h);
                // The second separator must hide the root rows immediately, even while loading the share.
                let (first, rest) = share.split_at(1);
                h.type_text(first);
                wait_shown(&mut h, "wsl/", &format!("{layout} {first}"));
                h.record_screens();
                h.type_text(&rest[..1]);
                wait_shown(&mut h, "wsl.localhost/", &format!("{layout} {share} servers"));
                for frame in h.screens().iter().filter(|frame| frame.contains(&share[..2])) {
                    assert!(
                        !frame.contains("wsl:") && !frame.contains("wsl/"),
                        "{layout} {share}: the root's rows shown at the share's start\n{frame}"
                    );
                }
                let (server, separator) = rest.split_at(rest.len() - 1);
                h.type_text(&server[1..]);
                h.record_screens();
                h.type_text(separator);
                wait_shown(&mut h, "Fakedistro/", &format!("{layout} {share}"));
                for frame in h.screens() {
                    assert!(
                        !frame.contains("Hiddendistro"),
                        "{layout} {share}: a hidden distribution shown\n{frame}"
                    );
                }
                h.keys("C-g");
            }
        }
    }
}
