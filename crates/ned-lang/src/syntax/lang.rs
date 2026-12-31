// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::collections::HashMap;
use std::sync::LazyLock;

use parking_lot::Mutex;

use super::lexical::Lexical;
use super::newcomment::{CommentSpec, CommentSyntax};
use super::overrides::OverrideKind;
use super::paragraph::Paragraphs;
use super::table::SyntaxTable;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyntaxDef {
    pub table: SyntaxTable,
    /// Whether sexp scans skip comments.
    /// YAML, TOML and Markdown count comments during sexp motion.
    pub ignore_comments: bool,
    pub overrides: Option<OverrideKind>,
    pub fontify: FontifyTable,
}

impl SyntaxDef {
    pub fn plain() -> Self {
        Self {
            table: SyntaxTable::standard(),
            ignore_comments: false,
            overrides: None,
            fontify: FontifyTable::default(),
        }
    }
}

/// Highlighting applies these corrections. Motions use the original table.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct FontifyTable {
    /// End unescaped C-family strings at a newline so a stray quote affects only one line.
    pub newline_ends_strings: bool,
    pub lexical: Option<Lexical>,
}

#[derive(Clone, Debug)]
pub struct LangSyntax {
    pub syntax: SyntaxDef,
    pub comment: Option<CommentSpec>,
    pub paragraphs: Paragraphs,
}

impl LangSyntax {
    pub fn plain() -> &'static Self {
        &PLAIN
    }
}

pub fn builtin(name: &str) -> Option<&'static LangSyntax> {
    BUILTIN.get(name)
}

/// Inside JSON strings and comments, sexp motion treats `.` as punctuation.
pub fn json_string() -> &'static SyntaxDef {
    &JSON_STRING
}

#[expect(
    clippy::expect_used,
    reason = "the descriptors are constants; a unit test builds them"
)]
static JSON_STRING: LazyLock<SyntaxDef> = LazyLock::new(|| SyntaxDef {
    table: SyntaxTable::with_entries([("\n", ">"), (".", ".")]).expect("valid descriptors"),
    ignore_comments: true,
    overrides: None,
    fontify: FontifyTable::default(),
});

struct Data {
    names: &'static [&'static str],
    /// `(characters, descriptor)` pairs applied over the standard table.
    entries: &'static [(&'static str, &'static str)],
    ignore_comments: bool,
    overrides: Option<OverrideKind>,
    comment: Option<CommentSyntax<'static>>,
    paragraph_start: &'static str,
    paragraph_separate: &'static str,
}

/// The C family treats nonbreaking space (`U+00A0`) as punctuation.
const C_ENTRIES: &[(&str, &str)] = &[
    ("\n\r", "> b"),
    ("%&+-<=>|\u{a0}", "."),
    ("'", "\""),
    ("*", ". 23"),
    ("/", ". 124b"),
];

const C_COMMENT: CommentSyntax<'static> = CommentSyntax {
    start: "// ",
    end: "",
    start_skip: r"(?://+|/\*+)[ \t\x0c]*",
    end_skip: r"[ \t\x0c]*(?:[\n\r]|\*+/)",
    use_syntax: true,
    add: 0,
};

/// In the C family, a line holding only `//`, `*` or blanks separates paragraphs.
const C_PARAGRAPH: &str = r"[ \t\x0c]*(?://+|\**)[ \t\x0c]*$|\x0c";

const TEXT_PARAGRAPH_START: &str = r"\x0c|[ \t]*$";
const TEXT_PARAGRAPH_SEPARATE: &str = r"[ \t\x0c]*$";

const fn hash_comment(start: &'static str, start_skip: &'static str) -> CommentSyntax<'static> {
    CommentSyntax {
        start,
        end: "",
        start_skip,
        end_skip: r"[ \t]*\n",
        use_syntax: true,
        add: 0,
    }
}

