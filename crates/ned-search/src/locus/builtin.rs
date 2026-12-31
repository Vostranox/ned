// SPDX-License-Identifier: GPL-3.0-or-later AND (MIT OR Apache-2.0) AND BSD-3-Clause
// Copyright (C) 2026 Vostranox

//! Rule order matters. A match is skipped if an earlier rule claimed any of its text.
//!
//! The Emacs rules are ported from GNU Emacs's lisp/progmodes/compile.el and grep.el (Emacs 32.0.50,
//! GPL-3.0-or-later). `rustc-colon`, `rustc-backtrace` and `rustc-refs` are ported from rust-mode's
//! rust-compile.el (commit 0058837c048c; MIT OR Apache-2.0, author Mozilla), and `go-test` is
//! ported from go-mode's go-mode.el (commit 8aaaa9d2574d; BSD-3-Clause, Copyright 2013 The go-mode
//! Authors. All rights reserved). docs/legal/THIRD_PARTY.d/editor-ports.md holds their notices.

use ned_base::ColumnUnit;

use super::rule::{ColumnSource, LocusFace, Origin, RuleSpec, Severity};
use LocusFace::{
    Default as DefaultFace, Error as ErrorFace, Info as InfoFace, Line, Separator, Severity as SeverityFace,
    Warning as WarningFace,
};
use Severity::{Error, Info, Warning};

#[derive(Clone, Copy, Debug)]
pub(crate) struct Builtin {
    pub(crate) name: &'static str,
    pub(crate) regex: &'static str,
    pub(crate) severity: Option<Severity>,
    pub(crate) link: Option<&'static str>,
    pub(crate) column: ColumnSource,
    pub(crate) unit: Option<ColumnUnit>,
    pub(crate) highlights: &'static [(Option<&'static str>, LocusFace)],
    pub(crate) origin: Origin,
}

const fn rule(name: &'static str, regex: &'static str) -> Builtin {
    Builtin {
        name,
        regex,
        severity: None,
        link: None,
        column: ColumnSource::Group,
        unit: None,
        highlights: &[],
        origin: Origin::Emacs,
    }
}

impl Builtin {
    pub(crate) fn spec(&self) -> RuleSpec {
        RuleSpec {
            name: self.name.to_owned(),
            regex: self.regex.to_owned(),
            severity: self.severity,
            link: self.link.map(str::to_owned),
            column: self.column,
            unit: self.unit,
            highlights: self
                .highlights
                .iter()
                .map(|(g, f)| (g.map(str::to_owned), *f))
                .collect(),
            origin: self.origin,
        }
    }

    const fn severity(mut self, severity: Severity) -> Self {
        self.severity = Some(severity);
        self
    }

    const fn link(mut self, group: &'static str) -> Self {
        self.link = Some(group);
        self
    }

    const fn current_column(mut self) -> Self {
        self.column = ColumnSource::CurrentColumn;
        self
    }

    const fn unit(mut self, unit: ColumnUnit) -> Self {
        self.unit = Some(unit);
        self
    }

    const fn highlights(mut self, highlights: &'static [(Option<&'static str>, LocusFace)]) -> Self {
        self.highlights = highlights;
        self
    }

    const fn melpa(mut self, package: &'static str) -> Self {
        self.origin = Origin::Melpa(package);
        self
    }

    const fn ned(mut self) -> Self {
        self.origin = Origin::Ned;
        self
    }

    const fn grep(mut self) -> Self {
        self.origin = Origin::Grep;
        self
    }
}

