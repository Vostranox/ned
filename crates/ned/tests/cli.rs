// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod support;

use std::fs;
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use ned_api_proto::client::{SOCKET_ENV, TOKEN_ENV};
use support::{Private, fonts_conf, gui};

fn ned_editor(private: &Private, args: &[&str]) -> Command {
    let mut cmd = Command::new(gui());
    private.isolate(&mut cmd);
    cmd.args(args)
        .current_dir(private.project())
        .env("FONTCONFIG_FILE", fonts_conf());
    cmd
}

fn check_config(private: &Private) -> Output {
    let mut cmd = ned_editor(private, &["--check-config", "--json"]);
    support::output_within(&mut cmd, Duration::from_secs(15)).expect("the checker exits")
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn a_reader_can_stop_before_the_end_of_a_report() {
    let private = Private::new("closed-pipe").expect("a private directory");
    let mut schema = Command::new(support::cli());
    private.isolate(&mut schema);
    schema.args(["api", "schema"]);

    for mut cmd in [schema, ned_editor(&private, &["--print-defaults", "toml"])] {
        let (reader, writer) = std::io::pipe().expect("a pipe");
        drop(reader);
        let out = cmd.stdout(writer).output().expect("run the command");
        assert!(out.status.success(), "{cmd:?}: {}", stderr(&out));
    }
}

#[test]
fn explorer_can_read_the_product_name_from_the_standalone_editor() {
    if !ned_platform::RUNNING_ON_WINDOWS {
        return;
    }
    let private = Private::new("product-name").expect("a private directory");
    let mut shell = Command::new("powershell.exe");
    private.isolate(&mut shell);
    let out = shell
        .env("NED_TEST_EXECUTABLE", gui())
        .args(["-NoProfile", "-NonInteractive", "-Command",
            "$v = (Get-Item -LiteralPath $env:NED_TEST_EXECUTABLE).VersionInfo; $v.FileDescription; $v.ProductName"])
        .output()
        .expect("PowerShell reads the executable metadata");
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(
        stdout(&out).lines().collect::<Vec<_>>(),
        [ned_platform::PRODUCT_NAME; 2]
    );
}

/// Tests run in an editor terminal inherit `NED_SOCKET` and `NED_TOKEN` from the host.
#[test]
fn an_isolated_run_reaches_no_editor_that_hosts_the_tests() {
    let private = Private::new("isolate-host").expect("a private directory");
    let mut cmd = Command::new(gui());
    for var in [SOCKET_ENV, TOKEN_ENV] {
        cmd.env(var, "the hosting editor's");
    }
    private.isolate(&mut cmd);
    for var in [SOCKET_ENV, TOKEN_ENV] {
        let value = cmd
            .get_envs()
            .find(|(name, _)| *name == var)
            .map(|(_, value)| value);
        assert_eq!(value, Some(None), "{var} is removed");
    }
}

#[test]
fn a_check_s_directories_are_private_to_its_user() {
    let private = Private::new("private").expect("a private directory");
    for dir in [private.root(), private.run()] {
        let private = ned_platform::test_tools::private_to_owner(dir).expect("its access");
        assert_ne!(private, Some(false), "{} is open to others", dir.display());
    }
}

#[test]
fn a_fixture_s_git_selects_no_other_repository() {
    let private = Private::new("git").expect("a private directory");
    let cmd = support::fixture_git(&private.project());
    for name in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"] {
        assert!(
            cmd.get_envs().any(|(var, value)| var == name && value.is_none()),
            "{name} is removed"
        );
    }
    assert!(
        cmd.get_envs()
            .any(|(var, value)| var == "GIT_CEILING_DIRECTORIES" && value == Some(private.root().as_os_str())),
        "discovery stops above the project"
    );
}

#[test]
fn check_config_reports_refused_manifests_before_package_code_runs() {
    let private = Private::new("check-manifests").expect("a private directory");
    for (name, text) in [("far", "ned = '>=9'"), ("bad", "@")] {
        let dir = private.config().join(name);
        fs::create_dir_all(&dir).expect("package directory");
        fs::write(dir.join("ned-plugin.toml"), format!("name = '{name}'\n{text}\n")).expect("manifest");
    }
    private
        .init_lua("ned.pkg.add { 'far', dir = 'far' }\nned.pkg.add { 'file:bad' }\n")
        .expect("init.lua");
    let failed = check_config(&private);
    assert_eq!(failed.status.code(), Some(1), "{}", stderr(&failed));
    let report: serde_json::Value = serde_json::from_str(&stdout(&failed)).expect("JSON");
    assert_eq!(report["ok"], false);
    let units = report["units"].as_array().expect("units");
    for (name, why) in [
        ("pkg:far", "far/ned-plugin.toml: far needs the ned API >=9"),
        ("package bad", "bad/ned-plugin.toml: line 2, column 2"),
    ] {
        let unit = units.iter().find(|u| u["unit"] == name).expect("package");
        assert_eq!(unit["status"], "error");
        let error = unit["error"].as_str().expect("reason");
        assert!(error.contains(why), "{error}");
    }
}