static LANGUAGES: &[Data] = &[
    Data {
        names: &["c", "cpp", "hlsl", "slang"],
        entries: C_ENTRIES,
        ignore_comments: true,
        overrides: None,
        comment: Some(C_COMMENT),
        paragraph_start: C_PARAGRAPH,
        paragraph_separate: C_PARAGRAPH,
    },
    Data {
        names: &["glsl"],
        entries: &[
            ("\n\r", "> b"),
            ("%&+-<=>|", "."),
            ("'", "\""),
            ("*", ". 23"),
            ("/", ". 124b"),
        ],
        ignore_comments: true,
        overrides: None,
        comment: Some(C_COMMENT),
        paragraph_start: C_PARAGRAPH,
        paragraph_separate: C_PARAGRAPH,
    },
    Data {
        names: &["rust"],
        entries: &[("\n\r", "> b"), ("%&+-<=>|", "."), ("*", ". 23"), ("/", ". 124b")],
        ignore_comments: true,
        overrides: Some(OverrideKind::Rust),
        comment: Some(C_COMMENT),
        paragraph_start: C_PARAGRAPH,
        paragraph_separate: C_PARAGRAPH,
    },
    Data {
        names: &["go"],
        entries: &[
            ("\n", "> b"),
            ("%&+-<=>|", "."),
            ("'", "\""),
            ("*", ". 23"),
            ("/", ". 124b"),
        ],
        ignore_comments: true,
        overrides: None,
        comment: Some(C_COMMENT),
        paragraph_start: C_PARAGRAPH,
        paragraph_separate: C_PARAGRAPH,
    },
    Data {
        names: &["zig"],
        entries: &[("\n", ">"), ("%&*+-<=>|", "."), ("'", "\""), ("/", ". 12")],
        ignore_comments: true,
        overrides: Some(OverrideKind::Zig),
        comment: Some(CommentSyntax {
            start: "// ",
            end: "",
            start_skip: r"(?://+)[ \t\x0c]*",
            end_skip: r"[ \t\x0c]*\n",
            use_syntax: true,
            add: 0,
        }),
        paragraph_start: r"[ \t\x0c]*(?:(?://+)*)[ \t\x0c]*$|\x0c",
        paragraph_separate: r"[ \t\x0c]*(?:(?://+)*)[ \t\x0c]*$|\x0c",
    },
    Data {
        names: &["python"],
        entries: &[
            ("\n", ">"),
            ("#", "<"),
            ("$%&*+-/<=>|", "."),
            ("'", "\""),
            ("`", "$"),
        ],
        ignore_comments: true,
        overrides: Some(OverrideKind::Python),
        comment: Some(hash_comment("# ", r"#+[ \t\x0c]*")),
        paragraph_start: r"[ \t\x0c]*$",
        paragraph_separate: r"[ \t\x0c]*$",
    },
    Data {
        names: &["lua"],
        entries: &[("\n", ">"), ("%*+/<=>", "."), ("'", "\""), ("-", ". 12")],
        ignore_comments: true,
        overrides: None,
        comment: Some(CommentSyntax {
            start: "--",
            end: "",
            start_skip: r"--[ \t\x0c]*",
            end_skip: r"[ \t]*\n",
            use_syntax: true,
            add: 0,
        }),
        paragraph_start: TEXT_PARAGRAPH_START,
        paragraph_separate: TEXT_PARAGRAPH_SEPARATE,
    },
    Data {
        names: &["bash"],
        entries: &[
            ("\n", ">#"),
            ("\"", "\"\""),
            ("#", "<"),
            ("$", "'"),
            ("%&/<=>|", "."),
            ("'", "\"'"),
            ("`", "\"`"),
        ],
        ignore_comments: true,
        overrides: Some(OverrideKind::Sh),
        comment: Some(hash_comment("# ", r"#+[\t ]*")),
        paragraph_start: r"\x0c|$",
        paragraph_separate: r"\x0c|$|#!/",
    },
    Data {
        names: &["json"],
        entries: &[("\n", ">"), (".", "_")],
        ignore_comments: true,
        overrides: None,
        comment: Some(CommentSyntax {
            start: "// ",
            end: "",
            start_skip: r"(?://+|/\*+)[ \t\x0c]*",
            end_skip: r"[ \t]*\n",
            use_syntax: false,
            add: 0,
        }),
        paragraph_start: r"[ \t]*(?://+|\**)[ \t]*(?:@[a-zA-Z]+\b|$)|\x0c",
        paragraph_separate: r"[ \t]*(?://+|\**)[ \t]*$|\x0c",
    },
    Data {
        names: &["yaml"],
        entries: &[("\n", ">"), ("#", "<"), ("&()*", "."), ("'", "\"")],
        ignore_comments: false,
        overrides: None,
        comment: Some(hash_comment("# ", r"#+ *")),
        paragraph_start: TEXT_PARAGRAPH_START,
        paragraph_separate: TEXT_PARAGRAPH_SEPARATE,
    },
    Data {
        names: &["toml"],
        entries: &[("\n", ">"), ("\r", "> b"), ("#", "<"), ("'", "\""), ("=", ".")],
        ignore_comments: false,
        overrides: None,
        comment: Some(hash_comment("# ", r"#+[ \t]*")),
        paragraph_start: TEXT_PARAGRAPH_START,
        paragraph_separate: TEXT_PARAGRAPH_SEPARATE,
    },
    Data {
        names: &["markdown"],
        entries: &[("\"\\", "."), ("'", "w p"), ("\u{b7}", "w")],
        ignore_comments: false,
        overrides: None,
        comment: Some(CommentSyntax {
            start: "<!-- ",
            end: " -->",
            start_skip: r"<!--[ \t]*",
            end_skip: r"[ \t]*-->",
            use_syntax: false,
            add: 0,
        }),
        paragraph_start: TEXT_PARAGRAPH_START,
        paragraph_separate: TEXT_PARAGRAPH_SEPARATE,
    },
    // CMake's syntax table treats every `#`, including `#[[`, as the start of a line comment.
    Data {
        names: &["cmake"],
        entries: &[("\n", ">"), ("#", "<"), ("$", "'")],
        ignore_comments: true,
        overrides: None,
        comment: Some(hash_comment("# ", r"#[ \t\x0c]*")),
        paragraph_start: TEXT_PARAGRAPH_START,
        paragraph_separate: TEXT_PARAGRAPH_SEPARATE,
    },
    Data {
        names: &["shaderlab"],
        entries: &[("\n", "> b"), ("*", ". 23"), ("/", ". 124b")],
        ignore_comments: true,
        overrides: None,
        comment: Some(CommentSyntax {
            start: "// ",
            end: "",
            start_skip: r"//+[ \t]*",
            end_skip: r"[ \t]*\n",
            use_syntax: true,
            add: 0,
        }),
        paragraph_start: TEXT_PARAGRAPH_START,
        paragraph_separate: TEXT_PARAGRAPH_SEPARATE,
    },
];

