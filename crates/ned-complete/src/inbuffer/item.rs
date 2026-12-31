// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! LSP uses `labelDetails.detail` for the signature and `labelDetails.description` or `detail` for the type.

use std::ops::Range;
use std::sync::Arc;

use ned_base::FaceId;
use ned_display::Icon;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ItemInfo {
    pub kind: Option<ItemKind>,
    pub signature: Option<Arc<str>>,
    pub detail: Option<Arc<str>>,
    /// Its label as code, which the popup shows in place of the name, signature and type.
    pub label: Option<Arc<CodeLabel>>,
}

/// The name can follow a return type, as in clangd's `iterator emplace(...)`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CodeLabel {
    /// The line, without line feeds.
    pub text: String,
    /// The bytes of `text` that name the candidate, matched against the typed text for highlighting.
    pub name: Range<usize>,
    /// The faces over byte ranges of `text`, sorted and disjoint.
    pub runs: Vec<(Range<usize>, FaceId)>,
    /// Shown separately on the right, for example clangd's overload count.
    pub detail: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ItemKind {
    Text,
    Method,
    Function,
    Constructor,
    Field,
    Variable,
    Class,
    Interface,
    Module,
    Property,
    Unit,
    Value,
    Enum,
    Keyword,
    Snippet,
    Color,
    File,
    Reference,
    Folder,
    EnumMember,
    Constant,
    Struct,
    Event,
    Operator,
    TypeParameter,
    /// A macro (no LSP kind: the symbol index has them).
    Macro,
}

/// LSP's kinds in the order of their numbers, from 1.
const LSP_KINDS: [ItemKind; 25] = [
    ItemKind::Text,
    ItemKind::Method,
    ItemKind::Function,
    ItemKind::Constructor,
    ItemKind::Field,
    ItemKind::Variable,
    ItemKind::Class,
    ItemKind::Interface,
    ItemKind::Module,
    ItemKind::Property,
    ItemKind::Unit,
    ItemKind::Value,
    ItemKind::Enum,
    ItemKind::Keyword,
    ItemKind::Snippet,
    ItemKind::Color,
    ItemKind::File,
    ItemKind::Reference,
    ItemKind::Folder,
    ItemKind::EnumMember,
    ItemKind::Constant,
    ItemKind::Struct,
    ItemKind::Event,
    ItemKind::Operator,
    ItemKind::TypeParameter,
];

impl ItemKind {
    pub fn from_lsp(n: i64) -> Option<ItemKind> {
        let i = usize::try_from(n.checked_sub(1)?).ok()?;
        LSP_KINDS.get(i).copied()
    }

    pub fn from_name(name: &str) -> Option<ItemKind> {
        let kind = match name.to_ascii_lowercase().as_str() {
            "function" | "fn" | "func" => ItemKind::Function,
            "method" => ItemKind::Method,
            "constructor" => ItemKind::Constructor,
            "field" => ItemKind::Field,
            "variable" | "var" | "let" => ItemKind::Variable,
            "class" => ItemKind::Class,
            "interface" | "trait" | "protocol" => ItemKind::Interface,
            "module" | "mod" | "namespace" | "package" => ItemKind::Module,
            "property" => ItemKind::Property,
            "enum" => ItemKind::Enum,
            "enummember" | "enum_member" | "variant" => ItemKind::EnumMember,
            "constant" | "const" | "static" => ItemKind::Constant,
            "struct" | "type" | "typedef" | "union" => ItemKind::Struct,
            "typeparameter" | "type_parameter" => ItemKind::TypeParameter,
            "macro" => ItemKind::Macro,
            "keyword" => ItemKind::Keyword,
            "snippet" => ItemKind::Snippet,
            "file" => ItemKind::File,
            "folder" | "directory" => ItemKind::Folder,
            "operator" => ItemKind::Operator,
            "event" => ItemKind::Event,
            "text" => ItemKind::Text,
            _ => return None,
        };
        Some(kind)
    }

