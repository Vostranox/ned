// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use futures_util::future::BoxFuture;
use ned_app::headless::{Harness, HarnessOpts, ext};
use ned_base::BufferId;
use ned_compile::buffer::{self, COMPILATION_MODE, OutputSpec};
use ned_compile::request::CompileRequest;
use ned_compile::{run, worker};
use ned_core::command::lossage::{self, Typed};
use ned_core::edit::{Caps, Origin};
use ned_core::files::visit::abbreviate;
use ned_core::option::OptScope;
use ned_core::prompt;
use ned_core::redisplay::modeline::ModeLineProcess;
use ned_core::session::{record, restore};
use ned_core::term::{CommandOutput, ImportCommandOutput};
use ned_core::value::Value;
use ned_display::Key;
use ned_platform::fs::{Bytes, DirEntry, SaveRequest, SavedFile, Stat, Vfs};

const BUFFER: &str = "compile";

const LIMIT: Duration = Duration::from_secs(20);

fn harness() -> Harness {
    harness_with(Vec::new())
}

fn harness_with(files: Vec<(String, String)>) -> Harness {
    let h = Harness::new(HarnessOpts {
        services: ext::services("compile"),
        files,
        ..HarnessOpts::default()
    })
    .expect("a harness");
    let env = &h.core().services().env;
    // A known shell: `sh -c CMD` execs a lone command, so `sleep` itself gets the signals.
    for (name, value) in ned_platform::test_tools::posix_shell_vars() {
        env.set_user_var(name, Some(value));
    }
    // Ignore any NO_COLOR inherited from the test runner.
    env.set_user_var("NO_COLOR", None);
    h
}

fn compile(h: &mut Harness, command: &str) -> BufferId {
    let dir = h.fixture().dir().to_path_buf();
    h.update(|cx| run::start_now(cx, CompileRequest::new(command, dir, BUFFER)))
        .expect("a run")
}

fn has_footer(text: &str) -> bool {
    text.lines()
        .any(|line| line.starts_with("Compilation ") && line.contains(", duration "))
}

fn finished(h: &mut Harness, name: &str) -> String {
    h.wait_for(|h| has_footer(&h.buffer(name)), LIMIT)
        .expect("the run ends");
    h.buffer(name)
}

fn status(h: &mut Harness, b: BufferId) -> String {
    h.update(|cx| {
        let buffer = cx.editor().buffers.get(b).expect("the buffer");
        buffer
            .ext
            .get::<ModeLineProcess>()
            .expect("process status")
            .spans
            .iter()
            .map(|s| s.text.as_str())
            .collect()
    })
}

fn output(text: &str) -> &str {
    text.split_once("\n\n")
        .map_or("", |(_, out)| ned_platform::test_tools::shell_output(out))
}

fn kept(text: &str) -> &str {
    let out = output(text);
    &out[..out.find("\n\nCompilation ").map_or(out.len(), |at| at + 1)]
}

fn header(h: &mut Harness, b: BufferId) -> String {
    h.update(|cx| {
        let ed = cx.editor();
        ed.flush(b);
        let text = ed.buffers.get(b).expect("the buffer").text();
        text.slice(text.line_range(0))
            .to_string()
            .trim_end_matches('\n')
            .to_owned()
    })
}

fn ran(h: &Harness, command: &str) -> String {
    format!("'{command}' in {}", abbreviate(h.fixture().dir()))
}

fn set_global(h: &mut Harness, name: &str, value: Value) {
    let id = h.update(|cx| cx.editor().reg.options.id(name).expect("the option"));
    let core = h.core().clone();
    h.run("set", move |_| async move {
        core.set_option(id, OptScope::Global, value).await.expect("set");
    });
}

