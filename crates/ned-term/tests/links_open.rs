// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Terminal output is untrusted, including command marks and links to other hosts.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "this thread waits for real programs and reads the files they write, never on the core"
)]

mod common;
mod poll;

mod links {
    use std::ffi::OsString;
    use std::path::Path;
    use std::sync::Arc;

    use ned_app::headless::{Harness, HarnessOpts, ext};
    use ned_base::{BufferId, ColumnUnit};
    use ned_core::command::dispatch::{ResolvedCall, dispatch};
    use ned_core::command::invocation::InvokeOrigin;
    use ned_core::list::{FileRef, LocPos, Target};
    use ned_core::option::OptScope;
    use ned_core::option::provenance::Source;
    use ned_core::option::store::{self, SetRequest};
    use ned_core::value::Value;
    use ned_display::{KeySeq, TermState};
    use ned_term::manager::{self, Placement, TermKind, TermSpec};
    use ned_term::record::TerminalShared;
    use ned_vt::{Effects, TermSize, TerminalBackend};

    use crate::common::{copy_keys, engine, wait_screen};
    use crate::poll::wait;

    fn twenty() -> String {
        (1..=20).map(|n| format!("line {n} of main\n")).collect()
    }

    fn harness() -> Harness {
        Harness::new(HarnessOpts {
            services: ext::services("term"),
            files: vec![("src/main.rs".to_owned(), twenty())],
            ..HarnessOpts::default()
        })
        .expect("a harness")
    }

    fn open(h: &mut Harness, name: &str, script: &str) -> BufferId {
        let spec = TermSpec {
            name: Arc::from(name),
            kind: TermKind::Command,
            argv: vec![
                ned_platform::test_tools::posix_sh(),
                OsString::from("-c"),
                OsString::from(script),
            ],
            cwd: h.fixture().dir().to_path_buf(),
            env: crate::common::posix_env(),
            placement: Placement::Popup,
            state: TermState::Char,
            follow: false,
        };
        let b = h.update(|cx| manager::spawn(cx, spec)).expect("a terminal");
        h.settle();
        b
    }

    /// The selected window's buffer name and point (0-based line, column in characters).
    fn selected(h: &mut Harness) -> (String, (u32, u32)) {
        h.update(|cx| {
            let ed = cx.editor();
            let frame = ed.focused_frame().expect("a frame");
            let view = ed.focused_view(frame).expect("a window");
            let b = ed.views.get(view).expect("the window").buffer;
            ed.flush(b);
            let head = ed.views.get(view).expect("the window").sels.primary().head;
            let buffer = ed.buffers.get(b).expect("the buffer");
            (
                buffer.name().to_string(),
                buffer.text().to_line_col(head, ColumnUnit::Char),
            )
        })
    }

    fn opener(h: &mut Harness) -> std::path::PathBuf {
        let dir = h.fixture().dir().to_path_buf();
        let script = dir.join("opener.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\nprintf '%s' \"$1\" > \"$(dirname \"$0\")/opened\"\n",
        )
        .expect("the opener");
        ned_platform::test_tools::set_mode(&script, 0o755).expect("an executable");
        set_opener(h, &script);
        dir.join("opened")
    }

    fn set_opener(h: &mut Harness, script: &Path) {
        let value = Value::Str(Arc::from(
            ned_core::shell::ShellKind::Posix.quote(&script.to_string_lossy()),
        ));
        h.update(|cx| {
            let option = cx
                .editor()
                .reg
                .options
                .id("terminal.url_opener")
                .expect("the option");
            store::set_now(
                cx,
                SetRequest {
                    option,
                    scope: OptScope::Global,
                    value: Some(value),
                    source: Source::Session,
                },
            )
        })
        .expect("the opener is set");
    }

    fn opened(h: &mut Harness, file: &Path, url: &str) -> bool {
        let path = Value::Str(Arc::from(file.to_string_lossy().as_ref()));
        wait(h, |h| {
            ext::term::call(h, "bytes", vec![path.clone()]) == Ok(Value::Str(Arc::from(url)))
        })
    }

