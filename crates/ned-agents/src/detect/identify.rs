// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Identify the agent in a terminal's foreground job. Use script paths for generic runtimes.
//! The two Hermes installer launchers have distinct Python signatures.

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
    if python(&name) && hermes_launcher(&words[1..]) {
        return Some("hermes".to_owned());
    }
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

/// Match the installer setup and interactive entry point from herdr #4910 and #5068.
/// The repair routine can change independently of the interactive launcher.
fn hermes_launcher(args: &[String]) -> bool {
    let [isolation, flag, source, rest @ ..] = args else {
        return false;
    };
    if isolation != "-I"
        || flag != "-c"
        || matches!(
            rest.first().map(String::as_str),
            Some("--run-module" | "--print-runtime-command")
        )
    {
        return false;
    }
    let mut lines = source.lines();
    if lines.next() != Some("import os, re, sys")
        || lines.next_back() != Some("sys.exit(main())")
        || lines.next_back() != Some(r"sys.argv[0] = re.sub(r'(-script\.pyw|\.exe)?$', '', sys.argv[0])")
        || lines.next_back() != Some("from hermes_cli.main import main")
    {
        return false;
    }
    let mut setup = lines.peekable();
    let repair = setup
        .next_if(|line| {
            line.strip_prefix("import contextlib, hashlib, io, pathlib, shutil, subprocess")
                .is_some_and(|tail| tail.is_empty() || tail.starts_with(", "))
        })
        .is_some();
    if setup.next() != Some("os.environ.pop('PYTHONHOME', None)")
        || setup.next() != Some("os.environ.pop('PYTHONPATH', None)")
    {
        return false;
    }
    let Some(root) = setup
        .next()
        .and_then(|line| line.strip_prefix("sys.path.insert(0, '")?.strip_suffix("')"))
    else {
        return false;
    };
    if !root.starts_with('/') || root.contains(['\'', '\\', '\r']) {
        return false;
    }
    let (start, bootstrap) = if repair {
        ("def _hermes_closure_repair():", "    import hermes_bootstrap")
    } else {
        (
            "if sys.argv[1:2] == ['--print-runtime-command']: sys.dont_write_bytecode = True",
            "import hermes_bootstrap",
        )
    };
    let print = format!("    print_runtime_command(Path('{root}'), sys.argv[2:])");
    setup.next() == Some(start)
        && setup.any(|line| line == "if sys.argv[1:2] == ['--print-runtime-command']:")
        && setup.any(|line| line == print)
        && setup.any(|line| line == bootstrap)
        && setup.any(|line| line == "if sys.argv[1:2] == ['--run-module']:")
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
    fn only_the_interactive_hermes_installers_identify_python_code() {
        let python = "/tools/python3.14";
        for repair in [false, true] {
            let (imports, setup, bootstrap) = if repair {
                (
                    "import contextlib, hashlib, io, pathlib, shutil, subprocess, warnings\n",
                    "def _hermes_closure_repair():\n    pass",
                    "if True:\n    import hermes_bootstrap",
                )
            } else {
                (
                    "",
                    "if sys.argv[1:2] == ['--print-runtime-command']: sys.dont_write_bytecode = True",
                    "import hermes_bootstrap",
                )
            };
            let source = format!(
                r"import os, re, sys
{imports}os.environ.pop('PYTHONHOME', None)
os.environ.pop('PYTHONPATH', None)
sys.path.insert(0, '/opt/my install')
{setup}
if sys.argv[1:2] == ['--print-runtime-command']:
    print_runtime_command(Path('/opt/my install'), sys.argv[2:])
{bootstrap}
if sys.argv[1:2] == ['--run-module']:
    pass
from hermes_cli.main import main
sys.argv[0] = re.sub(r'(-script\.pyw|\.exe)?$', '', sys.argv[0])
sys.exit(main())
"
            );
            assert_eq!(
                of(&[python, "-I", "-c", &source, "--resume", "a"]).as_deref(),
                Some("hermes")
            );
            for helper in ["--run-module", "--print-runtime-command"] {
                assert_eq!(of(&[python, "-I", "-c", &source, helper]), None);
            }
            for other in [
                source.replace("hermes_bootstrap", "another_tool"),
                source.replace("sys.exit(main())", "sys.exit(0)"),
                source.replacen("/opt/my install", "/other", 1),
                format!("# example\n{source}"),
            ] {
                assert_eq!(of(&[python, "-I", "-c", &other]), None);
            }
            assert_eq!(of(&[python, "-c", &source]), None);
            assert_eq!(of(&["sh", "-I", "-c", &source]), None);
        }
        assert_eq!(
            of(&[python, "-I", "-c", "from hermes_cli.main import main\nmain()"]),
            None
        );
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
