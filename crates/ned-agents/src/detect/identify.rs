// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Identify the agent in a terminal's foreground job. For generic runtimes use the script
//! path, ignoring evaluated code and module names.

use std::ffi::OsString;

use ned_core::registry::{RegisterError, Registrar};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Agent {
    pub label: &'static str,
    pub manifest: &'static str,
    pub executable: &'static str,
    pub aliases: &'static [&'static str],
}

/// Agent labels, executables and aliases follow herdr's agent table.
pub const AGENTS: [Agent; 22] = [
    entry("amp", "amp", "amp", &["amp-local"]),
    entry("agy", "antigravity", "agy", &["antigravity", "antigravity-cli"]),
    entry("claude", "claude", "claude", &["claude-code"]),
    entry("cline", "cline", "cline", &[".cline"]),
    entry("codex", "codex", "codex", &[]),
    entry("cursor", "cursor", "cursor-agent", &["cursor-agent"]),
    entry("devin", "devin", "devin", &["devin-cli", "devin cli"]),
    entry("droid", "droid", "droid", &[]),
    entry("gemini", "gemini", "gemini", &[]),
    entry(
        "copilot",
        "github-copilot",
        "copilot",
        &["github-copilot", "ghcs"],
    ),
    entry("grok", "grok", "grok", &["grok-build"]),
    entry("hermes", "hermes", "hermes", &["hermes-agent"]),
    entry("kilo", "kilo", "kilo", &["kilo-code", "kilo code"]),
    entry("kimi", "kimi", "kimi", &["kimi-code", "kimi code"]),
    entry("kiro", "kiro", "kiro-cli", &["kiro-cli"]),
    entry("letta", "letta", "letta", &["letta-code", "letta code"]),
    entry("maki", "maki", "maki", &[]),
    entry("muse", "muse", "muse", &["muse-code", "muse-cli"]),
    entry("opencode", "opencode", "opencode", &["opencode2", "open-code"]),
    entry("pi", "pi", "pi", &[]),
    entry(
        "qodercli",
        "qodercli",
        "qodercli",
        &["qoderclicn", "qoder", "qodercn"],
    ),
    entry("qwen", "qwen", "qwen", &["qwen-code", "qwen code"]),
];

const fn entry(
    label: &'static str,
    manifest: &'static str,
    executable: &'static str,
    aliases: &'static [&'static str],
) -> Agent {
    Agent {
        label,
        manifest,
        executable,
        aliases,
    }
}

pub fn agent(name: &str) -> Option<&'static Agent> {
    AGENTS
        .iter()
        .find(|a| a.label == name || a.executable == name || a.aliases.contains(&name))
}

/// Package paths match by their last components.
const PACKAGE_PATHS: [(&[&str], &str); 6] = [
    (
        &["node_modules", "@anthropic-ai", "claude-code", "cli.js"],
        "claude",
    ),
    (
        &["node_modules", "@github", "copilot", "npm-loader.js"],
        "copilot",
    ),
    (&["node_modules", "@github", "copilot", "index.js"], "copilot"),
    (&["node_modules", "@openai", "codex", "bin", "codex.js"], "codex"),
    (
        &["node_modules", "@google", "gemini-cli", "dist", "index.js"],
        "gemini",
    ),
    (
        &["node_modules", "@qwen-code", "qwen-code", "dist", "index.js"],
        "qwen",
    ),
];

pub fn identify(argv: &[OsString], known: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    let words: Vec<String> = argv.iter().map(|w| w.to_string_lossy().into_owned()).collect();
    let first = words.first()?;
    let name = lookup_name(first);
    if generic(&name) {
        return script(&name, &words).and_then(|token| from_token(&token, known));
    }
    from_token(first, known)
}

fn from_token(token: &str, known: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    let token = token.trim_matches(['"', '\'']);
    if token.is_empty() || token.starts_with('-') {
        return None;
    }
    let name = lookup_name(token);
    if let Some(agent) = agent(&name) {
        return Some(agent.label.to_owned());
    }
    if muse_versioned(&name) {
        return Some("muse".to_owned());
    }
    package_path(token).or_else(|| known(&name))
}

fn lookup_name(token: &str) -> String {
    let base = token
        .rsplit(['/', '\\'])
        .find(|part| !part.is_empty())
        .unwrap_or(token);
    let mut name = base.trim().to_lowercase();
    for suffix in [".exe", ".cmd", ".bat", ".ps1", ".js"] {
        if let Some(stem) = name.strip_suffix(suffix) {
            name = stem.to_owned();
            break;
        }
    }
    name
}

/// Muse's launcher execs `muse-bin-<version>`: a digit right after the prefix.
fn muse_versioned(name: &str) -> bool {
    name.strip_prefix("muse-bin-")
        .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
}

