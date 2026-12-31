// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Code inside preprocessor conditionals indents as if the directives were absent.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use std::path::PathBuf;
use std::sync::{Arc, LazyLock};

use ned_base::{CancelToken, Pos};
use ned_lang::grammar::dynamic::LocalRunner;
use ned_lang::indent::preproc::{CodeView, FOREGROUND_BYTES};
use ned_lang::indent::{CompiledRules, Engine, IndentSpec, Indenter, Request, TreeRules, indent_line_to};
use ned_lang::syntax::lang::LangSyntax;
use ned_lang::syntax::{Overrides, PpssCache, Syntax};
use ned_lang::{GrammarConfig, Grammars, Languages};
use ned_text::Text;

const CASES: &[(&str, &[&str])] = &[
    (
        "cpp",
        &["#ifdef HELLO", "int x = 10;", "#else", "int x = 20;", "#endif"],
    ),
    (
        "c",
        &[
            "#ifndef GUARD_H",
            "#define GUARD_H",
            "#if defined(A)",
            "int a;",
            "#elif defined(B)",
            "#ifdef C",
            "int c;",
            "#else",
            "int b;",
            "#endif",
            "#else",
            "int d;",
            "#endif",
            "int e(void)",
            "{",
            "    return 0;",
            "}",
            "#endif",
        ],
    ),
    (
        "c",
        &[
            "void f(void)",
            "{",
            "    int y = 0;",
            "#ifdef A",
            "    int x = 1;",
            "#elif B",
            "    int x = 2;",
            "#else",
            "    int x = 3;",
            "#endif",
            "    y = x;",
            "#ifndef C",
            "#ifdef D",
            "    if (y)",
            "    {",
            "        y++;",
            "    }",
            "#else",
            "    y--;",
            "#endif",
            "#endif",
            "}",
        ],
    ),
    (
        "c",
        &[
            "int g(int y)",
            "{",
            "#if A",
            "    return y;",
            "#else",
            "    return -y;",
            "#endif",
            "}",
        ],
    ),
    // Tree-sitter-c ends a `case` at a directive, but the following code still belongs to it.
    (
        "c",
        &[
            "void s(int x)",
            "{",
            "    switch (x)",
            "    {",
            "    case 1:",
            "        a();",
            "#ifdef A",
            "        foo();",
            "#else",
            "        bar();",
            "#endif",
            "        // more",
            "        break;",
            "    // the next case",
            "#if B",
            "    case 2:",
            "        b();",
            "        break;",
            "#endif",
            "    default:",
            "        d();",
            "    }",
            "}",
        ],
    ),
    (
        "c",
        &[
            "void h(int x) {",
            "    if (x) {",
            "#if A",
            "        a();",
            "#else",
            "        b();",
            "#endif",
            "    }",
            "}",
        ],
    ),
    // Tree-sitter-c reports errors when `#endif` separates `if` or `else` from its body.
    (
        "c",
        &[
            "void chain(int t)",
            "{",
            "    int a;",
            "    if (t == 0)",
            "        a = 1;",
            "#ifdef X",
            "    else if (t == 1)",
            "        a = 2;",
            "#endif",
            "    else",
            "        a = 3;",
            "#ifdef SIGBUS",
            "#if defined HAVE_MMAP",
            "    if (init_sigbus ())",
            "#endif",
            "        sigaction (SIGBUS, &action, 0);",
            "#endif",
            "#ifdef Y",
            "    if (a)",
            "        a = 4;",
            "    else",
            "#endif",
            "        a = 5;",
            "}",
        ],
    ),
    (
        "c",
        &[
            "#ifdef NEW",
            "int connect_socket(int s, int p)",
            "#else",
            "int connect_socket(int s)",
            "#endif",
            "{",
            "    if (s == 0",
            "#ifdef X",
            "        && p",
            "#endif",
            "        && s > 0)",
            "        return 1;",
            "    return 0;",
            "}",
        ],
    ),
    // A label before `#endif`, which tree-sitter-c ends with a missing `;`.
    (
        "c",
        &[
            "void r(void)",
            "{",
            "    int r = 0;",
            "#ifdef A",
            "retry:",
            "#endif",
            "    r++;",
            "#if B",
            "    goto retry;",
            "#endif",
            "}",
        ],
    ),
    // Directives in an initializer list, which tree-sitter-c reads as errors there.
    (
        "c",
        &[
            "static const struct speed speeds[] = {",
            "#ifdef B0",
            "    { 0, B0 },",
            "#endif",
            "#ifdef B50",
            "    { 50, B50 },",
            "#endif",
            "};",
        ],
    ),
    // `extern "C"` adds no indentation even when separate conditionals guard its braces.
    (
        "cpp",
        &[
            "#ifndef WINDOW_H_",
            "#define WINDOW_H_",
            "",
            "#include <glad/glad.h>",
            "",
            "#if defined(_WIN32)",
            "#    ifdef __cplusplus",
            "extern \"C\" {",
            "#    endif",
            "__declspec(dllexport) int AmdPowerXpressRequestHighPerformance = 1;",
            "#    ifdef __cplusplus",
            "}",
            "#    endif",
            "#endif",
            "",
            "class Window",
            "{",
            "public:",
            "    Window();",
            "};",
            "#endif",
        ],
    ),
    (
        "c",
        &[
            "#ifndef LIB_H",
            "#define LIB_H",
            "#ifdef __cplusplus",
            "extern \"C\" {",
            "#endif",
            "",
            "typedef struct lib_ctx",
            "{",
            "    int flags;",
            "} lib_ctx;",
            "",
            "int lib_init(lib_ctx *ctx,",
            "             int flags);",
            "static inline int lib_flags(const lib_ctx *ctx)",
            "{",
            "    if (ctx)",
            "    {",
            "        return ctx->flags;",
            "    }",
            "    return 0;",
            "}",
            "",
            "#ifdef __cplusplus",
            "}",
            "#endif",
            "#endif",
        ],
    ),
    (
        "c",
        &[
            "extern \"C\" {",
            "int f(void);",
            "struct s",
            "{",
            "    int a;",
            "};",
            "}",
        ],
    ),
    (
        "cpp",
        &[
            "extern \"C\"",
            "{",
            "int f(void);",
            "enum e",
            "{",
            "    A,",
            "    B",
            "};",
            "}",
            "namespace n {",
            "extern \"C\" {",
            "void g(void);",
            "class C",
            "{",
            "public:",
            "    int c;",
            "};",
            "}",
            "}",
        ],
    ),
    (
        "c",
        &[
            "enum color",
            "{",
            "    RED,",
            "#ifdef GREEN_TOO",
            "    GREEN,",
            "#endif",
            "    BLUE",
            "};",
            "",
            "struct s",
            "{",
            "#if A",
            "    int a;",
            "#else",
            "    long a;",
            "#endif",
            "};",
        ],
    ),
    (
        "cpp",
        &[
            "class Widget",
            "{",
            "public:",
            "#ifdef X",
            "    int a;",
            "#else",
            "    int b;",
            "#endif",
            "    void f();",
            "private:",
            "#if Y",
            "    int c;",
            "#endif",
            "};",
        ],
    ),
    (
        "cpp",
        &[
            "namespace n {",
            "#ifdef X",
            "int a;",
            "#else",
            "int b;",
            "#endif",
            "class C",
            "{",
            "#if Y",
            "    int c;",
            "#endif",
            "};",
            "}",
        ],
    ),
    (
        "glsl",
        &[
            "#ifndef ONLY_BACKGROUND",
            "out float alpha;",
            "#else",
            "out float beta;",
            "#endif",
            "void main() {",
            "#if A",
            "    alpha = 1.0;",
            "#else",
            "    beta = 1.0;",
            "#endif",
            "}",
        ],
    ),
    (
        "hlsl",
        &[
            "struct VSOut",
            "{",
            "#ifdef A",
            "    float4 pos : SV_Position;",
            "#else",
            "    float4 pos2 : SV_Position;",
            "#endif",
            "};",
            "#ifdef B",
            "float4 main(VSOut i) : SV_Target",
            "{",
            "#if C",
            "    return i.pos;",
            "#else",
            "    return i.pos2;",
            "#endif",
            "}",
            "#endif",
        ],
    ),
    (
        "slang",
        &[
            "struct VSOut",
            "{",
            "#ifdef A",
            "    float4 pos;",
            "#else",
            "    float4 pos2;",
            "#endif",
            "};",
            "#ifdef B",
            "float4 main(VSOut i)",
            "{",
            "#if C",
            "    return i.pos;",
            "#else",
            "    return i.pos2;",
            "#endif",
            "}",
            "#endif",
        ],
    ),
    // The HLSL and Slang grammars also recognise C++ `extern "C"` blocks.
    (
        "hlsl",
        &[
            "#ifdef __cplusplus",
            "extern \"C\" {",
            "#endif",
            "float f(float x);",
            "struct S",
            "{",
            "    float a;",
            "};",
            "#ifdef __cplusplus",
            "}",
            "#endif",
        ],
    ),
    (
        "slang",
        &[
            "#ifdef __cplusplus",
            "extern \"C\" {",
            "#endif",
            "float f(float x);",
            "struct S",
            "{",
            "    float a;",
            "};",
            "#ifdef __cplusplus",
            "}",
            "#endif",
        ],
    ),
];