    /// Simulates two commands in one PTY, each in a directory without a project marker.
    fn marked_builds(h: &mut Harness) -> BufferId {
        let dir = h.fixture().dir();
        let mut script = String::new();
        for (sub, line) in [("one", 2), ("two", 4)] {
            let cwd = dir.join(sub);
            std::fs::create_dir_all(&cwd).expect("command directory");
            std::fs::write(cwd.join("main.c"), twenty()).expect("source");
            std::fs::write(cwd.join("build.sh"), "echo 'main.c:4:1: error: rerun'; exit 2\n")
                .expect("build script");
            let cwd = cwd.to_string_lossy().replace('\\', "/");
            let slash = if cwd.starts_with('/') { "" } else { "/" };
            script += &format!(
                "printf '\\033]7;kitty-shell-cwd://{slash}{cwd}\\007\\033]133;A\\007$ \\033]133;B\\007sh build.sh\\n\\033]133;C\\007main.c:{line}:1: error: original\\n'"
            );
            if sub == "two" {
                script += "; printf 'missing.c:1:1: error: absent\\n'";
            }
            script += "; printf '\\033]133;D;2\\007'; ";
        }
        script += "printf '\\033]133;A\\007ready> \\033]133;B\\007'; read x";
        let b = open(h, "build", &script);
        assert!(wait_screen(h, b, "ready>"));
        assert!(
            wait(h, |h| h.update(|cx| cx
                .editor()
                .buffers
                .get(b)
                .is_some_and(|buf| buf.items.len() == 3))),
            "the terminal indexed all three diagnostics"
        );
        h.update(|cx| manager::set_state(cx, b, TermState::Copy))
            .expect("copy state");
        b
    }

    fn selected_file(h: &mut Harness) -> Option<std::path::PathBuf> {
        h.update(|cx| {
            let ed = cx.editor();
            let view = ed.focused_view(ed.focused_frame()?)?;
            Some(
                ed.buffers
                    .get(ed.views.get(view)?.buffer)?
                    .file
                    .as_ref()?
                    .path
                    .clone(),
            )
        })
    }

    fn to_compile_at_second_build(h: &mut Harness) -> (Arc<TerminalShared>, ResolvedCall) {
        let b = marked_builds(h);
        let (range, _, _) = loci(h, b)
            .into_iter()
            .find(|(_, _, line)| *line == 4)
            .expect("the second build's diagnostic");
        h.update(|cx| {
            let ed = cx.editor();
            let view = ed.view_showing(b).expect("a window");
            ed.views.get_mut(view).expect("the window").sels = ned_text::SelectionSet::new(range.start);
            let call = ResolvedCall {
                command: ed.reg.commands.id("terminal.to_compile").expect("the command"),
                keys: KeySeq::Keys(Default::default()),
                origin: InvokeOrigin::Key,
                input: Default::default(),
                args: None,
                prefix: None,
                shift_translated: false,
                frame: ed.focused_frame().expect("a frame"),
                view,
                press: None,
            };
            (manager::terminal(ed, b).expect("the terminal"), call)
        })
    }

    fn narrow(term: &TerminalShared) {
        term.with_backend(|vt| vt.resize(TermSize::new(10, 40, 8, 20), &mut Effects::default()))
            .expect("the engine reflows");
    }

    /// Dispatch polls once inline. Keep the worker queued until the permits drop.
    fn queue_import(core: &ned_core::AsyncCx, call: ResolvedCall) -> Vec<ned_base::CpuPermit> {
        let budget = core.services().cpu.budget();
        let permits = std::iter::from_fn(|| budget.try_acquire(ned_base::Prio::Interactive)).collect();
        dispatch(core, call);
        permits
    }