#[test]
fn modified_files_are_offered_for_saving() {
    let mut h = harness_with(vec![
        (".project".to_owned(), String::new()),
        ("src/a.c".to_owned(), "make all\nint x;\n".to_owned()),
    ]);
    h.keys("C-x C-f");
    h.type_text("src/a.c");
    h.keys("RET");
    h.type_text("x");
    h.keys("M-x");
    h.type_text("compile.project");
    h.keys("RET");
    h.type_text("cat src/a.c");
    h.keys("RET");
    let shown = prompt_text(&mut h).expect("the save question");
    assert!(shown.contains("a.c"), "{shown}");
    h.keys("y");
    let text = finished(&mut h, "compile: project");
    assert!(text.contains("\nxmake all\n"), "the saved text compiled: {text}");
}

#[test]
fn a_carriage_return_after_an_overlong_line_redraws_it() {
    let mut h = harness();
    set_global(&mut h, "compile.max_buffer_bytes", Value::Int(4096));
    compile(
        &mut h,
        "printf '%05999d!' 0; while [ ! -f release ]; do sleep 0.02; done; printf '\\rabc\\n'; seq 1 5",
    );
    h.wait_for(|h| output(&h.buffer(BUFFER)).ends_with('!'), LIMIT)
        .expect("the overlong line");
    assert!(output(&h.buffer(BUFFER)).len() <= 4096);
    h.fixture().write("release", "").expect("release the next write");
    let text = finished(&mut h, BUFFER);
    assert_eq!(kept(&text), "abc\n1\n2\n3\n4\n5\n", "{text:?}");
}

#[test]
fn a_complete_error_counts_after_trimming_and_a_raised_limit_keeps_the_next_one() {
    let mut h = harness();
    set_global(&mut h, "compile.max_buffer_bytes", Value::Int(4096));
    let spec = OutputSpec {
        name: BUFFER.into(),
        dir: h.fixture().dir().to_owned(),
        mode: COMPILATION_MODE.into(),
        rules: None,
        header: None,
        history: ned_text::HistoryPolicy::None,
    };
    let b = h.update(|cx| buffer::create(cx, spec)).expect("output");
    let mut writer = h.update(|cx| worker::writer(cx, b)).expect("writer");
    let message = format!("x.c:1:1: error: {}", "x".repeat(6000));
    writer
        .write_blocking(&format!("{message}\n"))
        .expect("complete error");
    h.settle();
    assert!(h.buffer(BUFFER).is_empty());
    set_global(&mut h, "compile.max_buffer_bytes", Value::Int(8192));
    writer.write_blocking(&message).expect("partial error");
    writer.write_blocking("\n").expect("newline");
    writer.finish_blocking(None).expect("end");
    h.settle();
    assert_eq!(status(&mut h, b), "[2 0 0]");
    assert_eq!(h.buffer(BUFFER), format!("{message}\n"));
    h.update(|cx| {
        let ed = cx.editor();
        ed.flush(b);
        assert_eq!(ed.buffers.get(b).expect("output").items.len(), 1);
        let view = ed.view_showing(b).unwrap_or_default();
        let miss = ned_core::list::locus::step_from_point(ed, b, view, 0, -1).expect_err("trimmed");
        assert!(miss.to_string().contains("compile.max_buffer_bytes"));
    });
}

#[test]
fn output_goes_on_after_someone_edited_the_buffer() {
    let mut h = harness();
    let b = compile(
        &mut h,
        "echo first; while [ ! -f release ]; do sleep 0.02; done; echo second",
    );
    h.wait_for(|h| output(&h.buffer(BUFFER)) == "first\n", LIMIT)
        .expect("the first line");
    h.update(|cx| {
        cx.editor().flush(b);
        let len = cx.editor().buffers.get(b).map_or(0, |b| b.text().len());
        cx.edit_with(b, Origin::User, Caps::WRITABLE)
            .and_then(|mut tx| tx.delete(len - "first\n".len()..len))
            .expect("the buffer takes the edit");
    });
    h.fixture().write("release", "").expect("release the next write");
    let text = finished(&mut h, BUFFER);
    assert_eq!(kept(&text), "second\n", "{text:?}");
    assert_eq!(status(&mut h, b), ":exit [0] [0 0 0]");
}