static GRAMMARS: LazyLock<Grammars> = LazyLock::new(|| {
    let cache = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("ned-lang-grammars");
    Grammars::new(GrammarConfig::new(Some(cache), Arc::new(LocalRunner)))
});

struct Lang {
    spec: &'static IndentSpec,
    syntax: &'static LangSyntax,
    language: tree_sitter::Language,
    rules: CompiledRules,
}

impl Lang {
    fn of(name: &str) -> Self {
        let languages = Languages::builtin().expect("the built-in manifests");
        let def = languages
            .get(languages.by_name(name).expect("a built-in language"))
            .expect("a registered language");
        let grammar = GRAMMARS
            .load(def.grammar.as_ref().expect("a grammar"))
            .expect("the grammar loads");
        let language = grammar.language().clone();
        let spec = ned_lang::indent::lang::builtin(name).expect("an indentation");
        let Engine::Rules(set) = &spec.engine else {
            panic!("{name} indents with its rule table")
        };
        Self {
            spec,
            syntax: ned_lang::syntax::lang::builtin(name).expect("a syntax"),
            rules: set.compile(&language).expect("the rules compile"),
            language,
        }
    }

    fn indenter<T>(&self, source: &str, f: impl FnOnce(&Indenter<'_, '_>) -> T) -> T {
        let text = Text::from(source);
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&self.language).expect("a compatible grammar");
        let tree = parser.parse(source, None).expect("a parse");
        let (overrides, cache) = (Overrides::new(), PpssCache::new());
        let syntax = Syntax::new(&text, &self.syntax.syntax, &overrides, &cache);
        let rules = TreeRules {
            root: tree.root_node(),
            rules: &self.rules,
        };
        f(&Indenter::new(self.spec, &syntax, Some(rules)))
    }

    fn region(&self, source: &str) -> String {
        if source.is_empty() {
            return String::new();
        }
        let last = Text::from(source).line_count() - 1;
        let changes = self.indenter(source, |indenter| indenter.region(0, last));
        let mut lines: Vec<String> = source.split('\n').map(str::to_owned).collect();
        for (line, whitespace) in changes {
            let line = &mut lines[line as usize];
            *line = format!("{whitespace}{}", line.trim_start());
        }
        lines.join("\n")
    }

    fn tab(&self, source: &str, line: u32) -> String {
        let current = indentation(source.split('\n').nth(line as usize).expect("the line"));
        let request = Request::Tab { repeated: false };
        match self.indenter(source, |indenter| indenter.column(line, request)) {
            Some(column) => indent_line_to(current, column, self.spec.tab_width, self.spec.use_tabs),
            None => current.to_owned(),
        }
    }

    /// `None` opens a line before the first line.
    fn ret(&self, source: &str, line: Option<u32>) -> Option<u32> {
        let (at, new) = match line {
            Some(line) => (line_end(source, line), line + 1),
            None => (0, 0),
        };
        let opened = format!("{}\n{}", &source[..at], &source[at..]);
        self.indenter(&opened, |indenter| indenter.column(new, Request::Line))
    }
}