pub(crate) const BUILTIN: &[Builtin] = &[
    rule("rustc-colon", r#"^ *::: (?P<link>(?P<file>[^\n]+):(?P<line>[0-9]+):(?P<col>[0-9]+))"#).melpa("rust-mode").severity(Info).link("link").unit(ColumnUnit::Char),
    rule("rustc-backtrace", r#"^ +at (?P<link>(?P<file>[^\n]+):(?P<line>[0-9]+):(?P<col>[0-9]+))"#).melpa("rust-mode").severity(Info).link("link").unit(ColumnUnit::Char),
    rule("absoft", r#"^(?:[Ee]rror on |[Ww]arning on(?P<warn> ))?[Ll]ine[ \t]+(?P<line>[0-9]+)[ \t]+of[ \t]+"?(?P<file>[a-zA-Z]?:?[^":\n]+)"?:"#),
    rule("ada", r#"(?P<warn>warning: .*)? at (?P<file>[^ \n]+):(?P<line>[0-9]+)$"#),
    rule("aix", r#" in line (?P<line>[0-9]+) of file (?P<file>[^ \n]+[^. \n])\.? "#).severity(Error),
    rule("ansible-fatal", r#"^fatal: .*: FAILED!"#).severity(Error).highlights(&[(None, ErrorFace)]),
    rule("ansible-error", r#"^\[ERROR\]:"#).severity(Error).highlights(&[(None, ErrorFace)]),
    rule("ansible-warning", r#"^\[(?:DEPRECATION )?WARNING\]:"#).severity(Warning).highlights(&[(None, WarningFace)]),
    rule("ansible-included", r#"^included: (?P<file>[^\s]+)"#).severity(Info).link("file"),
    rule("ansible-origin", r#"^Origin: (?P<file>[^\s]+):(?P<line>[0-9]+):(?P<col>[0-9]+)"#).severity(Info).link("file"),
    rule("ant", r#"^[ \t]*(?:\[[^\] \n]+\][ \t]*){1,2}(?P<file>(?:[A-Za-z]:)?[^: \n]+):(?P<line>[0-9]+):(?:(?P<col>[0-9]+):(?P<eline>[0-9]+):(?P<ecol>[0-9]+):)?(?P<warn> warning)?"#),
    rule("bash", r#"^(?P<file>[^: \n\t]+): line (?P<line>[0-9]+):"#).severity(Error),
    rule("borland", r#"^(?:Error|Warnin(?P<warn>g)) (?:[FEW][0-9]+ )?(?P<file>[a-zA-Z]?:?[^:( \t\n]+) (?P<line>[0-9]+)(?:[) \t]|:[^0-9\n])"#),
    rule("python-tracebacks-and-caml", r#"^[ \t]*File (?:"(?P<file>[^," \n\t<>]+)"|(?P<file_2>[^," \n\t<>]+)), lines? (?P<line>[0-9]+)-?(?P<eline>[0-9]+)?(?:$|,(?: characters? (?P<col>[0-9]+)-?(?P<ecol>[0-9]+)?:)?(?P<warn>[ \n]Warning(?: [0-9]+)?:)?)"#),
    rule("cmake", r#"^CMake (?:Error|(?P<warn>Warning)) at (?P<file>.*):(?P<line>[1-9][0-9]*) \([^)]+\):$"#),
    rule("cmake-info", r#"^  (?: \*)?(?P<file>.*):(?P<line>[1-9][0-9]*) \([^)]+\)$"#).severity(Info),
    rule("comma", r#"^"(?P<file>[^," \n\t]+)", line (?P<line>[0-9]+)(?:[(. pos]+(?P<col>[0-9]+)\)?)?[:.,; (\-](?P<warn> warning:|[\-0-9 ]*\(W\))?"#),
    rule("msft", r#"^ *(?:[0-9]+>)?(?P<file>(?:[a-zA-Z]:)?[^ :(\t\n][^:(\t\n]*)\((?P<line>[0-9]+)(?:,(?P<col>[0-9]+))?\) ?: (?:see declaration|(?:warnin(?P<warn>g)|[a-z ]+) C[0-9]+:)"#),
    rule("msvc-parens", r#"^ *(?:[0-9]+>)?(?P<file>(?:[a-zA-Z]:)?[^:(\t\n]*\([^:\t\n]*?)\((?P<line>[0-9]+)(?:,(?P<col>[0-9]+))?\) ?: (?:see declaration|(?:warnin(?P<warn>g)|[a-z ]+) C[0-9]+:)"#).ned(),
    rule("edg-1", r#"^(?P<file>[^ \n]+)\((?P<line>[0-9]+)\): (?:error|warnin(?P<warn>g)|remar(?P<info>k))"#),
    rule("edg-2", r#"at line (?P<line>[0-9]+) of "(?P<file>[^ \n]+)"$"#).severity(Info),
    rule("epc", r#"^Error [0-9]+ at \((?P<line>[0-9]+):(?P<file>[^)\n]+)\)"#).severity(Error),
    rule("ftnchek", r#"(?P<warn>^Warning .*)? line[ \n](?P<line>[0-9]+)[ \n](?:col (?P<col>[0-9]+)[ \n])?file (?P<file>[^ :;\n]+)"#),
    rule("gradle-kotlin", r#"^(?:(?P<warn>w)|(?P<info>[iv])|e): file://(?P<file>(?:[A-Za-z]:)?[^\n:]+):(?P<line>[0-9]+):(?P<col>[0-9]+) "#),
    rule("gradle-kotlin-legacy", r#"^(?:(?P<warn>w)|(?P<info>[iv])|e): (?P<file>(?:[A-Za-z]:)?[^\n:]+): \((?P<line>[0-9]+), (?P<col>[0-9]+)\): "#),
    rule("gradle-android", r#"^ *ERROR:(?P<file>[^\n:]+):(?P<line>[0-9]+): "#).severity(Error),
    rule("iar", r#"^"(?P<file>.*)",(?P<line>[0-9]+)\s+(?:Error|Warnin(?P<warn>g))\[[0-9]+\]:"#),
    rule("ibm", r#"^(?P<file>[^( \n\t]+)\((?P<line>[0-9]+):(?P<col>[0-9]+)\) : (?:warnin(?P<warn>g)|informationa(?P<info>l))?"#),
    rule("irix", r#"^[\-\p{L}\p{Nd}_/ ]+: (?:(?:[sS]evere|[eE]rror|[wW]arnin(?P<warn>g)|[iI]nf(?P<info>o))[0-9 ]*: )?(?P<file>[^," \n\t]+)(?:, line|:) (?P<line>[0-9]+):"#),
    rule("java", r#"^(?:[ \t]+at |==[0-9]+== +(?:at|b(?P<warn>y))).+\((?P<file>[^()\n]+):(?P<line>[0-9]+)\)$"#),
    rule("javac", r#"^(?P<file>(?:[A-Za-z]:)?[^\n:]+):(?P<line>[0-9]+): (?P<warn>warning: )?.*\n.*\n *\^$"#).current_column(),
    rule("jikes-file", r#"^(?:Found|Issued) .* compiling "(?P<file>.+)":$"#).severity(Info),
    rule("maven", r#"^(?:\[(?:ERROR|(?P<warn>WARNING)|(?P<info>INFO))\] )?(?P<file>[^\n \[](?:[^\n :]| [^\n/\-]|:[^\n \[])*):\[(?P<line>[0-9]+),(?P<col>[0-9]+)\] "#),
    rule("jikes-line", r#"^ *(?P<line>[0-9]+)\.[ \t]+.*\n +(?P<hl2><\-*>\n\*\*\* (?:Error|Warnin(?:g)))"#).severity(Error).highlights(&[(Some("hl2"), SeverityFace)]),
    rule("clang-include", r#"^In file included from (?P<file>[^\n:]+):(?P<line>[0-9]+):$"#).severity(Info),
    rule("gcc-include", r#"^(?:In file included |                 |\t)from (?P<file>[0-9]*[^0-9\n](?:[^\n :]| [^\-/\n]|:[^ \n])*?):(?P<line>[0-9]+)(?::(?P<col>[0-9]+))?(?:(?P<info>[:,]|$))?"#),
    rule("ruby-Test::Unit", r#"^    [\[ ]?(?P<file>[^ (].*):(?P<line>[1-9][0-9]*)(?:\])?:in "#).severity(Error),
    rule("rust-panic", r#"^(?:    )?thread '.+' (?:\([0-9]+\) )?(?P<hl1>panicked) at (?P<file>.+):(?P<line>[0-9]+):(?P<col>[0-9]+):$"#).severity(Error).unit(ColumnUnit::Char).highlights(&[(Some("hl1"), ErrorFace)]),
    rule("rust", r#"^(?:(?P<hl1>error)|(?P<warn>warning)|(?P<info>note))(?:\[[0-9A-Z]+\])?:.*\n +\-\-> (?P<file>.+):(?P<line>[0-9]+):(?P<col>[0-9]+)"#).unit(ColumnUnit::Char).highlights(&[(Some("hl1"), ErrorFace), (Some("warn"), WarningFace), (Some("info"), InfoFace)]),
    rule("rustc-refs", r#"^(?P<line>[0-9]+)\s*\|"#).melpa("rust-mode").severity(Info).link("line"),
    rule("lua", r#"^[^\t\n]+?: (?P<file>[^\t\n]+?):(?P<line>[0-9]+): .+\nstack traceback:\n\t"#).severity(Error).link("file"),
    rule("lua-stack", r#"^\t(?:\[C\]:|(?P<file>[^\t\n]+?):(?:(?P<line>[0-9]+):)?) in "#).severity(Info).link("file"),
    rule("gmake", r#": \*\*\* \[(?P<link>(?P<file>.+?):(?P<line>[0-9]+): .+)\]"#).severity(Info).link("link"),
    rule("gnu", r#"^(?:[\p{L}][.\p{L}\p{Nd}\-]+: ?| +\|?)?(?P<file>(?:[^\t\n 0-9]|[0-9]+[^\n0-9])(?:[^\n :]| [^\n/\-]|:[^\n ])*?): ?(?P<line>[0-9]+)(?:\-(?P<eline>[0-9]+)(?:\.(?P<ecol>[0-9]+))?|[.:](?P<col>[0-9]+)(?:\-(?:(?P<eline_2>[0-9]+)\.)?(?P<ecol_2>[0-9]+))?)?:(?: *(?P<warn>(?:FutureWarning|RuntimeWarning|W(?::|arning)|warning))| *(?P<info>(?:I(?::|nfo(?:rmation(?:al)?)?)|Note|in(?:fo(?:rmation(?:al)?)?|stantiated from)|note|required from)|\[ skipping .+ \])| *(?:[Ee]rror)|[0-9]?(?:[^\n0-9]|$)|[0-9][0-9][0-9])"#),
    rule("cucumber", r#"(?:^(?:cucumber(?: \-p [^\s]+)?|     )|\#) (?P<file>[^(].*):(?P<line>[1-9][0-9]*)"#).severity(Error),
    rule("lcc", r#"^(?:E|(?P<warn>W)), (?P<file>[^(\n]+)\((?P<line>[0-9]+),[ \t]*(?P<col>[0-9]+)"#),
    rule("makepp", r#"^makepp(?:(?:: warning(?P<warn>:).*?|(?P<info>: Scanning|: [LR]e?l?oading makefile|: Imported|log:.*?) |: .*?)`(?P<link>(?P<file>\S+?)(?::(?P<line>[0-9]+))?)['(])"#).link("link"),
    rule("mips-1", r#" \((?P<line>[0-9]+)\) in (?P<file>[^ \n]+)"#).severity(Error),
    rule("mips-2", r#" in (?P<file>[^()\n ]+)\((?P<line>[0-9]+)\)$"#).severity(Error),
    rule("oracle", r#"^(?:Semantic error|Error|PCC\-[0-9]+:).* line (?P<line>[0-9]+)(?:(?:,| at)? column (?P<col>[0-9]+))?(?:,| in| of)? file (?P<file>.*?):?$"#).severity(Error),
    rule("perl", r#" at (?P<file>[^ \n]+) line (?P<line>[0-9]+)(?:[,.]|$| during global destruction\.$)"#).severity(Error),
    rule("php", r#"(?:Parse|Fatal) error: (?:.*) in (?P<file>.*) on line (?P<line>[0-9]+)"#).severity(Error),
    rule("rxp", r#"^(?:Error|Warnin(?P<warn>g)):.*\n.* line (?P<line>[0-9]+) char (?P<col>[0-9]+) of file://(?P<file>.+)"#),
    rule("shellcheck", r#"^In (?P<file>.+) line (?P<line>[0-9]+):"#).severity(Error),
    rule("sparc-pascal-file", r#"^\w\w\w \w\w\w +[0-3]?[0-9] +[0-2][0-9]:[0-5][0-9]:[0-5][0-9] [12][09][0-9][0-9] +(?P<file>.*):$"#).severity(Info),
    rule("sparc-pascal-line", r#"^(?P<hl1>(?:E|(?P<warn>w)) +[0-9]+) line (?P<line>[0-9]+) \-  "#).highlights(&[(Some("hl1"), SeverityFace)]),
    rule("sparc-pascal-example", r#"^ +(?P<line>[0-9]+) +.*\n(?P<hl2>(?:e|(?P<warn>w)) [0-9]+)\-+"#).highlights(&[(Some("hl2"), SeverityFace)]),
    rule("sun", r#": (?:ERROR|WARNIN(?P<warn>G)|REMAR(?P<info>K)) (?:[\p{L}\p{Nd} ]+, )?File = (?P<file>.+), Line = (?P<line>[0-9]+)(?:, Column = (?P<col>[0-9]+))?"#),
    rule("sun-ada", r#"^(?P<file>[^, \n\t]+), line (?P<line>[0-9]+), char (?P<col>[0-9]+)[:., (\-]"#).severity(Error),
    rule("watcom", r#"^[ \t]*(?P<file>(?:[a-zA-Z]:)?[^ :(\t\n][^:(\t\n]*)\((?P<line>[0-9]+)\): ?(?:(?:Error! E[0-9]+)|(?P<warn>Warning! W[0-9]+)):"#),
    rule("4bsd", r#"(?:^|::  |\S\( )(?P<file>/[^ \n\t()]+)\((?P<line>[0-9]+)\)(?:: (?P<warn>warning:)?|$| \),)"#),
    rule("gcov-file", r#"^ *\-: *(?P<line>0):Source:(?P<file>.+)$"#).severity(Info),
    rule("gcov-header", r#"^ *\-: *(?P<line>0):(?:Object|Graph|Data|Runs|Programs):.+$"#).severity(Info),
    rule("gcov-nomark", r#"^ *\-: *(?P<line>[1-9]|[0-9]{2,}):.*$"#).severity(Info).highlights(&[(None, DefaultFace), (Some("line"), Line)]),
    rule("gcov-called-line", r#"^ *(?P<hl1>[0-9]+): *(?P<line>[0-9]+):.*$"#).severity(Info).highlights(&[(None, DefaultFace), (Some("hl1"), InfoFace), (Some("line"), Line)]),
    rule("gcov-never-called", r#"^ *(?P<hl1>\#\#\#\#\#): *(?P<line>[0-9]+):.*$"#).severity(Error).highlights(&[(None, DefaultFace), (Some("hl1"), ErrorFace), (Some("line"), Line)]),
    rule("perl--Pod::Checker", r#"^\*\*\* (?:ERROR|(?P<warn>WARNING)).* (?:at|on) line (?P<line>[0-9]+) (?:.* )?in file (?P<file>[^ \t\n]+)"#),
    rule("perl--Test", r#"^\# Failed test [0-9]+ in (?P<file>[^ \t\r\n]+) at line (?P<line>[0-9]+)"#).severity(Error),
    rule("perl--Test2", r#"^(?:.*NOK.*)?\# Test [0-9]+ got:.* \((?P<file>[^ \t\r\n]+) at line (?P<line>[0-9]+)(?: fail \#[0-9]+)?\)"#).severity(Error),
    rule("perl--Test::Harness", r#"^.*NOK.* (?P<file>[^ \t\r\n]+) at line (?P<line>[0-9]+)"#).severity(Error),
    rule("weblint", r#"^(?P<file>[^ \t\r\n(]+) \((?P<line>[0-9]+):(?P<col>[0-9]+)\) "#).severity(Error),
    rule("guile-file", r#"^In (?P<file>.+\..+):\n"#).severity(Info),
    rule("guile-line", r#"^ *(?P<line>[0-9]+): *(?P<col>[0-9]+)"#).severity(Error),
    rule("typescript-tsc-plain", r#"^(?P<file>[^\t\n ()][^\n()]*)\((?P<line>[0-9]+),(?P<col>[0-9]+)\): error [0-9A-Z]+: "#).severity(Error).unit(ColumnUnit::Utf16),
    rule("typescript-tsc-pretty", r#"^(?P<file>[^\t\n ()][^\n()]*):(?P<line>[0-9]+):(?P<col>[0-9]+) \- error [0-9A-Z]+: "#).severity(Error).unit(ColumnUnit::Utf16),
    rule("go-test", r#"^[ \t]+(?P<file>[^()\t\n]+):(?P<line>[0-9]+):? .*$"#).melpa("go-mode").severity(Error),
    rule("grep-0", r#"^(?:(?P<file>[^\x00\n]+)(?P<hl3>\x00)(?P<line>[0-9]+):|(?P<file_2>(?:[a-zA-Z]:)?[^\n:]+?[^\n/:]):[\t ]*(?P<line_2>[1-9][0-9]*)[\t ]*:)"#).grep().severity(Error).highlights(&[(Some("hl3"), Separator)]),
    rule("grep-1", r#"^Binary file (?P<file>.+) matches"#).grep().severity(Info).link("file"),
];