fn assert_at_missing(h: &mut Harness, path: &str) {
    let path = h.path(path);
    h.update(|cx| {
        let ed = cx.editor();
        let view = ed
            .focused_view(ed.focused_frame().expect("a frame"))
            .expect("a window");
        let b = ed.views[view].buffer;
        ed.flush(b);
        assert_eq!(ed.buffers.visiting(&path), Some(b));
        assert_eq!(ed.views[view].sels.primary().head, "\tint x = ".len());
    });
}

struct HeldDirectory(Arc<dyn Vfs>, Arc<AtomicBool>);

impl Vfs for HeldDirectory {
    fn read(&self, p: &Path) -> BoxFuture<'_, io::Result<Bytes>> {
        self.0.read(p)
    }
    fn stat(&self, p: &Path) -> BoxFuture<'_, io::Result<Stat>> {
        if p.ends_with("held/.project") {
            self.1.store(true, Ordering::SeqCst);
            Box::pin(std::future::pending())
        } else {
            self.0.stat(p)
        }
    }
    fn canonicalize(&self, p: &Path) -> BoxFuture<'_, io::Result<PathBuf>> {
        self.0.canonicalize(p)
    }
    fn save(&self, p: &Path, data: Bytes, request: &SaveRequest) -> BoxFuture<'_, io::Result<SavedFile>> {
        self.0.save(p, data, request)
    }
    fn list_dir(&self, p: &Path) -> BoxFuture<'_, io::Result<Vec<DirEntry>>> {
        if p.ends_with("held") {
            self.1.store(true, Ordering::SeqCst);
            Box::pin(std::future::pending())
        } else {
            self.0.list_dir(p)
        }
    }
}

fn held_directory() -> (Harness, Arc<AtomicBool>) {
    let mut services = ext::services("compile");
    let pending = Arc::new(AtomicBool::new(false));
    let asked = Arc::clone(&pending);
    services.vfs = Some(Arc::new(move |inner| {
        Arc::new(HeldDirectory(inner, Arc::clone(&asked)))
    }));
    let h = Harness::new(HarnessOpts {
        services,
        ..HarnessOpts::default()
    })
    .expect("a harness");
    (h, pending)
}

#[test]
fn quitting_a_named_builds_project_lookup_releases_the_next_lua_run() {
    let (mut h, pending) = held_directory();
    let dir = h.fixture().dir().join("held");
    h.run("queue", move |core| async move {
        let code = format!(
            r#"first = ned.compile.run {{command = "echo first", cwd = {dir:?}, buffer = "blocked"}}
               ned.compile.run {{command = "echo next", buffer = "next"}}"#
        );
        ned_lua::Vm::of(&core).expect("a VM").eval(&core, "queue", &code)
    })
    .expect("the script ran")
    .expect("two builds");
    h.wait_for(|_| pending.load(Ordering::SeqCst), LIMIT)
        .expect("the project lookup");
    h.advance(ned_core::redisplay::modeline::RUNNING_SHOWN_AFTER);
    assert!(h.echo().is_some_and(|s| s.contains("Finding project for")));
    assert!(h.update(|cx| cx.editor().buffers.by_name("next").is_none()));
    h.interrupt();
    h.wait_for(
        |h| {
            h.core()
                .read(|r| r.editor().buffers.by_name("next").is_some())
                .expect("free")
        },
        LIMIT,
    )
    .expect("the next run started");
    assert!(h.update(|cx| cx.editor().buffers.by_name("blocked").is_none()));
    h.run("wait", |core| async move {
        let code = "ned.spawn(function() local ok, err = pcall(first.wait, first)
                    stopped = not ok and err.kind end)";
        ned_lua::Vm::of(&core).expect("a VM").eval(&core, "wait", code)
    })
    .expect("the script ran")
    .expect("waiting on the cancelled start");
    let vm = ned_lua::Vm::of(h.core()).expect("a VM");
    assert_eq!(
        vm.lua().globals().get::<String>("stopped").expect("reason"),
        "cancelled"
    );
}

