// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Resolve Helix and nvim-treesitter captures by longest dotted prefix.
//! Themes can override capture names before falling back to the base face.

/// Base faces index [`Face::NAMES`]. Capture faces follow in `VOCABULARY` order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Face(u16);

impl Face {
    pub const NAMES: &'static [&'static str] = &[
        "syntax-keyword",
        "syntax-builtin",
        "syntax-function-name",
        "syntax-function-call",
        "syntax-type",
        "syntax-constant",
        "syntax-preprocessor",
        "syntax-string",
        "syntax-doc",
        "syntax-comment",
        "syntax-escape",
        "syntax-regexp",
        "syntax-warning",
        "syntax-number",
        "syntax-variable-name",
        "syntax-property-use",
        "syntax-operator",
        "syntax-bracket",
        "syntax-delimiter",
        "syntax-punctuation",
        "syntax-misc-punctuation",
        "outline-1",
        "outline-2",
        "outline-3",
        "outline-4",
        "outline-5",
        "outline-6",
        "markdown-header-delimiter",
        "markdown-code",
        "markdown-inline-code",
        "markdown-pre",
        "markdown-url",
        "markdown-link",
        "markdown-blockquote",
        "markdown-list",
        "markdown-bold",
        "markdown-italic",
        "markdown-strike-through",
        "diff-added",
        "diff-removed",
        "diff-changed",
        "markdown-ts-list-marker",
        "markdown-ts-task-checked",
        "markdown-ts-task-unchecked",
        "markdown-ts-block-quote",
        "markdown-ts-link-destination",
        "bat-label",
    ];

    /// Must match the warning face's index in `NAMES`.
    pub const WARNING: Face = Face(12);

    /// The fallback base name used by `ned.face.set`.
    pub fn name(self) -> &'static str {
        Self::NAMES[self.emacs().index()]
    }

    pub fn capture(self) -> Option<&'static str> {
        usize::from(self.0)
            .checked_sub(Self::NAMES.len())
            .map(|i| VOCABULARY[i])
    }

    pub fn emacs(self) -> Face {
        self.capture().and_then(emacs_face).unwrap_or(self)
    }

    pub fn index(self) -> usize {
        usize::from(self.0)
    }

    pub fn all() -> impl Iterator<Item = Face> {
        (0..Self::NAMES.len() + VOCABULARY.len()).filter_map(|i| u16::try_from(i).ok().map(Face))
    }

    pub fn by_name(name: &str) -> Option<Face> {
        let i = match Self::NAMES.iter().position(|n| *n == name) {
            Some(i) => i,
            None => Self::NAMES.len() + VOCABULARY.binary_search(&name).ok()?,
        };
        u16::try_from(i).ok().map(Face)
    }

    /// Omit the `@`. The editor reserves `error` and `warning` for its own faces,
    /// so both captures and their dotted forms use [`Face::WARNING`].
    pub fn for_capture(capture: &str) -> Option<Face> {
        if matches!(capture.split('.').next(), Some("error" | "warning")) {
            return Some(Self::WARNING);
        }
        let mut name = capture;
        loop {
            if let Ok(i) = VOCABULARY.binary_search(&name) {
                return u16::try_from(Self::NAMES.len() + i).ok().map(Face);
            }
            name = &name[..name.rfind('.')?];
        }
    }
}

fn emacs_face(capture: &str) -> Option<Face> {
    let mut name = capture;
    loop {
        if let Ok(i) = EMACS.binary_search_by(|(c, _)| (*c).cmp(name)) {
            let face = Face::NAMES.iter().position(|n| *n == EMACS[i].1)?;
            return u16::try_from(face).ok().map(Face);
        }
        name = &name[..name.rfind('.')?];
    }
}