fn package_path(token: &str) -> Option<String> {
    let parts: Vec<&str> = token.split(['/', '\\']).collect();
    PACKAGE_PATHS
        .iter()
        .find(|(suffix, _)| {
            parts.len() >= suffix.len()
                && parts[parts.len() - suffix.len()..]
                    .iter()
                    .zip(suffix.iter())
                    .all(|(a, b)| a.eq_ignore_ascii_case(b))
        })
        .map(|(_, label)| (*label).to_owned())
}

fn generic(name: &str) -> bool {
    python(name)
        || matches!(
            name,
            "sh" | "bash" | "zsh" | "fish" | "tmux" | "node" | "bun" | "cmd" | "powershell" | "pwsh"
        )
}

fn python(name: &str) -> bool {
    name.strip_prefix("python").is_some_and(|version| {
        version.is_empty()
            || version
                .split('.')
                .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
    })
}

fn script(name: &str, argv: &[String]) -> Option<String> {
    if matches!(name, "powershell" | "pwsh") {
        // Only -File names a script unambiguously. In particular, anything after -Command
        // (including another -File) can be part of the command it evaluates.
        let mut args = argv.iter().skip(1);
        while let Some(arg) = args.next() {
            match arg.to_ascii_lowercase().as_str() {
                "-file" | "-f" => return args.next().cloned(),
                "-executionpolicy" | "-ep" | "-windowstyle" | "-workingdirectory" => {
                    args.next()?;
                }
                "-nologo" | "-noprofile" | "-nop" | "-noexit" | "-noninteractive" | "-sta" | "-mta" => {}
                _ => return None,
            }
        }
        return None;
    }
    let (evals, modules): (&[&str], &[&str]) = match name {
        "node" | "bun" => (&["-e", "--eval", "-p", "--print"], &[]),
        "sh" | "bash" | "zsh" | "fish" => (&["-c"], &[]),
        _ if python(name) => (&["-c"], &["-m"]),
        _ => return None,
    };
    let mut args = argv.iter().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--" {
            return args.next().cloned();
        }
        if matches!(name, "sh" | "bash" | "zsh" | "fish")
            && arg
                .strip_prefix('-')
                .is_some_and(|flags| !flags.starts_with('-') && flags.contains('c'))
        {
            return None;
        }
        let flag =
            |f: &&str| arg == f || (!f.starts_with("--") && arg.starts_with(*f) && arg.len() > f.len());
        if evals.iter().any(flag) || modules.iter().any(flag) {
            return None;
        }
        if arg.starts_with('-') {
            if takes_value(arg) {
                args.next();
            }
            continue;
        }
        return Some(arg.clone());
    }
    None
}

fn takes_value(arg: &str) -> bool {
    matches!(
        arg,
        "-r" | "--require"
            | "--loader"
            | "--import"
            | "--experimental-loader"
            | "--inspect-port"
            | "-W"
            | "-X"
    )
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn of(argv: &[&str]) -> Option<String> {
        let argv: Vec<OsString> = argv.iter().map(OsString::from).collect();
        identify(&argv, &|name| (name == "mine").then(|| "mine".to_owned()))
    }

    #[test]
    fn runtimes_name_the_script_they_run() {
        assert_eq!(
            of(&[
                "node",
                "--no-warnings",
                "/usr/lib/node_modules/@anthropic-ai/claude-code/cli.js"
            ])
            .as_deref(),
            Some("claude")
        );
        assert_eq!(
            of(&["node.exe", r"C:\npm\node_modules\@github\copilot\npm-loader.js"]).as_deref(),
            Some("copilot")
        );
        assert_eq!(of(&["node", "-r", "x", "/opt/codex"]).as_deref(), Some("codex"));
        assert_eq!(of(&["bun", "/x/gemini"]).as_deref(), Some("gemini"));
        assert_eq!(of(&["python3.12", "/usr/bin/hermes"]).as_deref(), Some("hermes"));
        for python in ["python3", r"C:\Program Files\Python\python.exe"] {
            assert_eq!(of(&[python, "-I", r"C:\tools\claude"]).as_deref(), Some("claude"));
            assert_eq!(of(&[python, "-I", r"C:\tools\other", "claude"]), None);
        }
        assert_eq!(of(&["python3", "-m", "hermes"]), None);
        assert_eq!(of(&["sh", "-c", "claude"]), None);
        assert_eq!(of(&["sh", "--", "claude"]).as_deref(), Some("claude"));
        assert_eq!(of(&["node", "-e", "1"]), None);
        assert_eq!(of(&[]), None);
    }

    #[test]
    fn powershell_names_the_script_but_not_words_in_a_command() {
        let script = r"C:\agent tools\claude.ps1";
        assert_eq!(
            of(&[
                "powershell.exe",
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
                script,
            ])
            .as_deref(),
            Some("claude")
        );
        assert_eq!(of(&["pwsh", "-FILE", script]).as_deref(), Some("claude"));
        assert_eq!(of(&["pwsh", "-Command", "echo", "-File", script]), None);
        assert_eq!(of(&["powershell", "-c", script]), None);
        assert_eq!(of(&["pwsh", "-File", "other.ps1", script]), None);
    }
}