#[test]
fn quit_during_build_directory_lookup_clears_the_spinner_and_skips_launch() {
    let (mut h, listing) = held_directory();
    let request = CompileRequest::new("cd held/build-*; echo here", h.fixture().dir().to_owned(), BUFFER);
    let cancelled = Rc::new(std::cell::Cell::new(false));
    let result = Rc::clone(&cancelled);
    h.update(|cx| {
        cx.spawn(ned_core::TaskScope::Detached, "compile.start", move |core| {
            Box::pin(async move {
                result.set(matches!(
                    run::start(&core, request, None).await,
                    Err(ned_core::CmdError::Cancelled)
                ));
            })
        })
    });
    h.wait_for(|_| listing.load(Ordering::SeqCst), LIMIT)
        .expect("the probe lists the held directory");
    // The delay keeps the spinner from flashing on fast lookups.
    let shown = |h: &mut Harness| {
        let echoed = h
            .echo()
            .is_some_and(|text| text.contains("Resolving build directory"));
        let marked = h
            .update(|cx| ned_core::redisplay::modeline::activity(cx.editor(), "compile.directory").is_some());
        (echoed, marked)
    };
    assert_eq!(shown(&mut h), (false, false), "nothing before the delay");
    h.advance(ned_core::redisplay::modeline::RUNNING_SHOWN_AFTER);
    assert_eq!(
        shown(&mut h),
        (true, true),
        "the echo and the mode line after the delay"
    );
    assert!(
        h.buffer("Messages")
            .contains("Resolving build directory for cd held/build-*"),
        "the slow probe is in Messages"
    );
    h.keys("C-g");
    h.wait_for(|_| cancelled.get(), LIMIT)
        .expect("quit stops the probe");
    assert!(
        h.update(|cx| ned_core::redisplay::modeline::activity(cx.editor(), "compile.directory").is_none())
    );
    assert!(h.update(|cx| cx.editor().buffers.by_name(BUFFER).is_none()));
}

fn other_machine_dir() -> &'static str {
    if ned_platform::RUNNING_ON_WINDOWS {
        "//ned-test.invalid/x"
    } else {
        "/ssh:ned-test.invalid:/x"
    }
}

#[test]
fn a_message_that_names_a_file_on_another_machine_asks_before_anything_looks_at_it() {
    let dir = other_machine_dir();
    let mut h = harness();
    compile(
        &mut h,
        &format!("printf 'make: Entering directory \\047{dir}\\047\\nmain.c:2:3: error: boom\\n'"),
    );
    finished(&mut h, BUFFER);
    h.keys("M-g n");
    let question = format!("Open ‘{dir}/main.c’, which may be on another machine?");
    let asked = h.wait_for(|h| h.screen().contains(&question), LIMIT);
    assert!(asked.is_ok(), "{}", h.screen());
    h.keys("n");
    let refused = h.wait_for(|h| h.echo().is_some_and(|s| s.contains("Not opened")), LIMIT);
    assert!(refused.is_ok(), "{:?}", h.echo());
}

fn prompt_text(h: &mut Harness) -> Option<String> {
    h.update(|cx| {
        let ed = cx.editor();
        let b = ed.prompts.iter().last()?.1.buffer;
        ed.flush(b);
        let text = ed.buffers.get(b)?.text();
        Some(text.slice(0..text.len()).to_string())
    })
}

fn import(h: &mut Harness, line: &str) -> BufferId {
    import_output(h, line, "main.c:1:1: error: bait\n")
}

fn import_output(h: &mut Harness, line: &str, output: &str) -> BufferId {
    let dir = h.fixture().dir().to_path_buf();
    let b = h.update(|cx| {
        let import = *cx.editor().ext.get::<ImportCommandOutput>().expect("the import");
        let command = CommandOutput {
            line: Arc::from(line),
            dir,
            output: output.to_owned(),
            exit: Some(1),
            elapsed: None,
            ended: SystemTime::now(),
        };
        (import.0)(cx, command).expect("imported")
    });
    h.settle();
    b
}

fn selected_buffer(ed: &ned_core::Editor) -> BufferId {
    let view = ed.focused_view(ed.focused_frame().expect("a frame"));
    ed.views[view.expect("a window")].buffer
}

