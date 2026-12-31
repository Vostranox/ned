// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

pub use ned_display::{Icon, IconShape};

use crate::buffer::Buffer;

pub const FILE: Icon = Icon::new("file", "\u{f016}", "");

pub const ERROR: Icon = Icon::new("error", "\u{f057}", "E");

pub const WARNING: Icon = Icon::new("warning", "\u{f071}", "W");

pub const INFO: Icon = Icon::new("info", "\u{f05a}", "I");

/// Codicons branch, paired with the worktree glyph.
pub const BRANCH: Icon = Icon::new("git-branch", "\u{ec6f}", "");

pub const WORKTREE: Icon = Icon::new("git-worktree", "\u{ec7e}", "wt");

/// Codicons sparkle for agents hidden from all tabs.
pub const AGENT: Icon = Icon::new("agent", "\u{ec10}", "•");

pub const SHARED: Icon = Icon::new("shared", "\u{ea70}", "shared");

pub const FILE_NAMES: &[(&str, Icon)] = &[
    ("Makefile", Icon::new("makefile", "\u{e673}", "")),
    ("Dockerfile", Icon::new("docker", "\u{f308}", "")),
    (".gitignore", Icon::new("git", "\u{e702}", "")),
    (".gitmodules", Icon::new("git", "\u{e702}", "")),
    (".gitattributes", Icon::new("git", "\u{e702}", "")),
];

pub const FILE_EXTENSIONS: &[(&str, Icon)] = &[
    ("rs", Icon::new("rust", "\u{e7a8}", "")),
    ("lua", Icon::new("lua", "\u{e620}", "")),
    ("el", Icon::new("emacs", "\u{e632}", "")),
    ("elc", Icon::new("emacs", "\u{e632}", "")),
    ("org", Icon::new("org", "\u{e633}", "")),
    ("md", Icon::new("markdown", "\u{e609}", "")),
    ("json", Icon::new("json", "\u{e60b}", "")),
    ("toml", Icon::new("toml", "\u{e6b2}", "")),
    ("yml", Icon::new("yaml", "\u{e6a8}", "")),
    ("yaml", Icon::new("yaml", "\u{e6a8}", "")),
    ("py", Icon::new("python", "\u{e606}", "")),
    ("sh", Icon::new("shell", "\u{f489}", "")),
    ("bash", Icon::new("shell", "\u{f489}", "")),
    ("zsh", Icon::new("shell", "\u{f489}", "")),
    ("fish", Icon::new("shell", "\u{f489}", "")),
    ("c", Icon::new("c", "\u{e61e}", "")),
    ("h", Icon::new("c", "\u{e61e}", "")),
    ("cc", Icon::new("cpp", "\u{e61d}", "")),
    ("cpp", Icon::new("cpp", "\u{e61d}", "")),
    ("hpp", Icon::new("cpp", "\u{e61d}", "")),
    ("go", Icon::new("go", "\u{e627}", "")),
    ("js", Icon::new("javascript", "\u{e74e}", "")),
    ("mjs", Icon::new("javascript", "\u{e74e}", "")),
    ("ts", Icon::new("typescript", "\u{e628}", "")),
    ("html", Icon::new("html", "\u{e736}", "")),
    ("css", Icon::new("css", "\u{e749}", "")),
    ("nix", Icon::new("nix", "\u{f313}", "")),
    ("lock", Icon::new("lock", "\u{f023}", "")),
    ("txt", Icon::new("text", "\u{f15c}", "")),
    ("log", Icon::new("text", "\u{f15c}", "")),
    ("pdf", Icon::new("pdf", "\u{f1c1}", "")),
    ("png", Icon::new("image", "\u{f1c5}", "")),
    ("jpg", Icon::new("image", "\u{f1c5}", "")),
    ("jpeg", Icon::new("image", "\u{f1c5}", "")),
    ("gif", Icon::new("image", "\u{f1c5}", "")),
    ("svg", Icon::new("image", "\u{f1c5}", "")),
    ("webp", Icon::new("image", "\u{f1c5}", "")),
    ("mp3", Icon::new("audio", "\u{f1c7}", "")),
    ("flac", Icon::new("audio", "\u{f1c7}", "")),
    ("ogg", Icon::new("audio", "\u{f1c7}", "")),
    ("mp4", Icon::new("video", "\u{f1c8}", "")),
    ("mkv", Icon::new("video", "\u{f1c8}", "")),
    ("zip", Icon::new("archive", "\u{f1c6}", "")),
    ("tar", Icon::new("archive", "\u{f1c6}", "")),
    ("gz", Icon::new("archive", "\u{f1c6}", "")),
    ("tgz", Icon::new("archive", "\u{f1c6}", "")),
    ("xz", Icon::new("archive", "\u{f1c6}", "")),
    ("bz2", Icon::new("archive", "\u{f1c6}", "")),
    ("zst", Icon::new("archive", "\u{f1c6}", "")),
    ("7z", Icon::new("archive", "\u{f1c6}", "")),
];