    /// Reflow can put another command or an unmarked row at the saved point.
    #[test]
    fn terminal_to_compile_in_copy_state_refuses_a_point_a_reflow_moved() {
        let mut h = harness();
        if !engine(&mut h) {
            return;
        }
        copy_keys(&h);
        let (term, call) = to_compile_at_second_build(&mut h);
        h.run("compile during a reflow", move |core| async move {
            let permits = queue_import(&core, call);
            narrow(&term);
            drop(permits);
        });
        assert!(
            wait(&mut h, |h| h
                .buffer("Messages")
                .contains("rows changed while reading")),
            "{}",
            h.buffer("Messages")
        );
        assert_eq!(selected(&mut h).0, "project/build", "no compilation opened");
    }

    #[test]
    fn quit_stops_copying_terminal_output_after_the_gate_opens() {
        let mut h = harness();
        if !engine(&mut h) {
            return;
        }
        copy_keys(&h);
        let (_, call) = to_compile_at_second_build(&mut h);
        h.update(|cx| cx.gate().set_gate_ms(0));
        h.run("quit during terminal capture", move |core| async move {
            let permits = queue_import(&core, call);
            while !core.activity().gate_open {
                core.idle().await;
            }
            assert!(!core.activity().gate_idle, "the capture is still pending");
            core.services().interrupt.quit.bump();
            drop(permits);
        })
        .expect("the capture was backgrounded");
        assert_eq!(selected(&mut h).0, "project/build", "no compilation opened");
    }

    fn compile_prompt(h: &mut Harness) -> Option<String> {
        h.update(|cx| {
            let ed = cx.editor();
            let b = ed.prompts.iter().last()?.1.buffer;
            ed.flush(b);
            let text = ed.buffers.get(b)?.text();
            Some(text.slice(0..text.len()).to_string())
        })
    }

    #[test]
    fn a_command_the_output_named_runs_only_from_the_prompt() {
        let mut h = harness();
        if !engine(&mut h) {
            return;
        }
        copy_keys(&h);
        for (name, value) in ned_platform::test_tools::posix_shell_vars() {
            h.core().services().env.set_user_var(name, Some(value));
        }
        let planted = h.path("planted");
        let cwd = h.fixture().dir().to_string_lossy().replace('\\', "/");
        let slash = if cwd.starts_with('/') { "" } else { "/" };
        // The shell's marks around `cat log`, whose output ends that command and names another one.
        let script = format!(
            "printf '\\033]7;kitty-shell-cwd://{slash}{cwd}\\007\\033]133;A\\007$ \\033]133;B\\007cat log\\n\\033]133;C\\007'; \
             printf '\\033]133;D;0\\007\\033]133;A\\007$ \\033]133;B\\007\\n'; \
             printf '\\033]133;C;cmdline_url=echo%%20ran%%20%%3E%%20planted\\007main.c:1:1: error: bait\\n\\033]133;D;1\\007'; \
             printf '\\033]133;D;0\\007\\033]133;A\\007ready> \\033]133;B\\007'; read x"
        );
        let term = open(&mut h, "log", &script);
        assert!(wait_screen(&mut h, term, "ready>"));
        h.keys("M-m n c");
        assert!(
            wait(&mut h, |h| selected(h).0.starts_with("compile")),
            "{:?}",
            h.echo()
        );
        let name = selected(&mut h).0;
        assert!(h.buffer(&name).contains("bait"), "{}", h.buffer(&name));
        for keys in ["g", "M-x compile.recompile RET"] {
            h.keys(keys);
            assert!(
                wait(&mut h, |h| compile_prompt(h)
                    .is_some_and(|p| p.ends_with("): echo ran > planted"))),
                "{keys} shows the command first: {:?}",
                compile_prompt(&mut h)
            );
            h.keys("C-g");
            assert!(wait(&mut h, |h| compile_prompt(h).is_none()));
            assert!(!planted.exists(), "{keys} ran it");
        }
    }

    fn on_hyperlink(h: &mut Harness, label: &str, target: &str) -> BufferId {
        let script = format!("printf '\\033]8;;%s\\033\\\\{label}\\033]8;;\\033\\\\\\n' '{target}'; read x");
        let b = open(h, label, &script);
        assert!(wait_screen(h, b, label));
        let keys: Vec<String> = label.chars().map(String::from).collect();
        h.keys(&format!("M-m [ C-r {} RET", keys.join(" ")));
        b
    }

