// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Drive the window with the virtual keyboard and read back editor state through the CLI.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod support;

use std::fs;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use ned_render::Image;
use serde_json::{Value, json};
use support::{Gui, Keyboard, Private, Sway, cli, has, shots_dir, tools_present};

const STEP: Duration = Duration::from_secs(15);
const QUIET: Duration = Duration::from_millis(300);

/// Isolate both the fixture and editor Git processes from user configuration.
const GIT_ENV: [(&str, &str); 6] = [
    ("GIT_CONFIG_GLOBAL", "/dev/null"),
    ("GIT_CONFIG_NOSYSTEM", "1"),
    ("GIT_AUTHOR_NAME", "Daily Check"),
    ("GIT_AUTHOR_EMAIL", "daily@example.invalid"),
    ("GIT_COMMITTER_NAME", "Daily Check"),
    ("GIT_COMMITTER_EMAIL", "daily@example.invalid"),
];

const MAIN_C: &str = "#include <stdio.h>

static int add(int a, int b)
{
  return a + b;
}

int main(void)
{
  printf(\"%d\\n\", add(1, 2));
  return 0;
}
";

/// Exercise `$EDITOR` and terminal links without launching a real agent.
const CLAUDE: &str = "#!/bin/sh
printf 'Claude Code (test double)\\n'
printf 'I changed src/util.c:3:3 to fix it.\\n'
printf 'draft\\n' > prompt.md
\"$EDITOR\" prompt.md
printf 'editor %s: %s\\n' \"$?\" \"$(cat prompt.md)\" > claude.out
";

const INIT_LUA: &str = r#"
ned.opt.keys.scheme = "ned-adv360"
ned.env.set("SHELL", "/bin/sh")
ned.env.set("PS1", "$ ")
ned.env.path_prepend("@BIN@")
ned.command.define("daily-shell", {
  doc = "Open a shell in a terminal in this window.",
  run = function() ned.terminal.open { cmd = { "/bin/sh" }, name = "sh", placement = "window" } end,
})
ned.keymap.set("global", "<f6>", "daily-shell")
"#;

const RELOADED_LUA: &str = r#"
ned.opt.keys.scheme = "ned-adv360"
ned.command.define("daily-reloaded", {
  doc = "Mark that the reloaded configuration's binding ran.",
  run = function() daily_reloaded = true end,
})
ned.keymap.set("global", "<f5>", "daily-reloaded")
"#;

struct Day {
    private: Private,
    sway: Sway,
    keyboard: Keyboard,
    gui: Gui,
}

impl Day {
    fn keys(&mut self, spec: &str) {
        self.keyboard
            .keys(spec)
            .unwrap_or_else(|err| panic!("`{spec}` is typed: {err}"));
    }

    fn type_text(&mut self, text: &str) {
        self.keyboard
            .type_text(text)
            .unwrap_or_else(|err| panic!("`{text}` is typed: {err}"));
    }

    fn ned(&self, args: &[&str]) -> Output {
        let mut cmd = Command::new(cli());
        self.private.isolate(&mut cmd);
        cmd.args(args)
            .current_dir(self.private.project())
            .stdin(Stdio::null());
        support::output_within(&mut cmd, STEP).unwrap_or_else(|err| panic!("ned {args:?}: {err}"))
    }

    /// Returns `Null` on evaluation failure.
    fn eval(&self, lua: &str) -> Value {
        let out = self.ned(&["--eval", lua]);
        if !out.status.success() {
            eprintln!(
                "ned --eval failed ({}): {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim_end()
            );
            return Value::Null;
        }
        serde_json::from_slice(&out.stdout).unwrap_or(Value::Null)
    }

    fn until(&self, what: &str, lua: &str, wanted: &Value) {
        let deadline = Instant::now() + STEP;
        let mut last = Value::Null;
        while Instant::now() < deadline {
            last = self.eval(lua);
            if &last == wanted {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
        self.fail(&format!("{what}: wanted {wanted}, the editor says {last}"));
    }

    /// `done` returns a diagnostic while waiting and `None` on success.
    fn until_with(&self, what: &str, done: impl Fn(&Day) -> Option<String>) {
        let deadline = Instant::now() + STEP;
        let mut last = String::new();
        while Instant::now() < deadline {
            match done(self) {
                None => return,
                Some(why) => last = why,
            }
            thread::sleep(Duration::from_millis(50));
        }
        self.fail(&format!("{what}: {last}"));
    }

    fn fail(&self, why: &str) -> ! {
        let state = self.eval(
            r"local v = ned.window.current()
              return { buffer = v.buffer.name, mode = v.buffer.mode, state = ned.modal.current(),
                       screen = v:screen_text() }",
        );
        let shot = shots_dir().join("daily-failure.png");
        let _ = self.sway.screenshot(&self.private, &shot);
        panic!(
            "{why}\nthe editor: {}\nscreenshot: {}",
            serde_json::to_string_pretty(&state).unwrap_or_default(),
            shot.display()
        );
    }

    fn text(&self) -> Value {
        self.eval("local b = ned.buffer.current() return b:text(0, b:len())")
    }

    fn point_at(&self, needle: &str, after: bool) {
        let moved = self.eval(&format!(
            r"local b, v = ned.buffer.current(), ned.window.current()
              local at = b:text(0, b:len()):find({needle:?}, 1, true)
              if not at then return false end
              v:set_selections({{ at - 1 + {} }})
              return true",
            if after { needle.len() } else { 0 }
        ));
        if moved != json!(true) {
            self.fail(&format!("`{needle}` is not in the current buffer"));
        }
    }

    fn shot(&mut self, name: &str) {
        let _ = self.gui.wait_quiet(QUIET, Duration::from_secs(5));
        self.photograph(name);
    }

    /// Screenshots used for comparison require a settled window.
    fn settled_shot(&mut self, name: &str) {
        if let Err(err) = self.gui.wait_quiet(QUIET, Duration::from_secs(5)) {
            self.fail(&format!("the window did not settle for {name}: {err}"));
        }
        self.photograph(name);
    }

    fn photograph(&self, name: &str) {
        let shots = shots_dir();
        fs::create_dir_all(&shots).expect("the screenshot directory");
        self.sway
            .screenshot(&self.private, &shots.join(name))
            .expect("grim");
    }

    fn on_disk(&self, name: &str) -> String {
        fs::read_to_string(self.private.project().join(name)).unwrap_or_default()
    }
}

fn git(dir: &Path, args: &[&str]) -> Output {
    let out = support::fixture_git(dir)
        .args(args)
        .envs(GIT_ENV)
        .stdin(Stdio::null())
        .output()
        .expect("git runs");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn setup(private: &Private) {
    let project = private.project();
    fs::create_dir_all(project.join("src")).expect("the project's directories");
    for (name, text) in [
        ("main.c", MAIN_C),
        ("notes.txt", "alpha\nbeta\ngamma\n"),
        ("Makefile", "all:\n\t@echo 'main.c:5:3: error: boom'; exit 1\n"),
        ("src/util.c", "int util(void)\n{\n  return 1;\n}\n"),
    ] {
        fs::write(project.join(name), text).expect("a project file is written");
    }
    git(&project, &["init", "-q", "-b", "main"]);
    git(&project, &["add", "."]);
    git(&project, &["commit", "-q", "-m", "The day starts"]);
    let bin = private.root().join("bin");
    fs::create_dir_all(&bin).expect("the double's directory");
    let claude = bin.join("claude");
    fs::write(&claude, CLAUDE).expect("the double is written");
    set_executable(&claude);
    private
        .init_lua(&INIT_LUA.replace("@BIN@", &bin.to_string_lossy()))
        .expect("init.lua is written");
}

fn set_executable(path: &Path) {
    ned_platform::test_tools::set_mode(path, 0o755).expect("the double is executable");
}

fn start() -> Day {
    let private = Private::new("daily").expect("a private directory");
    setup(&private);
    let sway = Sway::start(&private).expect("a private sway");
    let keyboard = Keyboard::start(&sway, &private).expect("the virtual keyboard registers");
    let mut gui = Gui::start(&sway, &private, &["main.c"], &GIT_ENV).expect("ned-editor starts");
    gui.wait_for(Duration::from_secs(30), |l| {
        has(l, "startup-done") && has(l, "first-frame")
    })
    .expect("the editor starts");
    gui.wait_quiet(QUIET, Duration::from_secs(10))
        .expect("the window settles");
    Day {
        private,
        sway,
        keyboard,
        gui,
    }
}

#[test]
#[ignore = "needs sway, grim and xkbcli; run by `cargo xtask window-smoke daily`"]
fn smoke_daily() {
    if !tools_present(&[]) {
        return;
    }
    let mut day = start();
    day.shot("daily-before.png");
    day.until(
        "main.c is visited",
        "return ned.buffer.current().name",
        &json!("main.c"),
    );
    languages(&mut day);
    modal_editing(&mut day);
    search_and_match(&mut day);
    picker_cursors_rectangle(&mut day);
    jumps_and_imenu(&mut day);
    file_sync(&mut day);
    compile(&mut day);
    directories(&mut day);
    grep(&mut day);
    terminals(&mut day);
    cli_and_git(&mut day);
    reload_and_eval(&mut day);
    day.shot("daily-after.png");
    day.gui.signal("TERM").expect("SIGTERM is sent");
    let status = day
        .gui
        .wait_exit(Duration::from_secs(10))
        .expect("SIGTERM ends ned-editor");
    assert!(status.success(), "a clean exit: {status}");
}

fn languages(day: &mut Day) {
    day.until("main.c is C", "return ned.language.of()", &json!("c"));
    day.until(
        "main.c is highlighted",
        "return #ned.syntax.highlights(nil, 0, 60) > 0",
        &json!(true),
    );
}

fn modal_editing(day: &mut Day) {
    day.until("normal state", "return ned.modal.current()", &json!("normal"));
    day.keys("t");
    day.until("t inserts", "return ned.modal.current()", &json!("insert"));
    day.type_text("x1");
    day.keys("ESC");
    day.keys("t");
    day.type_text("y2");
    day.keys("ESC");
    let first_line = "return ned.buffer.current():line(1)";
    day.until("both insertions", first_line, &json!("x1y2#include <stdio.h>"));
    day.until(
        "back in normal state",
        "return ned.modal.current()",
        &json!("normal"),
    );
    day.keys("b");
    day.until("b undoes the second", first_line, &json!("x1#include <stdio.h>"));
    day.keys("b");
    day.until(
        "b again undoes the first",
        first_line,
        &json!("#include <stdio.h>"),
    );
    day.keys("B");
    day.until("B redoes the first", first_line, &json!("x1#include <stdio.h>"));
    day.keys("b");
    day.until("and it is undone again", first_line, &json!("#include <stdio.h>"));
}

fn search_and_match(day: &mut Day) {
    day.keys("C-s");
    day.type_text("printf");
    day.keys("RET");
    day.until(
        "isearch leaves point after the match",
        r#"local b = ned.buffer.current()
           local at = b:text(0, b:len()):find("printf", 1, true)
           return ned.window.current():selections()[1].head == at + 5"#,
        &json!(true),
    );
    day.point_at("int a,", false);
    day.keys("m i (");
    day.until(
        "m i ( selects inside the parentheses",
        r"local b, s = ned.buffer.current(), ned.window.current():selections()[1]
          if not s.mark then return nil end
          return b:text(math.min(s.head, s.mark), math.max(s.head, s.mark))",
        &json!("int a, int b"),
    );
    day.keys("ESC");
}

fn picker_cursors_rectangle(day: &mut Day) {
    day.keys("M-t");
    day.type_text("notes");
    day.keys("RET");
    day.until(
        "M-t visits notes.txt",
        "return ned.buffer.current().name",
        &json!("notes.txt"),
    );
    day.keys("g e n a a o C-c f");
    day.until(
        "C-c f puts a cursor on each line of the region",
        "return #ned.window.current():selections()",
        &json!(3),
    );
    day.keys("t");
    day.type_text("- ");
    day.keys("ESC");
    day.until_with("each line is prefixed", |day| {
        let text = day.text();
        let text = text.as_str().unwrap_or_default();
        (!text.starts_with("- alpha\n- beta\n- gamma\n")).then(|| format!("the text is {text:?}"))
    });
    day.keys("ESC");
    day.until(
        "ESC leaves one cursor",
        "return #ned.window.current():selections()",
        &json!(1),
    );
    day.keys("g e v a a i i w");
    day.until_with("the rectangle kill takes the prefixes", |day| {
        let text = day.text();
        let text = text.as_str().unwrap_or_default();
        (!text.starts_with("alpha\nbeta\ngamma\n")).then(|| format!("the text is {text:?}"))
    });
}

fn jumps_and_imenu(day: &mut Day) {
    let name = "return ned.buffer.current().name";
    day.keys("{");
    day.until("{ goes back to main.c", name, &json!("main.c"));
    day.keys("}");
    day.until("} comes forward to notes.txt", name, &json!("notes.txt"));
    day.keys("{");
    day.until("and back again", name, &json!("main.c"));
    day.keys("M-g i");
    day.type_text("main");
    day.keys("RET");
    day.until(
        "imenu goes to main",
        r"local b = ned.buffer.current()
          return b:line_col(ned.window.current():selections()[1].head).line",
        &json!(8),
    );
}

fn file_sync(day: &mut Day) {
    day.keys("C-x C-s C-x b");
    day.type_text("notes.txt");
    day.keys("RET C-x C-s C-x b");
    day.type_text("main.c");
    day.keys("RET");
    day.until(
        "back in main.c",
        "return ned.buffer.current().name",
        &json!("main.c"),
    );
    day.until(
        "every buffer is saved",
        r"for _, b in ipairs(ned.buffer.list()) do
            if b.path and b.modified then return b.name end
          end
          return true",
        &json!(true),
    );
    let changed = format!("{MAIN_C}/* changed on disk */\n");
    fs::write(day.private.project().join("main.c"), &changed).expect("main.c changes on disk");
    day.until_with("the buffer takes the change on disk", |day| {
        let text = day.eval(r#"local b = ned.buffer.get("main.c") return b:text(0, b:len())"#);
        (text != json!(changed)).then(|| format!("main.c holds {text}"))
    });
}

fn compile(day: &mut Day) {
    day.keys("M-n");
    day.keys("C-a");
    day.type_text("make");
    day.keys("RET");
    day.until(
        "the compilation ends",
        r"for _, b in ipairs(ned.buffer.list()) do
            if b.mode == 'compile-output' and b:text(0, b:len()):find('exited abnormally', 1, true) then
              return true
            end
          end
          return false",
        &json!(true),
    );
    day.keys("M-g n");
    day.until(
        "M-g n visits the error",
        r"local b = ned.buffer.current()
          local at = b:line_col(ned.window.current():selections()[1].head)
          return b.name .. ':' .. at.line .. ':' .. at.col",
        &json!("main.c:5:2"),
    );
}

fn directories(day: &mut Day) {
    day.keys("SPC w");
    day.until(
        "SPC w lists the directory",
        "return ned.buffer.current().mode",
        &json!("dir"),
    );
    day.point_at(" src", true);
    day.keys("TAB");
    day.until_with("TAB opens the subtree", |day| {
        let text = day.text();
        (!text.as_str().unwrap_or_default().contains("util.c")).then(|| format!("the listing is {text}"))
    });
    day.keys("TAB");
    day.point_at(" src", true);
    day.keys("i");
    day.until(
        "i enters src",
        "return ned.buffer.current().dir:match('/src/?$') ~= nil",
        &json!(true),
    );
    day.keys("h");
    day.until(
        "h goes up",
        "return ned.buffer.current():text(0, ned.buffer.current():len()):find(' notes.txt', 1, true) ~= nil",
        &json!(true),
    );
    day.keys("C-x C-f");
    day.type_text("src");
    day.keys("RET");
    day.until(
        "the file prompt visits the directory in a dir buffer",
        "local b = ned.buffer.current() return b.mode == 'dir' and b.dir:match('/src/?$') ~= nil",
        &json!(true),
    );
}

fn grep(day: &mut Day) {
    day.keys("M-r");
    day.type_text("beta");
    day.until(
        "the grep finds notes.txt",
        "local s = ned.picker.session() return s ~= nil and s.current ~= nil",
        &json!(true),
    );
    day.keys("M-a");
    day.until(
        "M-a exports the hits",
        "return ned.buffer.current().kind == 'results'",
        &json!(true),
    );
    day.keys("M-a");
    day.point_at(":2:beta", true);
    day.keys("t");
    day.keys("<backspace> <backspace> <backspace> <backspace>");
    day.type_text("BETA");
    day.keys("ESC");
    day.keys("C-x C-s");
    day.until(
        "the edit reaches notes.txt",
        r#"local b = ned.buffer.get("notes.txt") return b:text(0, b:len())"#,
        &json!("alpha\nBETA\ngamma\n"),
    );
}

fn terminals(day: &mut Day) {
    day.keys("<f6>");
    day.until(
        "<f6> opens the shell",
        "local t = ned.terminal.list()[1] return t ~= nil and t:state()",
        &json!("char"),
    );
    day.type_text("echo daily-$((40+2)) > shell.out");
    day.keys("RET");
    day.until_with("the shell ran the command", |day| {
        let out = day.on_disk("shell.out");
        (out != "daily-42\n").then(|| format!("shell.out holds {out:?}"))
    });
    day.keys("C-s");
    day.until(
        "C-s is copy state",
        "return ned.terminal.list()[1]:state()",
        &json!("copy"),
    );
    day.keys("C-r");
    day.type_text("echo daily");
    day.keys("RET j n o l");
    day.until(
        "l copies the line",
        "return (ned.kill.get(0))",
        &json!("$ echo daily-$((40+2)) > shell.out"),
    );
    day.until(
        "and goes back to char",
        "return ned.terminal.list()[1]:state()",
        &json!("char"),
    );
    day.type_text("claude");
    day.keys("RET");
    day.until(
        "the double edits its prompt through ned-edit",
        "return ned.buffer.current().name",
        &json!("prompt.md"),
    );
    day.keys("t");
    day.type_text("refined ");
    day.keys("ESC");
    day.keys("C-c C-c");
    day.until_with("ned-edit returns the edit to the double", |day| {
        let out = day.on_disk("claude.out");
        (out != "editor 0: refined draft\n").then(|| format!("claude.out holds {out:?}"))
    });
    day.until(
        "the terminal is shown again",
        "return ned.buffer.current().kind",
        &json!("terminal"),
    );
    day.keys("C-s C-r");
    day.type_text("util");
    day.keys("RET RET");
    day.until(
        "the double's link opens the file at its place",
        r"local b = ned.buffer.current()
          local at = b:line_col(ned.window.current():selections()[1].head)
          return b.name .. ':' .. at.line .. ':' .. at.col",
        &json!("util.c:3:2"),
    );
}

fn cli_and_git(day: &mut Day) {
    let opened = day.ned(&["open", "Makefile"]);
    assert!(opened.status.success(), "ned open: {opened:?}");
    day.until(
        "ned open visits the file",
        "return ned.buffer.current().name",
        &json!("Makefile"),
    );
    let read = day.ned(&["read", "notes.txt", "--text"]);
    assert_eq!(
        String::from_utf8_lossy(&read.stdout),
        "alpha\nBETA\ngamma\n",
        "ned read gives the buffer's text, unsaved edits included"
    );
    day.keys("C-x g");
    day.until_with("the status has unstaged changes", |day| {
        let text = day.text();
        let text = text.as_str().unwrap_or_default();
        (!text.contains("Unstaged changes")).then(|| format!("the status reads {text:?}"))
    });
    day.point_at("Unstaged changes", false);
    day.keys("TAB");
    day.until_with("TAB lists the unstaged files", |day| {
        let text = day.text();
        let text = text.as_str().unwrap_or_default();
        (!text.contains("main.c")).then(|| format!("the status reads {text:?}"))
    });
    day.point_at("main.c", false);
    day.keys("s");
    day.until_with("s stages main.c", |day| {
        let staged = git(&day.private.project(), &["diff", "--cached", "--name-only"]);
        let staged = String::from_utf8_lossy(&staged.stdout).into_owned();
        (!staged.lines().any(|l| l == "main.c")).then(|| format!("staged: {staged:?}"))
    });
}

fn reload_and_eval(day: &mut Day) {
    let init = day.private.config().join("init.lua");
    let old = fs::read_to_string(&init).expect("init.lua");
    fs::write(&init, format!("{old}{RELOADED_LUA}")).expect("init.lua changes");
    day.keys("M-x");
    day.type_text("settings.reload");
    day.keys("RET");
    day.until(
        "the reload binds <f5>",
        "return ned.keymap.lookup('<f5>') ~= nil and ned.keymap.lookup('<f5>').cmd",
        &json!("daily-reloaded"),
    );
    day.keys("<f5>");
    day.until("<f5> runs the new command", "return daily_reloaded", &json!(true));
    day.until(
        "the shell survives the reload",
        "local t = ned.terminal.list()[1] return t ~= nil and t:state() ~= 'exited'",
        &json!(true),
    );
    day.keys("M-:");
    day.type_text("daily_eval = 6 * 7");
    day.keys("RET");
    day.until("M-: evaluates the chunk", "return daily_eval", &json!(42));
    let staged = git(&day.private.project(), &["diff", "--cached", "--name-only"]);
    assert_eq!(
        String::from_utf8_lossy(&staged.stdout),
        "main.c\n",
        "typing the command name must not stage notes.txt during the status refresh"
    );
}

#[test]
#[ignore = "needs sway, grim and xkbcli; run by `cargo xtask window-smoke fonts`"]
fn smoke_fonts() {
    if !tools_present(&[]) {
        return;
    }
    let mut day = start();
    let cells = "local m = ned.ui.metrics() return { m.cell_w, m.cell_h }";
    let before = day.eval(cells);
    day.settled_shot("fonts-before.png");
    day.eval("ned.opt.font.size = 16");
    day.until_with("the larger font is measured", |day| {
        let now = day.eval(cells);
        let taller =
            matches!((now[1].as_u64(), before[1].as_u64()), (Some(now), Some(before)) if now > before);
        (!taller).then(|| format!("cells {now} after {before}"))
    });
    day.settled_shot("fonts-after.png");
    let shot = |name: &str| Image::read_png(&shots_dir().join(name)).expect("a screenshot reads");
    let (small, large) = (shot("fonts-before.png"), shot("fonts-after.png"));
    assert_eq!(
        (large.width(), large.height()),
        (small.width(), small.height()),
        "the window keeps its pixels"
    );
    assert!(
        tallest_band(&large) > tallest_band(&small),
        "the window draws the larger cells: {} → {} px",
        tallest_band(&small),
        tallest_band(&large)
    );
    let larger = day.eval(cells);
    day.eval(r#"ned.opt.font.family = "No Such Family""#);
    day.until(
        "Messages says the family is not installed",
        r#"local b = ned.buffer.get("Messages")
           return b ~= nil and b:text(0, b:len()):find("font not found", 1, true) ~= nil"#,
        &json!(true),
    );
    assert_eq!(day.eval(cells), larger, "the windows keep their font");
    day.gui.signal("TERM").expect("SIGTERM is sent");
    let status = day
        .gui
        .wait_exit(Duration::from_secs(10))
        .expect("SIGTERM ends ned-editor");
    assert!(status.success(), "a clean exit: {status}");
}

/// Glyphs and the mode line form taller bands of non-background pixels in larger cells.
fn tallest_band(image: &Image) -> u32 {
    let background = image.pixel(image.width() - 4, image.height() / 2);
    let inked = |y: u32| (0..image.width() / 2).any(|x| image.pixel(x, y) != background);
    let (mut tallest, mut run) = (0, 0);
    for y in 0..image.height() {
        run = if inked(y) { run + 1 } else { 0 };
        tallest = tallest.max(run);
    }
    tallest
}