fn indentation(line: &str) -> &str {
    &line[..line.len() - line.trim_start().len()]
}

fn line_end(source: &str, line: u32) -> usize {
    source
        .split('\n')
        .take(line as usize + 1)
        .map(|l| l.len() + 1)
        .sum::<usize>()
        - 1
}

fn reindented(source: &str, whitespace: &str) -> String {
    let lines: Vec<String> = source
        .split('\n')
        .map(|l| match l.trim_start() {
            "" => String::new(),
            code => format!("{whitespace}{code}"),
        })
        .collect();
    lines.join("\n")
}

fn with_indentation(source: &str, line: u32, whitespace: &str) -> String {
    let mut lines: Vec<String> = source.split('\n').map(str::to_owned).collect();
    let text = &mut lines[line as usize];
    *text = format!("{whitespace}{}", text.trim_start());
    lines.join("\n")
}

fn directive(text: &str) -> bool {
    text.trim_start().starts_with('#')
}

fn without_directives(source: &str) -> String {
    let lines: Vec<&str> = source.split('\n').filter(|l| !directive(l)).collect();
    lines.join("\n")
}

#[test]
fn a_large_function_needs_a_cancellable_parse_off_the_editor_thread() {
    let c = Lang::of("c");
    let body = "    x++;\n".repeat(5_000);
    let text = Text::from(format!("void f(void) {{\n#if A\n{body}#endif\n}}\n").as_str());
    let (overrides, cache) = (Overrides::new(), PpssCache::new());
    let syntax = Syntax::new(&text, &c.syntax.syntax, &overrides, &cache);
    let cancel = CancelToken::detached();
    let block = 2..3;
    let view = |limit| CodeView::prepare(&syntax, &c.language, std::slice::from_ref(&block), limit, &cancel);
    assert!(view(FOREGROUND_BYTES).is_none());
    assert!(view(Pos::MAX).expect("worker view")[0].tree().is_some());
    cancel.cancel();
    assert!(view(Pos::MAX).is_none());
}