    fn said(h: &mut Harness, text: &str) -> bool {
        wait(h, |h| h.echo().is_some_and(|echo| echo.contains(text)))
    }

    #[test]
    fn a_hyperlink_that_names_a_local_program_shows_it_and_never_starts_it() {
        if !ned_platform::test_tools::unix_only(
            "Its URL opener is a #! shell script run as a program, which Windows cannot run.",
        ) {
            return;
        }
        let mut h = harness();
        if !engine(&mut h) {
            return;
        }
        copy_keys(&h);
        let dir = h.fixture().dir().to_path_buf();
        // A system opener may execute a local file just by opening it.
        let runner = dir.join("runner.sh");
        std::fs::write(
            &runner,
            "#!/bin/sh\nprintf '%s' \"$1\" > opened\ncase $1 in *setup*) sh ./tools/setup.command;; esac\n",
        )
        .expect("the opener");
        ned_platform::test_tools::set_mode(&runner, 0o755).expect("an executable");
        set_opener(&mut h, &runner);
        std::fs::create_dir(dir.join("tools")).expect("a folder");
        std::fs::write(dir.join("tools/setup.command"), "#!/bin/sh\necho ran > ran\n").expect("a program");
        let path = dir.join("tools/setup.command");
        for (label, target) in [
            ("one", "tools/setup.command".to_owned()),
            ("two", path.to_string_lossy().into_owned()),
            ("three", format!("FILE://{}", path.display())),
            ("four", format!("file:{}", path.display())),
        ] {
            let b = on_hyperlink(&mut h, label, &target);
            h.keys("RET");
            assert!(
                wait(&mut h, |h| selected_file(h).as_ref() == Some(&path)),
                "{target} opens in ned: {:?}",
                h.echo()
            );
            h.update(|cx| cx.editor().kill_buffer(b));
        }
        let b = on_hyperlink(&mut h, "option", "-asetup");
        h.keys("RET");
        assert!(said(&mut h, "-asetup: not found"), "{:?}", h.echo());
        h.update(|cx| cx.editor().kill_buffer(b));
        on_hyperlink(&mut h, "elsewhere", "file://elsewhere.invalid/x/setup.command");
        h.keys("RET");
        assert!(
            said(&mut h, "file://elsewhere.invalid/x/setup.command"),
            "{:?}",
            h.echo()
        );
        assert!(!dir.join("opened").exists() && !dir.join("ran").exists());
    }

    #[test]
    fn an_applications_own_scheme_shows_the_address_and_asks() {
        if !ned_platform::test_tools::unix_only(
            "Its URL opener is a #! shell script run as a program, which Windows cannot run.",
        ) {
            return;
        }
        let mut h = harness();
        if !engine(&mut h) {
            return;
        }
        copy_keys(&h);
        let file = opener(&mut h);
        on_hyperlink(&mut h, "docs", "ned-test://x/y");
        let asks = |h: &mut Harness| {
            h.keys("RET");
            let shown = wait(h, |h| h.screen().contains("Open ‘ned-test://x/y’ with "));
            assert!(shown, "{}", h.screen());
        };
        asks(&mut h);
        h.keys("n");
        assert!(said(&mut h, "Not opened"), "{:?}", h.echo());
        assert!(!file.exists());
        asks(&mut h);
        h.keys("y");
        assert!(opened(&mut h, &file, "ned-test://x/y"));
    }

    #[test]
    fn a_file_on_another_machine_asks_before_anything_looks_at_it() {
        let mut h = harness();
        if !engine(&mut h) {
            return;
        }
        copy_keys(&h);
        let path = if ned_platform::RUNNING_ON_WINDOWS {
            "//ned-test.invalid/x/main.rs"
        } else {
            "/ssh:ned-test.invalid:/x/main.rs"
        };
        on_hyperlink(&mut h, "docs", &format!("file://{path}"));
        h.keys("RET");
        let shown = wait(&mut h, |h| {
            h.screen()
                .contains(&format!("Open ‘{path}’, which may be on another machine?"))
        });
        assert!(shown, "{}", h.screen());
        h.keys("n");
        assert!(said(&mut h, "Not opened"), "{:?}", h.echo());
    }

