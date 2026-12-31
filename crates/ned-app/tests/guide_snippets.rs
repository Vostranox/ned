// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(
    clippy::expect_used,
    clippy::disallowed_methods,
    reason = "a test failure identifies the broken configuration; the test thread reads the guides"
)]

mod common;

use std::fs;
use std::path::Path;

use ned_app::headless::Harness;
use ned_complete::session::{PICKER_COMMAND_PREVIEWS, PROMPT_COMMAND_LAYOUTS};
use ned_core::Editor;
use ned_core::option::{OptScope, store};
use ned_core::prompt::launch::KEEP_OPEN;
use ned_core::prompt::messages::ERRORS_BUFFER;
use ned_core::registry::OwnerClass;
use ned_core::value::Value;
use ned_core::view::jumps;
use ned_display::CorePhase;
use ned_edit::help::examples::Index;
use ned_lua::unit::{self, UnitOptions};

#[test]
fn each_lua_configuration_loads() {
    let snippets = Index::bundled().all();
    let scheme = snippets
        .iter()
        .find(|s| &*s.page == "keys" && &*s.section == "Give your layout a name" && &*s.lang == "lua")
        .expect("the keys guide contains the scheme selected in init.lua");
    let mut loaded = 0;
    for snippet in snippets.iter().filter(|s| s.configures_ned()) {
        let name = format!("docs/guides/{}.md:{}", snippet.page, snippet.line);
        let mut harness = common::harness();
        common::add_user_scheme(&mut harness, "mine.lua", &scheme.code);
        let report = harness
            .run("guide snippet", |core| async move {
                for scheme in unit::run_scheme(&core, true) {
                    assert!(scheme.ok(), "{}", scheme.lines().join("\n"));
                }
                unit::run_source(&core, &name, snippet.code.as_bytes(), &UnitOptions::startup())
            })
            .expect("guide configuration ran");
        assert!(
            report.ok(),
            "{}:{}\n{}",
            snippet.page,
            snippet.line,
            report.lines().join("\n")
        );
        loaded += 1;
    }
    assert!(loaded > 10, "found only {loaded} configurations");
}

const EXAMPLES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../examples");

#[test]
fn each_settings_and_mode_example_loads_as_init_lua() {
    for dir in ["settings", "modes"] {
        let mut loaded = 0;
        for entry in fs::read_dir(Path::new(EXAMPLES).join(dir)).expect(dir) {
            let path = entry.expect(dir).path();
            if path.extension().is_some_and(|ext| ext == "lua") {
                let source = fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
                check_each_os(&source).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
                loaded += 1;
            }
        }
        assert!(loaded > 0, "no Lua examples in {dir}");
    }
}

fn check_each_os(source: &str) -> Result<(), String> {
    for os in ["linux", "macos", "windows"] {
        check_init(source, Some(os)).map_err(|e| format!("ned.os = {os}\n{e}"))?;
    }
    Ok(())
}

fn check_init(source: &str, os: Option<&'static str>) -> Result<Harness, String> {
    let mut h = common::harness();
    let config = h.isolation().dirs().config().to_path_buf();
    fs::write(config.join("init.lua"), source).expect("write init.lua");
    h.update(|cx| cx.editor().set_phase(CorePhase::Starting));
    let (reports, faces) = h
        .run("settings example", |core| async move {
            core.update(|cx| unit::defer_keymap_checks(cx.editor()))
                .expect("editor");
            let mut reports = unit::run_scheme(&core, true);
            let opts = UnitOptions::startup();
            if let Some(os) = os {
                // Use a raw field to override the read-only `ned.os`.
                let source = format!("rawset(ned, \"os\", {os:?})");
                reports.push(unit::run_source(&core, "host", source.as_bytes(), &opts));
            }
            let faces = core
                .read(|r| r.editor().reg.faces.len())
                .expect("registered faces");
            reports.extend(unit::run_init(&core, &config, &opts).await);
            unit::finish_command_settings(&core, &mut reports);
            unit::finish_startup_keymaps(&core, &mut reports).await;
            (reports, faces)
        })
        .ok_or("startup did not finish")?;
    if !reports.iter().any(|r| &*r.name == "init.lua") {
        return Err("init.lua was skipped".into());
    }
    let mut problems = Vec::new();
    for report in reports {
        problems.extend(report.diagnostics.iter().map(|d| d.line()));
        if !report.ok() {
            return Err(report.lines().join("\n"));
        }
    }

    h.update(|cx| {
        let ed = cx.editor();
        for (id, _) in ed.reg.faces.iter().skip(faces) {
            if let Some(name) = ed.reg.faces.name_of(id)
                && !ned_core::face::check::known_face(ed, name)
            {
                problems.push(format!("unknown face {name}"));
            }
        }
        ed.set_phase(CorePhase::Running);
    });
    h.startup_done();
    let errors = h.update(|cx| {
        let ed = cx.editor();
        for unknown in unknown_commands(ed) {
            problems.push(format!("unknown command in {unknown}"));
        }
        // Option appliers log tagged messages. Failing hooks leave their traces in Errors.
        for line in ed.messages.lines().filter(|line| line.contains("[ned][error]")) {
            problems.push(line.to_string());
        }
        ed.buffers.by_name(ERRORS_BUFFER)
    });
    if let Some(buffer) = errors {
        h.update(|cx| cx.editor().flush(buffer));
        problems.push(h.buffer(ERRORS_BUFFER));
    }
    if problems.is_empty() {
        Ok(h)
    } else {
        Err(problems.join("\n"))
    }
}

// Check after init.lua runs because bindings can name commands defined later.
fn unknown_commands(ed: &Editor) -> Vec<String> {
    let mut unknown = common::unknown_bindings(ed, OwnerClass::User);
    for option in [
        jumps::COMMANDS.name,
        KEEP_OPEN.name,
        PROMPT_COMMAND_LAYOUTS.name,
        PICKER_COMMAND_PREVIEWS.name,
    ] {
        let id = ed.reg.options.id(option).expect("command option");
        let Some((value, _)) = store::held(ed, id, &OptScope::Global) else {
            continue;
        };
        let mut check = |name: &str| {
            if !common::is_command(ed, name) {
                unknown.push(format!("{option}: {name}"));
            }
        };
        match value {
            Value::Map(table) => table.keys().for_each(|name| check(name)),
            Value::List(list) => list
                .iter()
                .filter_map(Value::as_str)
                .filter(|name| option != KEEP_OPEN.name || !name.ends_with('*'))
                .for_each(check),
            _ => panic!("unexpected value for {option}"),
        }
    }
    unknown
}

fn active_scheme(h: &mut Harness) -> Value {
    common::eval_lua(
        h,
        "active scheme",
        r#"return require("ned.layouts").active()"#.into(),
    )
    .expect("the layouts")
}

#[test]
fn the_key_examples_load_in_init_lua() {
    for (name, source) in common::KEY_INIT_EXAMPLES {
        let mut h = check_init(source, None).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(active_scheme(&mut h), Value::from("emacs"), "{name}");
    }
}
