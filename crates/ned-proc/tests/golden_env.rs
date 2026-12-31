// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use ned_proc::{ChildContext, EnvPolicy, PtyProfile, Reach};

enum Transport {
    Pipes,
    Pty(PtyProfile),
}

struct Case {
    name: &'static str,
    context: ChildContext,
    transport: Transport,
    extra: &'static [(&'static str, Option<&'static str>)],
}

const CASES: &[Case] = &[
    Case {
        name: "term",
        context: ChildContext::Term,
        transport: Transport::Pty(PtyProfile::Xterm256),
        extra: &[
            ("NED_TERMINAL", Some("t7")),
            ("NED_TOKEN", Some("feedfacefeedfacefeedfacefeedface")),
        ],
    },
    Case {
        name: "agent",
        context: ChildContext::Agent,
        transport: Transport::Pty(PtyProfile::Xterm256),
        extra: &[],
    },
    Case {
        name: "compile",
        context: ChildContext::Compile,
        transport: Transport::Pty(PtyProfile::Dumb),
        // What `ned-compile` passes for a `compile.environment` of `{"NO_COLOR=1"}`.
        extra: &[("NO_COLOR", Some("1"))],
    },
    Case {
        name: "compile-rich",
        context: ChildContext::Compile,
        transport: Transport::Pty(PtyProfile::Xterm256),
        extra: &[],
    },
    Case {
        name: "job",
        context: ChildContext::Job,
        transport: Transport::Pipes,
        extra: &[],
    },
    Case {
        name: "git",
        context: ChildContext::Git,
        transport: Transport::Pipes,
        extra: &[("GIT_OPTIONAL_LOCKS", Some("0")), ("EDITOR", None)],
    },
    Case {
        name: "lsp",
        context: ChildContext::Lsp,
        transport: Transport::Pipes,
        extra: &[],
    },
];

impl Case {
    fn build(&self, policy: &EnvPolicy, extra: &[(OsString, Option<OsString>)]) -> Vec<(OsString, OsString)> {
        match self.transport {
            Transport::Pipes => policy.build(self.context, extra),
            Transport::Pty(profile) => policy.build_for_pty(self.context, profile, extra),
        }
    }
}

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/data/proc/env")
}

fn parse(text: &str) -> Vec<(OsString, OsString)> {
    text.lines()
        .filter_map(|line| line.split_once('='))
        .map(|(name, value)| (OsString::from(name), OsString::from(value)))
        .collect()
}

fn render(env: &[(OsString, OsString)]) -> String {
    env.iter()
        .map(|(name, value)| format!("{}={}\n", name.to_string_lossy(), value.to_string_lossy()))
        .collect()
}

fn policy() -> EnvPolicy {
    let base = std::fs::read_to_string(fixtures().join("base.env")).expect("the base fixture");
    let policy = EnvPolicy::new(parse(&base));
    policy.set_user_var("EDITOR", Some("emacsclient".into()));
    policy.set_user_var("LESS", None);
    policy.set_user_var("RUST_BACKTRACE", Some("1".into()));
    let exports: &[(&str, &str, Reach)] = &[
        ("NED_SOCKET", "/run/user/1000/ned/default.sock", Reach::ALL),
        ("NED_BIN", "/usr/bin/ned", Reach::ALL),
        ("EDITOR", "/usr/bin/ned-edit", Reach::ALL),
        ("VISUAL", "/usr/bin/ned-edit", Reach::ALL),
        ("GIT_EDITOR", "/usr/bin/ned-edit", Reach::ALL),
        ("GIT_SEQUENCE_EDITOR", "/usr/bin/ned-edit", Reach::ALL),
        ("GIT_ASKPASS", "/usr/bin/ned-askpass", Reach::ALL),
        ("SSH_ASKPASS", "/usr/bin/ned-askpass", Reach::ALL),
        ("CLAUDE_CODE_SSE_PORT", "41234", Reach::TERMINALS),
        (
            "CLAUDE_CODE_PLUGIN_DIRS",
            "/home/user/.local/share/ned/integrations/claude",
            Reach::TERMINALS,
        ),
    ];
    for (name, value, reach) in exports {
        policy.export(*name, Some((*value).into()), *reach);
    }
    policy
}

#[test]
fn every_context_gets_its_environment() {
    let policy = policy();
    let bless = std::env::var_os("NED_BLESS").is_some_and(|v| v == "1");
    let mut differ = Vec::new();
    for case in CASES {
        let extra: Vec<(OsString, Option<OsString>)> = case
            .extra
            .iter()
            .map(|(name, value)| (OsString::from(name), value.map(OsString::from)))
            .collect();
        let actual = render(&case.build(&policy, &extra));
        let name = case.name;
        let golden = fixtures().join(format!("{name}.env"));
        let version = env!("CARGO_PKG_VERSION");
        if bless {
            let actual = actual
                .replace(&format!("INSIDE_NED={version},"), "INSIDE_NED=@VERSION@,")
                .replace(
                    &format!("TERM_PROGRAM_VERSION={version}\n"),
                    "TERM_PROGRAM_VERSION=@VERSION@\n",
                );
            std::fs::write(&golden, &actual).expect("the golden is written");
            continue;
        }
        let expected = std::fs::read_to_string(&golden)
            .unwrap_or_else(|e| panic!("cannot read {} ({e}); bless with NED_BLESS=1", golden.display()))
            .replace("@VERSION@", version);
        if actual != expected {
            differ.push(format!(
                "{name}: differs from {}\n--- expected ---\n{expected}--- actual ---\n{actual}",
                golden.display()
            ));
        }
    }
    assert!(differ.is_empty(), "{}", differ.join("\n"));
}

#[test]
fn no_value_of_a_scrubbed_variable_reaches_any_child() {
    let policy = policy();
    for case in CASES {
        for (name, value) in &case.build(&policy, &[]) {
            let value = value.to_string_lossy();
            assert!(
                !["secret-token", "outer.sock", "tmux-1000", "12345"]
                    .iter()
                    .any(|leak| value.contains(leak)),
                "{} = {value}",
                name.to_string_lossy()
            );
        }
    }
}