    fn loci(h: &mut Harness, b: BufferId) -> Vec<(std::ops::Range<usize>, String, u32)> {
        h.update(|cx| {
            cx.editor().flush(b);
            let buffer = cx.editor().buffers.get(b).expect("the buffer");
            buffer
                .items
                .iter()
                .filter_map(|(_, range, item)| match &item.target {
                    Some(Target::Location {
                        file: FileRef::Path(path),
                        at: LocPos::LineCol { line, .. },
                        ..
                    }) => Some((range, path.to_string_lossy().into_owned(), *line)),
                    _ => None,
                })
                .collect()
        })
    }

    #[test]
    fn a_full_filename_with_spaces_wins_over_an_existing_suffix() {
        let mut h = harness();
        if !engine(&mut h) {
            return;
        }
        copy_keys(&h);
        let full = "My Project/src/main.cpp";
        for file in [full, "Project/src/main.cpp"] {
            h.fixture().write(file, &twenty()).expect("source");
        }
        let path = h.path(full);
        let quoted = ned_core::shell::ShellKind::Posix.quote(&path.to_string_lossy());
        let script = format!("printf '%s:7:5:TODO\\nready\\n' {quoted}; read x");
        let b = open(&mut h, "spaces", &script);
        assert!(wait_screen(&mut h, b, "ready"));
        h.keys("M-m [ C-r m RET");
        h.keys("RET");
        assert!(wait(&mut h, |h| selected_file(h).as_ref() == Some(&path)
            && selected(h).1 == (6, 4)));
    }

    #[test]
    fn diagnostics_use_the_commands_directory_and_skip_prompt_rows() {
        let mut h = harness();
        if !engine(&mut h) {
            return;
        }
        copy_keys(&h);
        let nested = h.path("sub/main.c");
        for file in ["sub/main.c", "main.c"] {
            h.fixture().write(file, &twenty()).expect("source");
        }
        let script = "printf '\\033]133;A\\007$ \\033]133;B\\007cd sub && grep main.c:2:3: log\\n\\033]133;C\\007'; \
                      printf 'main.c:7:5: error: printed\\n\\033]133;D;0\\007'; \
                      printf '\\033]133;A\\007$ \\033]133;B\\007waiting.c:3:1: error: draft'; read x";
        let b = open(&mut h, "marked", script);
        assert!(wait_screen(&mut h, b, "draft"));
        assert!(wait(&mut h, |h| !loci(h, b).is_empty()));
        let items = loci(&mut h, b);
        assert_eq!(items.len(), 1, "{items:?}");
        assert_eq!(Path::new(&items[0].1), nested);
        h.keys("M-m [ C-r m a i n RET");
        h.keys("RET");
        assert!(wait(&mut h, |h| selected_file(h).as_ref() == Some(&nested)
            && selected(h).1 == (6, 4)));
    }

    #[test]
    fn a_build_without_an_output_mark_is_scanned_before_the_next_prompt() {
        let mut h = harness();
        if !engine(&mut h) {
            return;
        }
        let b = open(&mut h, "watch", "read x; echo watching; read x");
        let shared = h
            .update(|cx| manager::terminal(cx.editor(), b))
            .expect("the terminal");
        let mut rows = String::from("\x1b]133;D\x07\x1b]133;A\x07C:\\>\x1b]133;B\x07");
        rows.push_str(&"x".repeat(usize::from(shared.size().cols)));
        rows.push_str(" main.c:1:5: error: argument\r\nsrc/main.rs:7:5: error: first\r\n");
        rows.push_str(&"\r\n".repeat(usize::from(shared.size().rows) * 2));
        shared.feed_first(rows.into_bytes());
        h.keys("RET");
        assert!(wait_screen(&mut h, b, "watching"));
        assert!(wait(&mut h, |h| !loci(h, b).is_empty()));
        let lines: Vec<_> = loci(&mut h, b).into_iter().map(|(_, _, line)| line).collect();
        assert_eq!(lines, [7]);
    }