#[test]
fn check_config_reports_a_conflicting_dependency_once() {
    let private = Private::new("check-dependency").expect("a private directory");
    for name in ["a/lib", "b/lib", "tool"] {
        fs::create_dir_all(private.config().join(name)).expect("package directory");
    }
    private
        .init_lua("ned.pkg.add { 'file:a/lib' }\nned.pkg.add { 'file:tool', deps = { 'file:b/lib' } }\n")
        .expect("init.lua");
    let failed = check_config(&private);
    assert_eq!(failed.status.code(), Some(1), "{}", stderr(&failed));
    let report: serde_json::Value = serde_json::from_str(&stdout(&failed)).expect("JSON");
    let units = report["units"].as_array().expect("units");
    let mut tools = units.iter().filter(|u| u["unit"] == "package tool");
    let tool = tools.next().expect("failed dependent");
    assert_eq!(tool["status"], "error");
    let error = tool["error"].as_str().expect("reason");
    assert!(
        error.contains("tool: dependency lib: different source"),
        "{error}"
    );
    assert!(tools.next().is_none());
}

#[test]
fn check_config_reports_an_unknown_command_in_a_package_callback() {
    let private = Private::new("check-package-keys").expect("a private directory");
    let lua = private.config().join("tools/lua");
    fs::create_dir_all(&lua).expect("package directory");
    fs::write(lua.join("tools.lua"), "return {}").expect("package module");
    private
        .init_lua(
            r#"ned.pkg.add { "tools", dir = "tools", config = function()
  ned.keys.set("global", "C-x C-s", "file.svae")
end }"#,
        )
        .expect("init.lua is written");
    let failed = check_config(&private);
    assert_eq!(failed.status.code(), Some(1), "{}", stderr(&failed));
    let report: serde_json::Value = serde_json::from_str(&stdout(&failed)).expect("the report is JSON");
    assert_eq!(report["ok"], false);
    let diagnostics = report["diagnostics"].as_array().expect("diagnostics");
    assert!(
        diagnostics.iter().any(|d| {
            d["level"] == "error"
                && d["where"] == "init.lua:2"
                && d["message"] == "unknown command `file.svae` for global C-x C-s"
        }),
        "{report}"
    );
}

#[test]
fn check_config_reports_the_startup_files() {
    let private = Private::new("check").expect("a private directory");
    private
        .init_lua("ned.command.define(\"broken\", { doc = \"d\", run = function() end })\nerror(\"boom\")\n")
        .expect("init.lua is written");
    let failed = check_config(&private);
    assert_eq!(failed.status.code(), Some(1), "{}", stderr(&failed));
    let report: serde_json::Value = serde_json::from_str(&stdout(&failed)).expect("the report is JSON");
    assert_eq!(report["ok"], false);
    assert_eq!(report["units"][0]["unit"], "scheme emacs");
    let init = &report["units"][1];
    assert_eq!(init["unit"], "init.lua");
    assert_eq!(init["status"], "error");
    assert_eq!(init["rolled_back"]["commands"], 1);
}