/// Keep sorted for binary search. Every name needs a prefix in `EMACS`,
/// and every `EMACS` prefix must appear here.
const VOCABULARY: &[&str] = &[
    "attribute",
    "boolean",
    "character",
    "character.special",
    "comment",
    "comment.block",
    "comment.block.documentation",
    "comment.documentation",
    "comment.line",
    "comment.line.documentation",
    "comment.unused",
    "constant",
    "constant.builtin",
    "constant.builtin.boolean",
    "constant.character",
    "constant.character.escape",
    "constant.macro",
    "constant.numeric",
    "constant.numeric.float",
    "constant.numeric.integer",
    "constructor",
    "diff.delta",
    "diff.delta.conflict",
    "diff.delta.moved",
    "diff.minus",
    "diff.plus",
    "function",
    "function.builtin",
    "function.call",
    "function.macro",
    "function.method",
    "function.method.call",
    "function.method.private",
    "function.method.public",
    "function.public",
    "function.special",
    "keyword",
    "keyword.conditional",
    "keyword.control",
    "keyword.control.conditional",
    "keyword.control.exception",
    "keyword.control.import",
    "keyword.control.repeat",
    "keyword.control.return",
    "keyword.coroutine",
    "keyword.directive",
    "keyword.directive.define",
    "keyword.exception",
    "keyword.function",
    "keyword.import",
    "keyword.modifier",
    "keyword.operator",
    "keyword.repeat",
    "keyword.return",
    "keyword.storage",
    "keyword.storage.modifier",
    "keyword.storage.type",
    "keyword.type",
    "label",
    "label.batch",
    "markup.bold",
    "markup.heading",
    "markup.heading.1",
    "markup.heading.2",
    "markup.heading.3",
    "markup.heading.4",
    "markup.heading.5",
    "markup.heading.6",
    "markup.heading.marker",
    "markup.italic",
    "markup.label",
    "markup.link",
    "markup.link.label",
    "markup.link.text",
    "markup.link.url",
    "markup.list",
    "markup.list.checked",
    "markup.list.numbered",
    "markup.list.unchecked",
    "markup.list.unnumbered",
    "markup.quote",
    "markup.raw",
    "markup.raw.block",
    "markup.raw.inline",
    "markup.strikethrough",
    "markup.strong",
    "module",
    "namespace",
    "number",
    "operator",
    "property",
    "punctuation",
    "punctuation.bracket",
    "punctuation.delimiter",
    "punctuation.special",
    "special",
    "string",
    "string.escape",
    "string.regex",
    "string.regexp",
    "string.special",
    "string.special.path",
    "string.special.symbol",
    "string.special.url",
    "tag",
    "tag.builtin",
    "type",
    "type.builtin",
    "type.definition",
    "type.enum",
    "type.enum.variant",
    "type.parameter",
    "variable",
    "variable.builtin",
    "variable.member",
    "variable.other",
    "variable.other.member",
    "variable.other.member.private",
    "variable.parameter",
];

/// Keep sorted by capture prefix for binary search.
const EMACS: &[(&str, &str)] = &[
    ("attribute", "syntax-preprocessor"),
    ("boolean", "syntax-constant"),
    ("character", "syntax-string"),
    ("character.special", "syntax-escape"),
    ("comment", "syntax-comment"),
    ("comment.block.documentation", "syntax-doc"),
    ("comment.documentation", "syntax-doc"),
    ("comment.line.documentation", "syntax-doc"),
    ("constant", "syntax-constant"),
    ("constant.character", "syntax-string"),
    ("constant.character.escape", "syntax-escape"),
    ("constant.numeric", "syntax-number"),
    ("constructor", "syntax-type"),
    ("diff.delta", "diff-changed"),
    ("diff.minus", "diff-removed"),
    ("diff.plus", "diff-added"),
    ("function", "syntax-function-name"),
    ("function.builtin", "syntax-builtin"),
    ("function.call", "syntax-function-call"),
    ("function.macro", "syntax-builtin"),
    ("function.method.call", "syntax-function-call"),
    ("keyword", "syntax-keyword"),
    ("keyword.directive", "syntax-preprocessor"),
    // `keyword.import` marks `#include`. `keyword.control.import` (`use`, `import`) stays a keyword.
    ("keyword.import", "syntax-preprocessor"),
    ("label", "syntax-constant"),
    ("label.batch", "bat-label"),
    ("markup.bold", "markdown-bold"),
    ("markup.heading", "outline-1"),
    ("markup.heading.1", "outline-1"),
    ("markup.heading.2", "outline-2"),
    ("markup.heading.3", "outline-3"),
    ("markup.heading.4", "outline-4"),
    ("markup.heading.5", "outline-5"),
    ("markup.heading.6", "outline-6"),
    ("markup.heading.marker", "markdown-header-delimiter"),
    ("markup.italic", "markdown-italic"),
    ("markup.label", "syntax-constant"),
    ("markup.link", "markdown-link"),
    ("markup.link.url", "markdown-ts-link-destination"),
    ("markup.list", "markdown-ts-list-marker"),
    ("markup.list.checked", "markdown-ts-task-checked"),
    ("markup.list.unchecked", "markdown-ts-task-unchecked"),
    ("markup.quote", "markdown-ts-block-quote"),
    ("markup.raw", "markdown-code"),
    ("markup.raw.block", "markdown-pre"),
    ("markup.raw.inline", "markdown-inline-code"),
    ("markup.strikethrough", "markdown-strike-through"),
    ("markup.strong", "markdown-bold"),
    ("module", "syntax-constant"),
    ("namespace", "syntax-constant"),
    ("number", "syntax-number"),
    ("operator", "syntax-operator"),
    ("property", "syntax-property-use"),
    ("punctuation", "syntax-punctuation"),
    ("punctuation.bracket", "syntax-bracket"),
    ("punctuation.delimiter", "syntax-delimiter"),
    ("punctuation.special", "syntax-misc-punctuation"),
    ("special", "syntax-misc-punctuation"),
    ("string", "syntax-string"),
    ("string.escape", "syntax-escape"),
    ("string.regex", "syntax-regexp"),
    ("string.regexp", "syntax-regexp"),
    ("tag", "syntax-function-name"),
    ("type", "syntax-type"),
    ("variable", "syntax-variable-name"),
    ("variable.builtin", "syntax-keyword"),
    ("variable.member", "syntax-property-use"),
    ("variable.other.member", "syntax-property-use"),
];