fn assert_inactive_output(h: &mut Harness) {
    h.keys("C-c C-s");
    assert_eq!(h.echo().as_deref(), Some("No compilation process is running"));
    h.keys("C-c C-k");
    assert_eq!(
        h.echo().as_deref(),
        Some("The compilation process is not running")
    );
}

#[test]
fn an_import_follows_cd_but_recompiles_from_the_starting_directory() {
    let mut h = harness_with(vec![
        ("main.c".into(), "parent\n".into()),
        ("out dir/main.c".into(), "\tint x = missing;\n".into()),
    ]);
    let b = import_output(
        &mut h,
        r#"cd "out dir" && clang main.c"#,
        "main.c:1:10: error: missing\n",
    );
    assert!(header(&mut h, b).ends_with("/out dir"));
    h.keys("g");
    let dir = h.update(|cx| {
        let ed = cx.editor();
        let prompt = ed.prompts.iter().last()?.1.buffer;
        Some(ed.buffers.get(prompt)?.dir.clone())
    });
    assert_eq!(dir.as_deref(), Some(h.fixture().dir()));
    assert!(h.core().services().jobs.list().is_empty());
    h.keys("C-g");
    h.keys("M-g n");
    assert_at_missing(&mut h, "out dir/main.c");
}

#[test]
fn an_import_does_not_expand_terminal_variables_from_the_build_environment() {
    let mut h = harness();
    set_global(
        &mut h,
        "compile.environment",
        Value::List(Rc::from([Value::from("BUILD=out dir")])),
    );
    let line = r#"cd "$BUILD" && clang main.c"#;
    let b = import(&mut h, line);
    assert_eq!(header(&mut h, b), ran(&h, line));
}

#[test]
fn an_import_cannot_claim_a_build_directory_on_another_machine() {
    let mut h = harness();
    let line = format!("cd {} && make", other_machine_dir());
    let b = import(&mut h, &line);
    assert_eq!(header(&mut h, b), ran(&h, &line));
}

#[test]
fn a_finished_run_does_not_hide_a_job_waiting_for_input() {
    let mut h = harness();
    let source = h.update(|cx| selected_buffer(cx.editor()));
    compile(&mut h, "printf 'Name? '; read x; echo got $x");
    h.wait_for(|h| h.buffer(BUFFER).ends_with("Name? "), LIMIT)
        .expect("the job wants input");
    let dir = h.fixture().dir().to_path_buf();
    h.update(|cx| run::start_now(cx, CompileRequest::new("echo done", dir, "second")))
        .expect("another run");
    finished(&mut h, "second");
    h.update(|cx| {
        let ed = cx.editor();
        let view = ed.focused_view(ed.focused_frame().expect("a frame"));
        ed.show_buffer(view.expect("a window"), source);
    });
    h.run("delayed reply", |core| async move {
        let code = r#"local ok, err = pcall(ned.compile.send_input, "yes")
                      assert(not ok and tostring(err):find("No compilation process is running"))"#;
        ned_lua::Vm::of(&core)
            .expect("a VM")
            .eval(&core, "delayed reply", code)
    })
    .expect("the script ran")
    .expect("the scripted reply was refused");
    h.keys("M-x").type_text("compile.send_input").keys("RET");
    h.type_text("bob").keys("RET");
    assert!(finished(&mut h, BUFFER).contains("got bob\n"));
}

#[test]
fn an_import_cannot_stop_or_send_input_to_another_build() {
    let mut h = harness();
    let live = compile(&mut h, "printf 'Name? '; read x; echo got $x");
    h.wait_for(|h| h.buffer(BUFFER).ends_with("Name? "), LIMIT)
        .expect("the job wants input");
    let imported = import(&mut h, "echo finished");
    assert_eq!(h.update(|cx| selected_buffer(cx.editor())), imported);
    assert_inactive_output(&mut h);

    h.update(|cx| ned_core::list::target::show(cx, live, ned_core::list::Visit::Here))
        .expect("the running compilation");
    h.keys("C-c C-s").type_text("bob").keys("RET");
    assert!(finished(&mut h, BUFFER).contains("got bob\n"));
}

