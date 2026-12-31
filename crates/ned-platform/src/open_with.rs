// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Keep the extension list available without features so xtask can use the same file associations
//! for the macOS bundle as Windows registration does.

pub const EXTENSIONS: &[&str] = &[
    "bash", "bat", "c", "cc", "cfg", "cjs", "cmd", "conf", "cpp", "cs", "css", "csv", "cxx", "diff", "el",
    "fish", "go", "h", "hh", "hpp", "hs", "htm", "html", "ini", "java", "js", "json", "jsonc", "jsx", "kt",
    "log", "lua", "markdown", "md", "mjs", "ml", "nix", "org", "patch", "php", "pl", "ps1", "psm1", "py",
    "rb", "rs", "scss", "sh", "sql", "swift", "tex", "toml", "ts", "tsv", "tsx", "txt", "vue", "xml", "yaml",
    "yml", "zig", "zsh",
];