    /// The glyphs are Codicons from the bundled Symbols Nerd Font.
    pub fn icon(self) -> Icon {
        let (name, glyph) = match self {
            ItemKind::Text => ("symbol-key", "\u{ea93}"),
            ItemKind::Method | ItemKind::Function | ItemKind::Constructor => ("symbol-method", "\u{ea8c}"),
            ItemKind::Field => ("symbol-field", "\u{eb5f}"),
            ItemKind::Variable => ("symbol-variable", "\u{ea88}"),
            ItemKind::Class => ("symbol-class", "\u{eb5b}"),
            ItemKind::Interface => ("symbol-interface", "\u{eb61}"),
            ItemKind::Module => ("symbol-namespace", "\u{ea8b}"),
            ItemKind::Property => ("symbol-property", "\u{eb65}"),
            ItemKind::Unit => ("symbol-ruler", "\u{ea96}"),
            ItemKind::Value | ItemKind::Enum => ("symbol-enum", "\u{ea95}"),
            ItemKind::Keyword => ("symbol-keyword", "\u{eb62}"),
            ItemKind::Snippet => ("symbol-snippet", "\u{eb66}"),
            ItemKind::Color => ("symbol-color", "\u{eb5c}"),
            ItemKind::File => ("symbol-file", "\u{eb60}"),
            ItemKind::Reference => ("go-to-file", "\u{ea94}"),
            ItemKind::Folder => ("folder", "\u{ea83}"),
            ItemKind::EnumMember => ("symbol-enum-member", "\u{eb5e}"),
            ItemKind::Constant => ("symbol-constant", "\u{eb5d}"),
            ItemKind::Struct => ("symbol-structure", "\u{ea91}"),
            ItemKind::Event => ("symbol-event", "\u{ea86}"),
            ItemKind::Operator => ("symbol-operator", "\u{eb64}"),
            ItemKind::TypeParameter => ("symbol-parameter", "\u{ea92}"),
            ItemKind::Macro => ("symbol-misc", "\u{eb63}"),
        };
        Icon::new(name, glyph, self.tag())
    }

    /// Every capture [`ItemKind::capture`] names.
    pub const CAPTURES: [&'static str; 9] = [
        "function",
        "function.macro",
        "type",
        "constant",
        "constructor",
        "property",
        "variable",
        "namespace",
        "keyword",
    ];

    pub fn capture(self) -> Option<&'static str> {
        use ItemKind as K;
        Some(match self {
            K::Function | K::Method | K::Constructor => "function",
            K::Macro => "function.macro",
            K::Class | K::Struct | K::Interface | K::Enum | K::TypeParameter => "type",
            K::Constant | K::Value => "constant",
            K::EnumMember => "constructor",
            K::Field | K::Property => "property",
            K::Variable => "variable",
            K::Module => "namespace",
            K::Keyword => "keyword",
            _ => return None,
        })
    }

    /// The short tag shown in the popup, at most two cells wide.
    pub fn tag(self) -> &'static str {
        match self {
            ItemKind::Text => "tx",
            ItemKind::Method => "m",
            ItemKind::Function | ItemKind::File => "f",
            ItemKind::Constructor => "cn",
            ItemKind::Field => "fd",
            ItemKind::Variable => "va",
            ItemKind::Class => "c",
            ItemKind::Interface => "if",
            ItemKind::Module => "{",
            ItemKind::Property => "pr",
            ItemKind::Unit => "u",
            ItemKind::Value => "v",
            ItemKind::Enum => "e",
            ItemKind::Keyword => "kw",
            ItemKind::Snippet => "S",
            ItemKind::Color => "#",
            ItemKind::Reference => "rf",
            ItemKind::Folder => "d",
            ItemKind::EnumMember => "em",
            ItemKind::Constant => "co",
            ItemKind::Struct => "%",
            ItemKind::Event => "ev",
            ItemKind::Operator => "op",
            ItemKind::TypeParameter => "tp",
            ItemKind::Macro => "mc",
        }
    }
}