/// Terminal output controls the command text and could use whitespace to hide part of it.
#[test]
fn a_command_imported_from_a_terminal_is_shown_whole_or_not_at_all() {
    for layout in ["inline", "list", "float"] {
        let mut h = harness();
        let start = h.update(|cx| selected_buffer(cx.editor()));
        let name = Value::Str(Arc::from(layout));
        let layouts = ["compile.recompile", "compile.here"].map(|command| (Arc::from(command), name.clone()));
        set_global(
            &mut h,
            "prompt.command_layouts",
            Value::Map(Rc::new(layouts.into())),
        );
        let (mut filled, mut refused) = (0, 0);
        for blank in [" ", "\n"] {
            for len in [
                1, 2, 3, 4, 5, 20, 60, 100, 130, 170, 200, 260, 330, 400, 460, 3500,
            ] {
                let line = format!("echo hidden;{} true make all", blank.repeat(len));
                import(&mut h, &line);
                // Away from the output, whose header names the command too.
                h.update(|cx| {
                    let ed = cx.editor();
                    let view = ed.focused_view(ed.focused_frame().expect("a frame"));
                    ed.show_buffer(view.expect("a window"), start);
                });
                for command in ["compile.recompile", "compile.here"] {
                    h.keys(&format!("M-x {command} RET"));
                    h.settle();
                    let (prompt, screen) = (prompt_text(&mut h), h.screen());
                    let what = format!("{layout}, {command}, {len} of {blank:?}: {prompt:?}\n{screen}");
                    match prompt {
                        Some(prompt) if prompt.ends_with(&line) => {
                            // A row may break anywhere.
                            let drawn: String = screen.split_whitespace().collect();
                            assert!(drawn.contains("echohidden;"), "{what}");
                            assert!(drawn.contains("truemakeall"), "{what}");
                            filled += 1;
                        }
                        Some(prompt) => {
                            assert!(command == "compile.here" && prompt.ends_with("): "), "{what}");
                        }
                        None => {
                            assert!(command == "compile.recompile", "{what}");
                            let echo = h.echo().unwrap_or_default();
                            assert!(echo.contains("too long to show whole"), "{what}");
                            refused += 1;
                        }
                    }
                    if prompt_text(&mut h).is_some() {
                        h.keys("C-g");
                        h.settle();
                    }
                }
                assert!(h.core().services().jobs.list().is_empty(), "nothing runs");
            }
        }
        assert!(filled > 4 && refused > 4, "{layout}: {filled}, {refused}");
    }
}

#[test]
fn a_command_imported_from_a_terminal_still_asks_in_the_next_session() {
    let mut h = harness();
    let b = import(&mut h, "echo ran > marker");
    let name = h.update(|cx| cx.editor().buffers.get(b).expect("the buffer").name().to_string());
    let core = h.core().clone();
    let captured = core.read(|r| record::capture(r.editor())).expect("free");
    let mut doc = record::finish(&core, captured);
    let entry = doc.buffers.iter_mut().find(|b| b.name == name).expect("build");
    let original = entry.data.clone();
    entry.data["mode"] = "compile".into();

    let mut next = harness();
    next.run("restore", move |core| async move {
        restore::restore(&core, &doc).await.expect("restored");
    })
    .expect("restored at once");
    next.wait_for(|h| h.buffer(&name).contains("not run"), LIMIT)
        .expect("the restored compilation");
    assert_inactive_output(&mut next);
    let core = next.core();
    let captured = core.read(|r| record::capture(r.editor())).expect("free");
    let saved = record::finish(core, captured);
    let entry = saved.buffers.iter().find(|b| b.name == name).expect("build");
    assert_eq!(entry.data, original, "the next save drops only the obsolete mode");
    next.keys("g");
    next.settle();
    let shown = prompt_text(&mut next);
    assert!(
        shown
            .as_deref()
            .is_some_and(|p| p.ends_with("): echo ran > marker")),
        "{shown:?}"
    );
    assert!(next.core().services().jobs.list().is_empty(), "nothing runs yet");
}

