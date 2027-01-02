// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Keep the static grammar table sorted for binary search and in sync with `build.rs`.

use tree_sitter::Language;
use tree_sitter_language::LanguageFn;

macro_rules! static_core {
    ($($name:literal => $symbol:ident),* $(,)?) => {
        // SAFETY: each declaration matches the definition `const TSLanguage *tree_sitter_<name>(void)`
        // in the grammar's generated `parser.c`, which `build.rs` compiles and links into this crate
        // (its `STATIC_CORE` lists the same grammars); the pointer type stands for `const TSLanguage *`,
        // which `LanguageFn::from_raw` takes.
        #[allow(unsafe_code, reason = "the grammars' C entry points")]
        unsafe extern "C" {
            $(fn $symbol() -> *const ();)*
        }

        const STATIC_CORE: &[(&str, unsafe extern "C" fn() -> *const ())] = &[$(($name, $symbol)),*];
    };
}

static_core! {
    "bash" => tree_sitter_bash,
    "c" => tree_sitter_c,
    "cmake" => tree_sitter_cmake,
    "comment" => tree_sitter_comment,
    "cpp" => tree_sitter_cpp,
    "diff" => tree_sitter_diff,
    "gitcommit" => tree_sitter_gitcommit,
    "glsl" => tree_sitter_glsl,
    "go" => tree_sitter_go,
    "hlsl" => tree_sitter_hlsl,
    "json" => tree_sitter_json,
    "lua" => tree_sitter_lua,
    "markdown" => tree_sitter_markdown,
    "markdown_inline" => tree_sitter_markdown_inline,
    "python" => tree_sitter_python,
    "regex" => tree_sitter_regex,
    "rust" => tree_sitter_rust,
    "slang" => tree_sitter_slang,
    "toml" => tree_sitter_toml,
    "yaml" => tree_sitter_yaml,
    "zig" => tree_sitter_zig,
}

pub fn language(name: &str) -> Option<Language> {
    let i = STATIC_CORE.binary_search_by(|(n, _)| (*n).cmp(name)).ok()?;
    let function = STATIC_CORE[i].1;
    // SAFETY: every function of the table is a grammar's `tree_sitter_<name>` from its generated
    // `parser.c`, which `build.rs` compiled into this crate; it returns a pointer to a static
    // `TSLanguage` that lives as long as the process.
    #[allow(unsafe_code, reason = "LanguageFn::from_raw")]
    let language = Language::new(unsafe { LanguageFn::from_raw(function) });
    Some(language)
}

pub fn names() -> impl Iterator<Item = &'static str> {
    STATIC_CORE.iter().map(|(name, _)| *name)
}

pub fn contains(name: &str) -> bool {
    STATIC_CORE.binary_search_by(|(n, _)| (*n).cmp(name)).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tree-sitter aborts if a scanner's serialized state exceeds 1 KiB (`vendor/grammars/*/patches/`).
    #[test]
    fn deeply_nested_texts_keep_the_scanner_state_inside_tree_sitters_buffer() {
        // Python's state: 2 bytes, 1 per open string, then 2 per indentation level, which start at an
        // odd offset inside one string.
        let levels = 600;
        let mut python: String = (0..levels)
            .map(|depth| format!("{}if a:\n", " ".repeat(depth)))
            .collect();
        python += &format!("{}f\"{{a}}\" + f\"{{b}}\"\n", " ".repeat(levels));
        // Markdown's: a few bytes, then a fixed size per open block.
        let markdown = ">".repeat(levels) + " a\n";
        for (name, text) in [("python", python), ("markdown", markdown)] {
            let mut parser = tree_sitter::Parser::new();
            parser
                .set_language(&language(name).expect("a static grammar"))
                .expect("a supported ABI");
            let tree = parser.parse(&text, None).expect("a parse without a timeout");
            assert!(tree.root_node().end_byte() >= text.trim_end().len(), "{name}");
        }
    }
}