fn unit_statuses(report: &serde_json::Value) -> Vec<(String, String)> {
    report["units"]
        .as_array()
        .map(|units| {
            units
                .iter()
                .map(|u| {
                    (
                        u["unit"].as_str().unwrap_or_default().to_owned(),
                        u["status"].as_str().unwrap_or_default().to_owned(),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn check_config_runs_a_user_scheme_and_falls_back_to_emacs_when_it_fails() {
    let private = Private::new("scheme").expect("a private directory");
    let schemes = private.config().join("keys");
    fs::create_dir_all(&schemes).expect("the schemes' directory");
    fs::write(
        private.config().join("settings.toml"),
        "[keys]\nscheme = \"mine\"\n",
    )
    .expect("settings.toml is written");
    let scheme = schemes.join("mine.lua");
    fs::write(
        &scheme,
        "return { inherits = \"emacs\", maps = { global = { [\"<f9>\"] = \"help.lossage\" } } }\n",
    )
    .expect("the scheme is written");
    let ok = check_config(&private);
    assert!(ok.status.success(), "{}", stderr(&ok));
    let report: serde_json::Value = serde_json::from_str(&stdout(&ok)).expect("the report is JSON");
    let ran = |name: &str, status: &str| (name.to_owned(), status.to_owned());
    assert_eq!(
        unit_statuses(&report),
        [ran("settings.toml", "ok"), ran("scheme mine", "ok")]
    );
    fs::write(
        &scheme,
        "attempts = (attempts or 0) + 1\nerror('broken scheme')\n",
    )
    .expect("the scheme is written");
    private
        .init_lua("assert(attempts == 1)\nned.opt.keys.scheme = \"emacs\"\n")
        .expect("init.lua is written");
    let failed = check_config(&private);
    assert_eq!(failed.status.code(), Some(1), "{}", stderr(&failed));
    let report: serde_json::Value = serde_json::from_str(&stdout(&failed)).expect("the report is JSON");
    assert_eq!(
        unit_statuses(&report),
        [
            ran("settings.toml", "ok"),
            ran("scheme mine", "error"),
            ran("scheme emacs", "ok"),
            ran("init.lua", "ok")
        ],
        "init.lua cannot hide the failed scheme or its fallback"
    );
}

#[test]
fn check_config_reports_errors_and_timeouts_in_a_scheme_chosen_by_init() {
    let private = Private::new("switch").expect("a private directory");
    let schemes = private.config().join("keys");
    fs::create_dir_all(&schemes).expect("the schemes' directory");
    private
        .init_lua("ned.opt.keys.scheme = 'mine'\n")
        .expect("init.lua");
    for (source, status) in [
        ("error('broken scheme')", "error"),
        ("while true do end", "timeout"),
    ] {
        fs::write(schemes.join("mine.lua"), source).expect("the scheme");
        let out = check_config(&private);
        assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
        let report: serde_json::Value = serde_json::from_slice(&out.stdout).expect("the report is JSON");
        assert_eq!(report["ok"], false);
        assert_eq!(report["units"][2]["unit"], "scheme mine");
        assert_eq!(report["units"][2]["status"], status);
    }
}

#[cfg(feature = "offscreen")]
#[test]
fn render_draws_a_scenes_last_frame_offscreen() {
    let private = Private::new("render").expect("a private directory");
    let area = private.root().join("tests/scenes/cli");
    fs::create_dir_all(&area).expect("the scene directory");
    let scene = area.join("typed.lua");
    fs::write(&scene, "local t = ned.test\nt.type \"rendered\"\n").expect("a scene");
    let png = private.root().join("typed.png");
    let out = ned_editor(
        &private,
        &[
            "--render",
            scene.to_str().expect("a UTF-8 path"),
            "--size",
            "40x10",
            "--fonts-conf",
            fonts_conf().to_str().expect("a UTF-8 path"),
            "--out",
            png.to_str().expect("a UTF-8 path"),
        ],
    )
    .output()
    .expect("ned-editor runs");
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("ned-editor: rendering on "),
        "the adapter is named: {}",
        stderr(&out)
    );
    let image = ned_render::Image::read_png(&png).expect("the PNG reads");
    assert_eq!(
        (image.width(), image.height()),
        (336 + 2 * 4, 10 * 20 + 2 * 4),
        "40 x 10 cells of the font's true advance, 8.4 px, and 20 px, within the window's \
         padding, 4 px on each side (`frame.padding_x`, `frame.padding_y`)"
    );
}

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn a_restart_onto_another_runtime_directory_answers_where_its_client_asked() {
    use ned_api_proto::client::Client;
    use ned_api_proto::frame::FrameNewParams;
    use ned_api_proto::methods::{Empty, FrameNew, ServerDetails};
    use ned_platform::ipc::instance;

    if !ned_platform::test_tools::unix_only("a restart keeps the process") {
        return;
    }
    let private = Private::new("restart-dir").expect("private directories");
    let mut cmd = Command::new(gui());
    private.isolate(&mut cmd);
    cmd.arg("--fg-daemon")
        .current_dir(private.project())
        .env("FONTCONFIG_FILE", fonts_conf())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let daemon = Daemon(cmd.spawn().expect("the daemon starts"));
    let dir = instance::socket_dir(&private.run().join(private.app()), private.app());
    let endpoint = instance::endpoint(&dir, instance::PRIMARY);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime");
    let details = |ready: &dyn Fn(&ned_api_proto::frame::ServerInfoResult) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let info = rt.block_on(async {
                let client = Client::connect(&endpoint).await.ok()?;
                client.request::<ServerDetails>(&Empty {}).await.ok()
            });
            if let Some(info) = info.filter(|info| ready(info)) {
                return info;
            }
            assert!(Instant::now() < deadline, "no server answers on {endpoint}");
            thread::sleep(Duration::from_millis(50));
        }
    };
    let first = details(&|_| true);
    assert_eq!(first.pid, daemon.0.id());
    if first.no_display.is_none() {
        eprintln!("skipped: this system always has a display");
        return;
    }
    let other = private.root().join("other-session");
    ned_platform::ipc::prepare_private_dir(&other).expect("another runtime directory");
    let restart = FrameNewParams {
        restart: true,
        display: [
            ("XDG_RUNTIME_DIR".to_owned(), other.display().to_string()),
            ("WAYLAND_DISPLAY".to_owned(), "wayland-gone".to_owned()),
        ]
        .into(),
        ..FrameNewParams::default()
    };
    // The server can close the connection before its answer arrives.
    let _ = rt.block_on(async {
        let client = Client::connect(&endpoint).await.expect("the server listens");
        client.request::<FrameNew>(&restart).await
    });
    let again = details(&|info| info.no_display != first.no_display);
    assert_eq!(again.pid, first.pid, "the same process");
}