fn overrides_for(name: &str, data: &Data) -> Option<OverrideKind> {
    match name {
        "cpp" | "hlsl" | "slang" => Some(OverrideKind::TemplateArguments),
        _ => data.overrides,
    }
}

fn fontify_for(name: &str) -> FontifyTable {
    let lexical = match name {
        "c" => Some(Lexical::C),
        "cpp" => Some(Lexical::Cpp),
        _ => None,
    };
    FontifyTable {
        newline_ends_strings: matches!(name, "c" | "cpp" | "hlsl" | "slang" | "glsl" | "go"),
        lexical,
    }
}

/// Built-in languages and packs often use the same rules even when their syntax tables differ.
pub(crate) fn comment_spec(c: CommentSyntax<'_>) -> Result<CommentSpec, String> {
    type CommentKey = (String, String, String, String, usize, bool);
    static COMMENTS: LazyLock<Mutex<HashMap<CommentKey, CommentSpec>>> = LazyLock::new(Mutex::default);

    let key = (
        c.start.to_owned(),
        c.end.to_owned(),
        c.start_skip.to_owned(),
        c.end_skip.to_owned(),
        c.add,
        c.use_syntax,
    );
    if let Some(spec) = COMMENTS.lock().get(&key) {
        return Ok(spec.clone());
    }
    let spec = CommentSpec::new(c).map_err(|e| format!("[comment]: {e}"))?;
    if spec.empty_starter() {
        return Err("[comment]: start_skip matches the empty string".to_owned());
    }
    COMMENTS.lock().insert(key, spec.clone());
    Ok(spec)
}

pub(crate) fn paragraphs(start: &str, separate: &str) -> Result<Paragraphs, String> {
    static PARAGRAPHS: LazyLock<Mutex<HashMap<(String, String), Paragraphs>>> = LazyLock::new(Mutex::default);

    let key = (start.to_owned(), separate.to_owned());
    if let Some(rules) = PARAGRAPHS.lock().get(&key) {
        return Ok(rules.clone());
    }
    let rules = Paragraphs::new(start, separate).map_err(|e| format!("[syntax] paragraphs: {e}"))?;
    PARAGRAPHS.lock().insert(key, rules.clone());
    Ok(rules)
}

#[expect(
    clippy::expect_used,
    reason = "the built-in data is constant; a unit test builds all of it"
)]
fn build(name: &str, data: &Data) -> LangSyntax {
    LangSyntax {
        syntax: SyntaxDef {
            table: SyntaxTable::with_entries(data.entries.iter().copied()).expect("valid descriptors"),
            ignore_comments: data.ignore_comments,
            overrides: overrides_for(name, data),
            fontify: fontify_for(name),
        },
        comment: data.comment.map(|c| {
            let mut spec = comment_spec(c).expect("valid comment regexes");
            spec.lua_long_comments = name == "lua";
            spec
        }),
        paragraphs: paragraphs(data.paragraph_start, data.paragraph_separate)
            .expect("valid paragraph regexes"),
    }
}

static BUILTIN: LazyLock<HashMap<&'static str, LangSyntax>> = LazyLock::new(|| {
    LANGUAGES
        .iter()
        .flat_map(|data| data.names.iter().map(move |&name| (name, build(name, data))))
        .collect()
});

#[expect(
    clippy::expect_used,
    reason = "the patterns are constants; a unit test builds them"
)]
static PLAIN: LazyLock<LangSyntax> = LazyLock::new(|| LangSyntax {
    syntax: SyntaxDef::plain(),
    comment: None,
    paragraphs: paragraphs(TEXT_PARAGRAPH_START, TEXT_PARAGRAPH_SEPARATE).expect("valid paragraph regexes"),
});
