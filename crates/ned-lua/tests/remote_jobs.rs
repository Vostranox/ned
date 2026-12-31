// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(
    clippy::expect_used,
    clippy::disallowed_methods,
    reason = "test fixtures and assertions"
)]

use std::time::Duration;

use ned_app::headless::{Harness, HarnessOpts, ext::proc};
use ned_core::cx::AsyncCx;
use ned_core::project::{ProjectRoot, config};
use ned_core::value::Value;
use ned_lua::Vm;

const LIMIT: Duration = Duration::from_secs(10);

// Delay recording the group signal to simulate a slow SSH connection.
const SSH: &str = r#"#!/bin/sh
for line do :; done
case "$line" in
    *'kill -s '*) sleep 1; printf '%s' "$line" > "$(dirname "$0")/signal" ;;
    *) exec /bin/sh -c "$line" ;;
esac
"#;

fn lua(core: &AsyncCx, code: &str) -> Value {
    Vm::of(core)
        .expect("Lua")
        .eval(core, "remote.lua", code)
        .expect("Lua job")
}

#[test]
fn remote_lua_jobs_can_unset_project_variables_and_stop_without_a_stdout_callback() {
    if !ned_platform::test_tools::unix_only("The private ssh program is a shell script.") {
        return;
    }
    let mut h = Harness::new(HarnessOpts {
        services: proc::services(),
        files: vec![
            ("ssh".into(), SSH.into()),
            (
                ".ned/project.toml".into(),
                "[env]\nPROJECT_COLOUR = 'green'\n".into(),
            ),
        ],
        ..HarnessOpts::default()
    })
    .expect("editor");
    let dir = h.fixture().dir().to_owned();
    ned_platform::test_tools::set_mode(&dir.join("ssh"), 0o755).expect("executable");
    let cwd = format!("/ssh:box:{}", dir.display());
    h.core()
        .services()
        .env
        .set_exec_path(vec![dir.clone().into()], Vec::new());
    let root = ProjectRoot {
        dir: cwd.clone().into(),
        name: "project".into(),
    };
    let init = format!("cwd = {cwd:?}; ned.opt.project.trusted_dirs = {{ cwd }}");
    h.run("trusted project", move |core| async move {
        lua(&core, &init);
        config::load(&core, &root).await.expect("project files");
    });
    h.wait_for(
        |h| {
            h.core()
                .read(|r| !config::environment(r.editor(), cwd.as_ref()).is_empty())
                .unwrap_or(false)
        },
        LIMIT,
    )
    .expect("trusted project environment");

    h.run("remote jobs", |core| async move {
        lua(
            &core,
            r#"
            ned.spawn(function()
                original = ned.job.run({"sh", "-c", "printf %s \"$PROJECT_COLOUR\""}, {cwd = cwd}).stdout
                colour = ned.job.run({"sh", "-c", "printf %s \"$PROJECT_COLOUR\""},
                    {cwd = cwd, env = {PROJECT_COLOUR = false}}).stdout
                job = ned.job.spawn {
                    cwd = cwd, cmd = {"sh", "-c", "printf ignored; echo $$ >&2; exec sleep 30"},
                    on_stderr = function(s)
                        pending = (pending or "") .. s
                        pid = tonumber(pending:match("^(%d+)\r?\n") or "")
                    end,
                    on_exit = function() done = true end,
                }
            end)
        "#,
        );
    });
    h.wait_for(|h| matches!(lua(h.core(), "return pid"), Value::Int(_)), LIMIT)
        .expect("job running");
    let Value::Int(pid) = lua(h.core(), "return pid") else {
        unreachable!()
    };
    h.run("stop job", |core| async move {
        lua(&core, "job:terminate()");
    });
    h.wait_for(
        |h| matches!(lua(h.core(), "return done"), Value::Bool(true)),
        LIMIT,
    )
    .expect("job ended");
    // A shutdown waits until the jobs are idle: by then the group's TERM is sent.
    let jobs = h.core().services().jobs.clone();
    h.wait_for(|_| jobs.is_drained(), LIMIT).expect("jobs idle");
    let line = std::fs::read_to_string(dir.join("signal")).unwrap_or_default();
    assert!(signalled(&line, pid), "idle before the TERM was sent: {line:?}");
    assert_eq!(lua(h.core(), "return original").as_str(), Some("green"));
    assert_eq!(lua(h.core(), "return colour").as_str(), Some(""));
    h.wait_for(
        |_| std::fs::read_to_string(dir.join("signal")).is_ok_and(|line| signalled(&line, pid)),
        LIMIT,
    )
    .expect("TERM sent to the announced group");
}

fn signalled(line: &str, pid: i64) -> bool {
    let mut args = line.split_whitespace().rev().map(|s| s.trim_matches('\''));
    args.next() == Some(pid.to_string().as_str()) && args.next() == Some("TERM")
}