/// Fallback glyph `nf-fa-cog`.
pub const TOOL: Icon = Icon::new("tool", "\u{f013}", "");

const TERMINAL: Icon = Icon::new("terminal", "\u{f120}", "$");

pub const KINDS: &[(&str, Icon)] = &[
    ("file", FILE),
    ("scratch", Icon::new("scratch", "\u{f044}", "")),
    ("terminal", TERMINAL),
    ("quake", TERMINAL),
    ("shell", TERMINAL),
    ("agent", Icon::new("agent", "\u{f06a9}", "")),
    ("agents", Icon::new("agent", "\u{f06a9}", "")),
    ("git", Icon::new("git", "\u{e702}", "")),
    ("diff", Icon::new("git", "\u{e702}", "")),
    ("dir", Icon::new("folder", "\u{f07b}", "/")),
    ("file-list", Icon::new("folder", "\u{f07b}", "/")),
    ("help", Icon::new("help", "\u{f059}", "?")),
    ("messages", Icon::new("messages", "\u{f075}", "")),
    ("log", Icon::new("log", "\u{f0f6}", "")),
    ("output", Icon::new("log", "\u{f0f6}", "")),
    ("results", Icon::new("search", "\u{f002}", "")),
    ("compile", Icon::new("compile", "\u{f0ad}", "")),
    ("export", Icon::new("list", "\u{f03a}", "")),
    ("buffer-list", Icon::new("list", "\u{f03a}", "")),
    ("jobs", Icon::new("list", "\u{f03a}", "")),
    ("undo-tree", Icon::new("history", "\u{f1da}", "")),
];

pub fn kind_icon(kind: &str) -> Icon {
    KINDS
        .iter()
        .find(|(k, _)| *k == kind)
        .map_or(TOOL, |(_, icon)| *icon)
}

pub fn buffer_icon(b: &Buffer) -> Icon {
    let file = b
        .file
        .as_ref()
        .map(|file| file.path.as_path())
        .or_else(|| crate::session::restore::placeholder_file(b));
    match file {
        Some(path) => path
            .file_name()
            .and_then(|name| file_icon(&name.to_string_lossy()))
            .unwrap_or(FILE),
        None => kind_icon(&b.props.kind),
    }
}

pub fn file_icon(name: &str) -> Option<Icon> {
    let known = |table: &[(&str, Icon)], key: &str| {
        table
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, icon)| *icon)
    };
    known(FILE_NAMES, name)
        .or_else(|| extension(name).and_then(|dot| known(FILE_EXTENSIONS, &name[dot + 1..])))
}

/// Returns the dot's byte offset. A leading dot alone gives no extension.
pub fn extension(name: &str) -> Option<usize> {
    name.rfind('.').filter(|&dot| dot > 0 && dot + 1 < name.len())
}