#[test]
fn distant_cursors_skip_the_function_between_them() {
    let c = Lang::of("c");
    let body = "    x++;\n".repeat(5_000);
    let source = format!(
        "void a() {{\n    f();\n    g();\n}}\nvoid b() {{\n#if A\n{body}#endif\n}}\nvoid c() {{\n    h();\n}}\n"
    );
    let text = Text::from(source.as_str());
    let (overrides, cache) = (Overrides::new(), PpssCache::new());
    let syntax = Syntax::new(&text, &c.syntax.syntax, &overrides, &cache);
    let last = text.line_of(source.find("h();").expect("last call"));
    let blocks = [1..2, 2..3, last..last + 1];
    let views = CodeView::prepare(&syntax, &c.language, &blocks, Pos::MAX, &CancelToken::never())
        .expect("two windows");
    assert_eq!(views.len(), 2);
    assert!(
        views
            .iter()
            .all(|v| v.tree().is_none() && v.directives().is_empty())
    );
    assert!(CodeView::at(&views, 5).is_none());
    assert!(CodeView::at(&views, last).is_some());
}

#[test]
fn code_in_conditionals_indents_as_without_the_directives() {
    let mut failures = Vec::new();
    for &(language, lines) in CASES {
        let lang = Lang::of(language);
        let text = &format!("{}\n", lines.join("\n"));
        let mut check = |what: String, ours: &str, want: &str| {
            if ours != want {
                failures.push(format!("{language} {what}:\n{ours}\n--- wanted:\n{want}\n"));
            }
        };
        let code = without_directives(text);
        check("without its directives".into(), &lang.region(&code), &code);
        for from in ["", "             "] {
            check(
                format!("M-u from {from:?}"),
                &lang.region(&reindented(text, from)),
                text,
            );
        }
        let mut code_lines: u32 = 0;
        for (line, want) in (0..).zip(lines.iter().map(|l| indentation(l))) {
            for from in ["", "             "] {
                let ours = lang.tab(&with_indentation(text, line, from), line);
                check(format!("TAB on line {line} from {from:?}"), &ours, want);
            }
            // Before any code, the comparison is with a line opened at the start of the text.
            if !directive(lines[line as usize]) {
                code_lines += 1;
            }
            let (ours, want) = (
                lang.ret(text, Some(line)),
                lang.ret(&code, code_lines.checked_sub(1)),
            );
            check(
                format!("RET after line {line}"),
                &format!("{ours:?}"),
                &format!("{want:?}"),
            );
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn ret_in_an_extern_c_block_opens_a_line_at_its_column() {
    let header = concat!(
        "#ifdef __cplusplus\n",
        "extern \"C\" {\n",
        "#endif\n",
        "int f(void);\n",
        "struct s {\n",
        "    int a;\n",
        "};\n",
        "#ifdef __cplusplus\n",
        "}\n",
        "#endif\n",
    );
    let code = without_directives(header);
    for language in ["c", "cpp", "hlsl", "slang"] {
        let lang = Lang::of(language);
        for (line, want) in (0..).zip([0, 0, 0, 0, 4, 4, 0, 0, 0, 0]) {
            assert_eq!(
                lang.ret(header, Some(line)),
                Some(want),
                "{language}: RET after line {line}"
            );
        }
        for (line, want) in (0..).zip([0, 0, 4, 4, 0, 0]) {
            assert_eq!(
                lang.ret(&code, Some(line)),
                Some(want),
                "{language}: RET after line {line} without the directives"
            );
        }
    }
}

#[test]
fn a_hash_in_a_comment_a_string_or_a_continued_directive_starts_no_directive() {
    let lang = Lang::of("c");
    let text = concat!(
        "/*\n",
        "   # a heading\n",
        " */\n",
        "void f(void)\n",
        "{\n",
        "#define STR(x) \\\n",
        "    #x\n",
        "    const char *s = \"a\\\n",
        "  # in a string\\\n",
        "\";\n",
        "#if A\n",
        "    g();\n",
        "#endif\n",
        "}\n",
    );
    let hashless = |text: &str| {
        text.replace("# a heading", "- a heading")
            .replace("#x", "-x")
            .replace("# in a string", "- in a string")
    };
    assert_eq!(hashless(&lang.region(text)), lang.region(&hashless(text)));
}