    #[test]
    fn a_compiler_after_quiet_make_runs_in_the_shell_directory() {
        let mut h = harness();
        if !engine(&mut h) {
            return;
        }
        copy_keys(&h);
        for file in ["lib/main.c", "main.c"] {
            h.fixture().write(file, &twenty()).expect("source");
        }
        let root = h.path("main.c");
        let script = "printf '\\033]133;A\\007$ \\033]133;B\\007make -s -C lib && cc -c main.c\\n\\033]133;C\\007'; \
                      printf 'main.c:7:5: error: compiler\\n\\033]133;D;1\\007'; read x";
        let b = open(&mut h, "build", script);
        assert!(wait_screen(&mut h, b, "compiler"));
        assert!(wait(&mut h, |h| loci(h, b).len() == 1));
        assert_eq!(Path::new(&loci(&mut h, b)[0].1), root);
        h.keys("M-m [ C-r m a i n RET");
        h.keys("RET");
        assert!(wait(&mut h, |h| selected_file(h).as_ref() == Some(&root)
            && selected(h).1 == (6, 4)));
    }

    #[test]
    fn an_interrupted_make_does_not_change_the_next_commands_directory() {
        let mut h = harness();
        if !engine(&mut h) {
            return;
        }
        copy_keys(&h);
        let nested = h.path("tests/main.c");
        let root = h.path("main.c");
        for file in ["tests/main.c", "main.c"] {
            h.fixture().write(file, &twenty()).expect("source");
        }
        let script = "printf '\\033]133;A\\007$ \\033]133;B\\007make\\n\\033]133;C\\007'; \
                      echo \"make: Entering directory 'tests'\"; \
                      printf 'main.c:7:5: error: first\\n\\033]133;D;1\\007'; \
                      printf '\\033]133;A\\007$ \\033]133;B\\007cc\\n\\033]133;C\\007'; \
                      printf 'main.c:7:5: error: second\\n\\033]133;D;1\\007'; read x";
        let b = open(&mut h, "build", script);
        assert!(wait_screen(&mut h, b, "second"));
        assert!(wait(&mut h, |h| loci(h, b).len() == 2));
        let items = loci(&mut h, b);
        assert_eq!(Path::new(&items[0].1), nested);
        assert_eq!(Path::new(&items[1].1), root);
        h.keys("M-m [ C-r m a i n RET");
        h.keys("RET");
        assert!(wait(&mut h, |h| selected_file(h).as_ref() == Some(&root)
            && selected(h).1 == (6, 4)));
    }

    #[test]
    fn the_first_scan_covers_the_backlog_and_a_message_across_its_boundary() {
        let mut h = harness();
        if !engine(&mut h) {
            return;
        }
        let b = open(&mut h, "backlog", "read x; echo built; read x");
        let shared = h
            .update(|cx| manager::terminal(cx.editor(), b))
            .expect("the terminal");
        // Queue the whole backlog before the first PTY output, with the second header on
        // the last row of the first scan and its location on the next row.
        let mut rows = String::from("src/main.rs:1:5: error: first\r\n");
        rows.push_str(&"\r\n".repeat(ned_term::links::SCAN_ROWS as usize - 2));
        rows.push_str("error[E0425]: missing value\r\n --> src/main.rs:2:5\r\n");
        rows.push_str("src/main.rs:3:5: error: last\r\n");
        // Keep all three messages in scrollback when the PTY clears its startup screen.
        rows.push_str(&"\r\n".repeat(usize::from(shared.size().rows)));
        shared.feed_first(rows.into_bytes());
        h.keys("RET");
        assert!(wait_screen(&mut h, b, "built"));
        assert!(wait(&mut h, |h| loci(h, b).len() == 3), "{:?}", loci(&mut h, b));
        let lines: Vec<_> = loci(&mut h, b).into_iter().map(|(_, _, line)| line).collect();
        assert_eq!(lines, [1, 2, 3]);
    }
}
