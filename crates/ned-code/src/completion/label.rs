// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Build completion labels as code for syntax highlighting, following Zed's C and Rust
//! language adapters (`docs/legal/THIRD_PARTY.d/completion.md`).
//! Match the filter text within the label so popup matches land on the name.

use std::ops::Range;

use ned_base::FaceId;
use ned_complete::inbuffer::CodeLabel;
use ned_lsp::lsp_types::{CompletionItem, CompletionItemKind as K, InsertTextFormat};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Builder {
    Clangd,
    RustAnalyzer,
    Generic,
}

impl Builder {
    pub(super) fn for_language(name: &str) -> Builder {
        match name {
            "c" | "cpp" => Builder::Clangd,
            "rust" => Builder::RustAnalyzer,
            _ => Builder::Generic,
        }
    }
}

/// Highlight offsets are relative to `range.start`.
pub(super) type Highlight<'a> = dyn Fn(&str, Range<usize>) -> Vec<(Range<usize>, FaceId)> + 'a;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Draft {
    pub(super) text: String,
    pub(super) name: Range<usize>,
    pub(super) code: Option<Code>,
    pub(super) capture: Option<(Range<usize>, &'static str)>,
    pub(super) detail: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Code {
    pub(super) source: String,
    /// Byte offset of the label in `source`.
    pub(super) at: usize,
    /// Only this prefix of the label is code. A trailing trait or import stays unstyled.
    pub(super) len: usize,
}

impl Code {
    fn whole(text: &str) -> Code {
        Code {
            source: text.to_owned(),
            at: 0,
            len: text.len(),
        }
    }

    /// The line inside `prefix` and `suffix`, which give its tokens their roles.
    fn within(prefix: &str, text: &str, suffix: &str) -> Code {
        Code {
            source: format!("{prefix}{text}{suffix}"),
            at: prefix.len(),
            len: text.len(),
        }
    }
}

impl Draft {
    pub(super) fn paint(
        self,
        highlight: Option<&Highlight<'_>>,
        capture: &dyn Fn(&str) -> Option<FaceId>,
    ) -> CodeLabel {
        let runs = match (&self.code, highlight) {
            (Some(code), Some(highlight)) => highlight(&code.source, code.at..code.at + code.len),
            _ => self
                .capture
                .iter()
                .filter_map(|(range, name)| Some((range.clone(), capture(name)?)))
                .collect(),
        };
        CodeLabel {
            text: self.text,
            name: self.name,
            runs,
            detail: self.detail,
        }
    }
}

pub(super) fn draft(builder: Builder, item: &CompletionItem) -> Draft {
    let built = match builder {
        Builder::Clangd => clangd(item),
        Builder::RustAnalyzer => rust_analyzer(item),
        Builder::Generic => None,
    };
    built.unwrap_or_else(|| generic(item))
}

/// clangd prefixes the label with `•` when completion adds an `#include`.
fn bare_label(item: &CompletionItem) -> &str {
    let label = item.label.trim();
    label.strip_prefix('•').unwrap_or(label).trim()
}

fn label_detail(item: &CompletionItem) -> Option<&str> {
    let detail = item.label_details.as_ref()?.detail.as_deref()?.trim();
    (!detail.is_empty()).then_some(detail)
}

fn description(item: &CompletionItem) -> Option<String> {
    let described = item
        .label_details
        .as_ref()
        .and_then(|d| d.description.as_deref())
        .or(item.detail.as_deref())?;
    let words = described.split_whitespace().collect::<Vec<_>>().join(" ");
    (!words.is_empty()).then_some(words)
}

fn name_in(text: &str, from: usize, item: &CompletionItem, fallback: Range<usize>) -> Range<usize> {
    item.filter_text
        .as_deref()
        .filter(|f| !f.is_empty())
        .and_then(|filter| {
            let at = from + text.get(from..)?.find(filter)?;
            Some(at..at + filter.len())
        })
        .unwrap_or(fallback)
}

fn kind_capture(kind: Option<K>) -> Option<&'static str> {
    Some(match kind? {
        K::FUNCTION | K::METHOD | K::CONSTRUCTOR => "function",
        K::STRUCT | K::INTERFACE | K::CLASS | K::ENUM | K::TYPE_PARAMETER => "type",
        K::ENUM_MEMBER => "constructor",
        K::KEYWORD => "keyword",
        K::VALUE | K::CONSTANT => "constant",
        K::MODULE => "module",
        _ => return None,
    })
}

fn clangd(item: &CompletionItem) -> Option<Draft> {
    let label = bare_label(item);
    let mut text = label.to_owned();
    if let Some(detail) = label_detail(item) {
        let function = matches!(item.kind, Some(K::FUNCTION | K::METHOD));
        if !function {
            text.push(' ');
        }
        text.push_str(detail);
    }
    let ty = item.detail.as_deref().map(str::trim).filter(|d| !d.is_empty());
    let name_end = if label_detail(item).is_some() {
        label.len()
    } else {
        let skip = if label.starts_with("operator()") {
            "operator()".len()
        } else {
            0
        };
        label[skip..].find('(').map_or(label.len(), |at| skip + at)
    };
    // Show clangd's `[2 overloads]` beside the label.
    let bundle = ty.filter(|d| d.starts_with('[') && d.ends_with(']'));
    let typed = matches!(
        item.kind,
        Some(K::FIELD | K::CONSTANT | K::VARIABLE | K::FUNCTION | K::METHOD)
    );
    match ty {
        Some(ty) if typed && bundle.is_none() => {
            let line = format!("{ty} {text}");
            let from = ty.len() + 1;
            let end = if matches!(item.kind, Some(K::FUNCTION | K::METHOD)) {
                from + name_end
            } else {
                line.len()
            };
            let name = name_in(&line, from, item, from..end);
            let code = if item.kind == Some(K::FIELD) {
                Code::within("struct S { ", &line, " }")
            } else {
                Code::whole(&line)
            };
            Some(Draft {
                capture: kind_capture(item.kind).map(|c| (name.clone(), c)),
                text: line,
                name,
                code: Some(code),
                detail: None,
            })
        }
        _ => {
            let end = name_end;
            let name = name_in(&text, 0, item, 0..end);
            Some(Draft {
                capture: kind_capture(item.kind).map(|c| (0..end, c)),
                text,
                name,
                code: None,
                detail: bundle.map(str::to_owned),
            })
        }
    }
}

const FN_PREFIXES: [&str; 6] = [
    "async unsafe fn",
    "const unsafe fn",
    "async fn",
    "const fn",
    "unsafe fn",
    "fn",
];

fn rust_analyzer(item: &CompletionItem) -> Option<Draft> {
    let signature = item
        .label_details
        .as_ref()
        .and_then(|d| d.description.as_deref())
        .or(item.detail.as_deref())
        .map(str::trim)
        .filter(|d| !d.is_empty());
    let label = item.label.as_str();
    let snippet = item.insert_text_format == Some(InsertTextFormat::SNIPPET);
    let mut draft = match (signature, item.kind) {
        (Some(ty), Some(K::FIELD)) => {
            let text = format!("{label}: {ty}");
            let name = name_in(&text, 0, item, 0..label.len());
            Draft {
                code: Some(Code::within("struct S { ", &text, " }")),
                capture: None,
                text,
                name,
                detail: None,
            }
        }
        (Some(ty), Some(K::CONSTANT | K::VARIABLE)) if !snippet => {
            let text = format!("{label}: {ty}");
            let name = name_in(&text, 0, item, 0..label.len());
            Draft {
                code: Some(Code::within("let ", &text, " = ();")),
                capture: None,
                text,
                name,
                detail: None,
            }
        }
        (Some(signature), Some(K::FUNCTION | K::METHOD)) => {
            let name = label
                .strip_suffix("(…)")
                .or_else(|| label.strip_suffix("()"))
                .unwrap_or(label);
            rust_function(item, name, signature)?
        }
        _ => return None,
    };
    if let Some(through) = label_detail(item) {
        draft.text.push(' ');
        if !through.starts_with('(') {
            draft.text.push('(');
        }
        draft.text.push_str(through);
        if !through.ends_with(')') {
            draft.text.push(')');
        }
    }
    Some(draft)
}

/// Keep hidden qualifiers in the source used for highlighting.
fn rust_function(item: &CompletionItem, name: &str, signature: &str) -> Option<Draft> {
    let named = signature.find("fn ").map(|at| at + 3).filter(|&at| {
        signature[at..].starts_with(name) && signature[at + name.len()..].starts_with(['(', '<'])
    });
    if let Some(at) = named {
        return Some(Draft {
            text: signature.to_owned(),
            name: name_in(signature, at, item, at..at + name.len()),
            code: Some(Code::whole(signature)),
            capture: None,
            detail: None,
        });
    }
    if let Some((prefix, rest)) = FN_PREFIXES
        .iter()
        .find_map(|p| Some((*p, signature.strip_prefix(p)?)))
    {
        let text = format!("{name}{rest}");
        return Some(Draft {
            name: name_in(&text, 0, item, 0..name.len()),
            code: Some(Code::within(&format!("{prefix} "), &text, " {}")),
            capture: None,
            text,
            detail: None,
        });
    }
    signature.starts_with("macro_rules! ").then(|| Draft {
        text: item.label.clone(),
        name: name_in(&item.label, 0, item, 0..item.label.len()),
        code: Some(Code::whole(&item.label)),
        capture: None,
        detail: None,
    })
}

fn generic(item: &CompletionItem) -> Draft {
    let label = bare_label(item);
    let mut text = label.to_owned();
    if let Some(detail) = label_detail(item) {
        text.push_str(detail);
    }
    let end = text.rfind('(').unwrap_or(text.len()).min(label.len());
    let name = name_in(&text, 0, item, 0..label.len());
    Draft {
        capture: kind_capture(item.kind).map(|c| (0..end, c)),
        text,
        name,
        code: None,
        detail: description(item),
    }
}

#[cfg(test)]
mod tests {
    use ned_lsp::lsp_types::CompletionList;

    use super::*;

    #[test]
    fn recorded_completions_match_the_name_inside_the_signature() {
        use Builder::{Clangd, Generic, RustAnalyzer};

        for (builder, json, label, name) in [
            (
                Generic,
                include_str!("../../../../tests/data/lsp/completion/clangd-vector.json"),
                "emplace",
                "emplace",
            ),
            (
                Clangd,
                include_str!("../../../../tests/data/lsp/completion/clangd-point.json"),
                "weight",
                "weight",
            ),
            (
                Clangd,
                include_str!("../../../../tests/data/lsp/completion/clangd-vector-bundled.json"),
                "push_back",
                "push_back",
            ),
            (
                RustAnalyzer,
                include_str!("../../../../tests/data/lsp/completion/rust-analyzer-vec.json"),
                "len()",
                "len",
            ),
            (
                RustAnalyzer,
                include_str!("../../../../tests/data/lsp/completion/rust-analyzer-point.json"),
                "into()",
                "into",
            ),
        ] {
            let list: CompletionList = serde_json::from_str(json).expect("a recorded completion list");
            let item = list.items.iter().find(|item| item.label.trim() == label).unwrap();
            let draft = draft(builder, item);
            assert_eq!(&draft.text[draft.name], name, "{label}");
        }
    }
}