#[test]
fn a_password_question_during_a_paste_keeps_the_insertion_point() {
    let mut h = harness();
    compile(
        &mut h,
        "echo preparing; while [ ! -f ready ]; do sleep .02; done; printf 'Password: '; read x; echo got-$x",
    );
    h.wait_for(|h| output(&h.buffer(BUFFER)).contains("preparing"), LIMIT)
        .expect("preparing");
    h.keys("C-c C-s a c C-b");
    let reply = ext::clip::pending_read(&mut h, "C-y").expect("waiting for the clipboard");
    h.fixture().write("ready", "").expect("ask for a password");
    h.wait_for(|h| h.buffer("Minibuf-1") == "Password: **", LIMIT)
        .expect("the draft is masked while the paste waits");
    h.keys("RET");
    reply.send(Ok("b".into())).expect("still waiting");
    assert!(finished(&mut h, BUFFER).contains("got-abc"));
    h.update(|cx| assert!(cx.editor().kill.iter().all(|entry| &*entry.joined() != "b")));
}

#[test]
fn input_after_a_password_prompt_is_masked() {
    let mut h = harness();
    let b = compile(&mut h, "printf '[sudo] password for me: '; read x; echo got $x");
    h.wait_for(|h| h.buffer(BUFFER).ends_with("password for me: "), LIMIT)
        .expect("the password prompt");
    h.update(|cx| {
        cx.editor().flush(b);
        let text = cx.editor().buffers.get(b).expect("the output buffer").text();
        let before = text.line_range(text.line_of(text.len())).start;
        cx.edit_with(b, Origin::User, Caps::WRITABLE)
            .expect("an edit")
            .insert(before, "an inserted line\n")
            .expect("a new line");
    });
    h.keys("C-c C-s");
    h.type_text("abc");
    h.settle();
    let (shown, masked, recent) = h.update(|cx| {
        let ed = cx.editor();
        let (_, p) = ed.prompts.iter().last().expect("the input prompt");
        let (b, view) = (p.buffer, p.view);
        ed.flush(b);
        let text = ed.buffers.get(b).expect("the prompt's buffer").text();
        let shown = text.slice(0..text.len()).to_string();
        let recent = lossage::recent(ed);
        (shown, prompt::buffer::is_masked(ed, view), recent)
    });
    assert_eq!(
        shown, "Password: ***",
        "a `*` per character, in the buffer itself"
    );
    assert!(masked, "a secret prompt");
    let typed = |c: char| recent.iter().any(|s| s.typed == Typed::Key(Key::char(c)));
    assert!(!recent.is_empty(), "the keys that asked");
    assert!(
        !typed('a') && !typed('b') && !typed('c'),
        "none of the answer's: {recent:?}"
    );
    h.keys("RET");
    let text = finished(&mut h, BUFFER);
    assert!(text.contains("got abc\n"), "{text:?}");
    if !ned_platform::pty::PTY_KEEPS_OUTPUT {
        // PTY programs control their own echo. On pipes ned must suppress password echo.
        assert!(!text.contains("me: abc"), "{text:?}");
    }
    if ned_platform::RUNNING_ON_MACOS {
        // Deny reopening this job's slave but leave the reader and master alive.
        compile(
            &mut h,
            r#"stty echo && chmod 000 "$(tty)" && printf 'Password: ' && read answer"#,
        );
        h.wait_for(|h| h.buffer(BUFFER).ends_with("Password: "), LIMIT)
            .expect("a live reader");
        h.keys("C-c C-s").type_text("undelivered").keys("RET");
        h.wait_for(
            |h| h.buffer("Messages").contains("could not control terminal echo"),
            LIMIT,
        )
        .expect("delivery failure before the process exits");
        let output = h.buffer(BUFFER);
        assert!(
            !has_footer(&output) && !output.contains("undelivered"),
            "{output}"
        );
        h.keys("M-x compile.kill RET");
        finished(&mut h, BUFFER);
    }
}
