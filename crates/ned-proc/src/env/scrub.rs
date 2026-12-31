// SPDX-License-Identifier: Apache-2.0
// Copyright (c) the herdr contributors (https://github.com/herdrdev/herdr), commit dec3156a6f795450d1b1b634f0a0d5cefd056ee3.
// Modifications Copyright (C) 2026 Vostranox: herdr's lists extended, prefixes, ned's own variables.

//! Based on herdr's `apply_pane_terminal_env` and `apply_pane_launch_env`.
//! Inherited session markers would make new agents appear nested in the launching session.

use crate::ChildContext;

/// The terminal or multiplexer ned was started from (herdr's list with additions).
/// Terminals get ned's own `TERM_PROGRAM` back.
const HOST_TERMINAL: &[&str] = &[
    "ITERM_SESSION_ID",
    "LC_TERMINAL",
    "LC_TERMINAL_VERSION",
    "WEZTERM_PANE",
    "KITTY_WINDOW_ID",
    "WT_SESSION",
    "TMUX",
    "TMUX_PANE",
    "STY",
    "ZELLIJ",
    "ZELLIJ_SESSION_NAME",
    "ZELLIJ_PANE_ID",
    "TERM_SESSION_ID",
    "VTE_VERSION",
    "INSIDE_EMACS",
    "GHOSTTY_RESOURCES_DIR",
    "GHOSTTY_BIN_DIR",
    "GHOSTTY_SHELL_FEATURES",
    "ALACRITTY_SOCKET",
    "ALACRITTY_WINDOW_ID",
    "TERM_PROGRAM",
    "TERM_PROGRAM_VERSION",
];

/// The markers of an agent session around ned (herdr's list with additions).
const AGENT_SESSION: &[&str] = &[
    "CODEX_THREAD_ID",
    "OMPCODE",
    "CLAUDECODE",
    "CLAUDE_PID",
    "CLAUDE_EFFORT",
    "GEMINI_CLI_IDE_SERVER_PORT",
];

const NED_OWN: &[&str] = &[
    "INSIDE_NED",
    "NED_SOCKET",
    "NED_BIN",
    "NED_TERMINAL",
    "NED_TOKEN",
    "NED_VK_RETRY",
];

/// Claude Code's session markers change between releases.
const PREFIXES: &[&str] = &["CLAUDE_CODE_", "HERDR_", "VSCODE_"];

/// Git exports the launching repository's state to hooks and editors. Only scrub the base,
/// so an explicit command setting such as a checkpoint index still takes effect.
fn git_local(name: &[u8]) -> bool {
    if !name.starts_with(b"GIT_") {
        return false;
    }
    const LOCAL: &[&str] = &[
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_CONFIG",
        "GIT_CONFIG_PARAMETERS",
        "GIT_CONFIG_COUNT",
        "GIT_OBJECT_DIRECTORY",
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_IMPLICIT_WORK_TREE",
        "GIT_GRAFT_FILE",
        "GIT_INDEX_FILE",
        "GIT_NO_REPLACE_OBJECTS",
        "GIT_REPLACE_REF_BASE",
        "GIT_PREFIX",
        "GIT_SHALLOW_FILE",
        "GIT_COMMON_DIR",
        "GIT_NAMESPACE",
        "GIT_LITERAL_PATHSPECS",
        "GIT_GLOB_PATHSPECS",
        "GIT_NOGLOB_PATHSPECS",
        "GIT_ICASE_PATHSPECS",
    ];
    LOCAL.iter().any(|s| name == s.as_bytes())
        || name.starts_with(b"GIT_CONFIG_KEY_")
        || name.starts_with(b"GIT_CONFIG_VALUE_")
}

pub(super) fn scrubbed(name: &[u8], context: ChildContext) -> bool {
    let folded;
    let name = if ned_platform::RUNNING_ON_WINDOWS && name.iter().any(u8::is_ascii_lowercase) {
        folded = name.to_ascii_uppercase();
        folded.as_slice()
    } else {
        name
    };
    [HOST_TERMINAL, AGENT_SESSION, NED_OWN]
        .iter()
        .any(|list| list.iter().any(|scrubbed| scrubbed.as_bytes() == name))
        || PREFIXES.iter().any(|prefix| name.starts_with(prefix.as_bytes()))
        || (context == ChildContext::Git && git_local(name))
}
