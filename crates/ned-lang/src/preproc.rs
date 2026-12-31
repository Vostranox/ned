// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Finds inactive C-family preprocessor branches from the file and the configured defines when the
//! language server supplies no report.
//! Evaluate each possible branch separately. Only macro states shared by all outcomes survive.
//! A region spans whole lines between two directives, excluding the final line break. A backslash
//! continues a directive onto the next line. A block comment crossing the line ending does not.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::num::NonZeroU16;
use std::ops::Range;

use ned_base::Pos;
use ned_text::Text;
use tree_sitter::{Language, Node};

/// Limit recursion through both nested branches and condition operands.
const MAX_DEPTH: usize = 128;

/// Returns `None` for grammars without `preproc_ifdef`. Unknown branches stay undimmed.
pub fn inactive_regions(root: Node<'_>, text: &Text, defines: &[impl AsRef<str>]) -> Option<Vec<Range<Pos>>> {
    let kinds = Kinds::of(&root.language())?;
    let macros = defines
        .iter()
        .map(|name| (Box::from(name.as_ref()), Macro::Defined))
        .collect();
    let mut eval = Eval {
        kinds,
        text,
        macros,
        journal: Vec::new(),
        includes: 0,
        regions: Vec::new(),
        depth: 0,
        too_deep: false,
    };
    eval.scan(root);
    // A skipped body could change any macro used later in the file.
    Some(if eval.too_deep { Vec::new() } else { eval.regions })
}

/// What a condition is known to be, ordered so that Kleene's `and` is the minimum and `or` the maximum.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Tri {
    False,
    Unknown,
    True,
}

impl Tri {
    fn not(self) -> Tri {
        match self {
            Tri::False => Tri::True,
            Tri::Unknown => Tri::Unknown,
            Tri::True => Tri::False,
        }
    }

    fn and(self, other: Tri) -> Tri {
        self.min(other)
    }

    fn or(self, other: Tri) -> Tri {
        self.max(other)
    }
}

/// An unlisted macro is unknown because a header or compiler flag may define it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Macro {
    Defined,
    /// Undefined when the file had seen this many `#include`s: one after it may define it again.
    Undefined(u32),
}

/// The state two branches agree on, or unknown. For two `#undef`s, the earlier include count
/// lets an intervening `#include` invalidate the result.
fn join(a: Option<Macro>, b: Option<Macro>) -> Option<Macro> {
    match (a, b) {
        (Some(Macro::Defined), Some(Macro::Defined)) => Some(Macro::Defined),
        (Some(Macro::Undefined(a)), Some(Macro::Undefined(b))) => Some(Macro::Undefined(a.min(b))),
        _ => None,
    }
}

/// Missing kinds have id 0, which no node has. Member and enumerator lists alias C's `#if` rules.
struct Kinds {
    if_: u16,
    ifdef: u16,
    elif: u16,
    elifdef: u16,
    else_: u16,
    define: u16,
    function_define: u16,
    call: u16,
    include: u16,
    ifndef: u16,
    elifndef: u16,
    endif: u16,
    defined: u16,
    number: u16,
    identifier: u16,
    parenthesized: u16,
    unary: u16,
    binary: u16,
    condition: u16,
    name: u16,
    alternative: u16,
    directive: u16,
    argument: u16,
    operator: u16,
    left: u16,
    right: u16,
}

impl Kinds {
    fn of(language: &Language) -> Option<Kinds> {
        let named = |kind: &str| language.id_for_node_kind(kind, true);
        let token = |kind: &str| language.id_for_node_kind(kind, false);
        let field = |name: &str| language.field_id_for_name(name).map_or(0, NonZeroU16::get);
        let ifdef = named("preproc_ifdef");
        (ifdef != 0).then(|| Kinds {
            if_: named("preproc_if"),
            ifdef,
            elif: named("preproc_elif"),
            elifdef: named("preproc_elifdef"),
            else_: named("preproc_else"),
            define: named("preproc_def"),
            function_define: named("preproc_function_def"),
            call: named("preproc_call"),
            include: named("preproc_include"),
            ifndef: token("#ifndef"),
            elifndef: token("#elifndef"),
            endif: token("#endif"),
            defined: named("preproc_defined"),
            number: named("number_literal"),
            identifier: named("identifier"),
            parenthesized: named("parenthesized_expression"),
            unary: named("unary_expression"),
            binary: named("binary_expression"),
            condition: field("condition"),
            name: field("name"),
            alternative: field("alternative"),
            directive: field("directive"),
            argument: field("argument"),
            operator: field("operator"),
            left: field("left"),
            right: field("right"),
        })
    }

    fn continues(&self, kind: u16) -> bool {
        kind == self.elif || kind == self.elifdef || kind == self.else_
    }
}

type Outcome = HashMap<Box<str>, Option<Macro>>;

struct Eval<'a> {
    kinds: Kinds,
    text: &'a Text,
    macros: HashMap<Box<str>, Macro>,
    /// The values `macros` had before each change, so a branch's changes can be undone.
    journal: Vec<(Box<str>, Option<Macro>)>,
    includes: u32,
    regions: Vec<Range<Pos>>,
    depth: usize,
    too_deep: bool,
}

impl<'a> Eval<'a> {
    fn scan(&mut self, node: Node<'_>) {
        let mut cursor = node.walk();
        let mut depth = 0_usize;
        let mut down = cursor.goto_first_child();
        loop {
            if down {
                depth += 1;
            } else {
                loop {
                    if depth == 0 {
                        return;
                    }
                    if cursor.goto_next_sibling() {
                        break;
                    }
                    cursor.goto_parent();
                    depth -= 1;
                }
            }
            down = self.visit(cursor.node()) && cursor.goto_first_child();
        }
    }

    /// Only multiline nodes can contain directives because a directive occupies a line of its own.
    fn visit(&mut self, node: Node<'_>) -> bool {
        if self.too_deep {
            return false;
        }
        let k = &self.kinds;
        let kind = node.kind_id();
        if kind == k.if_ || kind == k.ifdef {
            self.chain(node);
        } else if kind == k.define || kind == k.function_define {
            if let Some(name) = node.child_by_field_id(k.name) {
                let name = self.source(name);
                self.set(&name, Some(Macro::Defined));
            }
        } else if kind == k.call {
            self.undef(node);
        } else if kind == k.include {
            self.includes += 1;
        } else if k.continues(kind) {
            // A branch outside its chain (a parse error): it may be taken.
            let mark = self.journal.len();
            self.body(node);
            let outcome = self.rewind(mark);
            self.join(&[outcome, Outcome::new()]);
        } else {
            return node.end_position().row > node.start_position().row;
        }
        false
    }

    /// Treat every branch as possible when `#endif` is missing. This happens while typing
    /// and when tree-sitter-c puts an expression's `#endif` in an error node.
    fn chain(&mut self, top: Node<'_>) {
        let end = top
            .child(top.child_count().saturating_sub(1))
            .filter(|e| e.kind_id() == self.kinds.endif && !e.is_missing())
            .map(|endif| endif.start_position().row);
        let before_includes = self.includes;
        let mut possible_includes = before_includes;
        let mut earlier = Tri::False;
        let mut outcomes = Vec::new();
        let mut branch = Some(top);
        while let Some(b) = branch {
            let alternative = b.child_by_field_id(self.kinds.alternative);
            let condition = end.map_or(Tri::Unknown, |_| self.condition(b));
            match end {
                Some(end) if condition.and(earlier.not()) == Tri::False => {
                    let next = alternative.map_or(end, |a| a.start_position().row);
                    self.dim(self.first_line(b), next);
                }
                _ => {
                    let mark = self.journal.len();
                    self.body(b);
                    outcomes.push(self.rewind(mark));
                    possible_includes = possible_includes.max(self.includes);
                    self.includes = before_includes;
                }
            }
            earlier = earlier.or(condition);
            branch = alternative;
        }
        if earlier != Tri::True {
            // One possible outcome takes no branch and leaves the macros unchanged.
            outcomes.push(Outcome::new());
        }
        self.includes = possible_includes;
        self.join(&outcomes);
    }

    /// Unnamed children exclude the condition, macro name and next branch.
    fn body(&mut self, branch: Node<'_>) {
        if self.depth == MAX_DEPTH {
            self.too_deep = true;
            return;
        }
        self.depth += 1;
        let mut cursor = branch.walk();
        let mut more = cursor.goto_first_child();
        while more {
            if cursor.field_id().is_none() {
                let item = cursor.node();
                if self.visit(item) {
                    self.scan(item);
                }
            }
            more = cursor.goto_next_sibling();
        }
        self.depth -= 1;
    }

    fn condition(&self, branch: Node<'_>) -> Tri {
        let k = &self.kinds;
        let kind = branch.kind_id();
        if kind == k.else_ {
            return Tri::True;
        }
        if kind == k.if_ || kind == k.elif {
            return branch
                .child_by_field_id(k.condition)
                .map_or(Tri::Unknown, |c| self.expr(c, 0));
        }
        let defined = branch
            .child_by_field_id(k.name)
            .map_or(Tri::Unknown, |name| self.defined(name));
        let negated = branch
            .child(0)
            .is_some_and(|d| d.kind_id() == k.ifndef || d.kind_id() == k.elifndef);
        if negated { defined.not() } else { defined }
    }

    /// `#if X` can be false even when `defined(X)` is true.
    fn expr(&self, e: Node<'_>, depth: usize) -> Tri {
        if depth == MAX_DEPTH || e.is_missing() || e.has_error() {
            return Tri::Unknown;
        }
        let k = &self.kinds;
        let kind = e.kind_id();
        let inner = || e.named_children(&mut e.walk()).find(|c| !c.is_extra());
        let field = |id| e.child_by_field_id(id);
        let operand = |id| field(id).map_or(Tri::Unknown, |o| self.expr(o, depth + 1));
        if kind == k.number {
            self.number(e)
        } else if kind == k.defined {
            inner().map_or(Tri::Unknown, |name| self.defined(name))
        } else if kind == k.parenthesized {
            inner().map_or(Tri::Unknown, |inner| self.expr(inner, depth + 1))
        } else if kind == k.unary && field(k.operator).is_some_and(|op| op.kind() == "!") {
            operand(k.argument).not()
        } else if kind == k.binary {
            match field(k.operator).map(|op| op.kind()) {
                Some("&&") => operand(k.left).and(operand(k.right)),
                Some("||") => operand(k.left).or(operand(k.right)),
                _ => Tri::Unknown,
            }
        } else if kind == k.identifier && self.macro_of(e) == Some(Macro::Undefined(self.includes)) {
            // An undefined macro reads as 0.
            Tri::False
        } else {
            Tri::Unknown
        }
    }

    fn defined(&self, name: Node<'_>) -> Tri {
        if name.kind_id() != self.kinds.identifier || name.is_missing() {
            return Tri::Unknown;
        }
        match self.macro_of(name) {
            Some(Macro::Defined) => Tri::True,
            Some(Macro::Undefined(includes)) if includes == self.includes => Tri::False,
            _ => Tri::Unknown,
        }
    }

    fn macro_of(&self, name: Node<'_>) -> Option<Macro> {
        self.macros.get(&*self.source(name)).copied()
    }

    fn number(&self, literal: Node<'_>) -> Tri {
        let source = self.source(literal);
        let digits = source.trim_end_matches(['u', 'U', 'l', 'L']);
        let value = if let Some(hex) = digits.strip_prefix("0x").or_else(|| digits.strip_prefix("0X")) {
            u64::from_str_radix(hex, 16)
        } else if let Some(binary) = digits.strip_prefix("0b").or_else(|| digits.strip_prefix("0B")) {
            u64::from_str_radix(binary, 2)
        } else if let Some(octal) = digits.strip_prefix('0').filter(|o| !o.is_empty()) {
            u64::from_str_radix(octal, 8)
        } else {
            digits.parse()
        };
        match value {
            Ok(0) => Tri::False,
            Ok(_) => Tri::True,
            Err(_) => Tri::Unknown,
        }
    }

    /// `#undef NAME` (a `preproc_call`: tree-sitter-c has no rule of its own for it).
    fn undef(&mut self, call: Node<'_>) {
        let k = &self.kinds;
        let is_undef = call
            .child_by_field_id(k.directive)
            .is_some_and(|d| self.source(d).trim_start_matches(['#', ' ', '\t']) == "undef");
        let Some(argument) = call.child_by_field_id(k.argument).filter(|_| is_undef) else {
            return;
        };
        let argument = self.source(argument);
        let name = argument
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .next()
            .unwrap_or_default();
        if !name.is_empty() {
            self.set(name, Some(Macro::Undefined(self.includes)));
        }
    }

    fn first_line(&self, branch: Node<'_>) -> usize {
        let k = &self.kinds;
        let head = branch
            .child_by_field_id(k.condition)
            .or_else(|| branch.child_by_field_id(k.name))
            .or_else(|| branch.child(0))
            .unwrap_or(branch);
        head.end_position().row + 1
    }

    fn dim(&mut self, first: usize, next: usize) {
        if first >= next {
            return;
        }
        let line = |row: usize| self.text.line_range(u32::try_from(row).unwrap_or(u32::MAX));
        self.regions.push(line(first).start..line(next - 1).end);
    }

    fn set(&mut self, name: &str, value: Option<Macro>) {
        let old = match value {
            Some(value) => self.macros.insert(Box::from(name), value),
            None => self.macros.remove(name),
        };
        self.journal.push((Box::from(name), old));
    }

    fn rewind(&mut self, mark: usize) -> Outcome {
        let mut outcome = Outcome::new();
        for (name, _) in &self.journal[mark..] {
            if !outcome.contains_key(name) {
                outcome.insert(name.clone(), self.macros.get(name).copied());
            }
        }
        for (name, old) in self.journal.drain(mark..).rev() {
            match old {
                Some(old) => self.macros.insert(name, old),
                None => self.macros.remove(&name),
            };
        }
        outcome
    }

    /// Keeps a macro's state if all outcomes agree, otherwise marks it unknown. A branch that did
    /// not touch the macro contributes its state from before the chain.
    fn join(&mut self, outcomes: &[Outcome]) {
        let touched: HashSet<&str> = outcomes
            .iter()
            .flat_map(Outcome::keys)
            .map(|name| &**name)
            .collect();
        for name in touched {
            let before = self.macros.get(name).copied();
            let after = outcomes
                .iter()
                .map(|outcome| outcome.get(name).copied().unwrap_or(before))
                .reduce(join)
                .flatten();
            if after != before {
                self.set(name, after);
            }
        }
    }

    fn source(&self, node: Node<'_>) -> Cow<'a, str> {
        self.text
            .get_slice(node.byte_range())
            .map(|slice| slice.to_cow())
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dimmed(source: &str) -> Vec<String> {
        let language = crate::grammar::builtin::language("c").expect("a static grammar");
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&language).expect("the grammar loads");
        let tree = parser.parse(source, None).expect("a tree");
        let text = Text::from(source);
        let regions =
            inactive_regions(tree.root_node(), &text, &[] as &[&str]).expect("C has a preprocessor");
        regions.into_iter().map(|r| source[r].to_owned()).collect()
    }

    #[test]
    fn literal_conditions_decide_their_branches() {
        let source =
            "#if 0\na;\n#endif\n#if 1\nb;\n#else\nc;\n#endif\n#if 0x0\nd;\n#elif 1L\ne;\n#else\nf;\n#endif\n";
        assert_eq!(dimmed(source), ["a;", "c;", "d;", "f;"]);
        for (source, inactive) in [
            ("#if 0 && \\\n    defined(A)\nx;\n#endif\n", "x;"),
            ("#if 0 /* off:\n   reason */\nx;\n#endif\n", "   reason */\nx;"),
            ("#if 0\r\na;\r\nb;\r\n#endif\r\n", "a;\r\nb;"),
        ] {
            assert_eq!(dimmed(source), [inactive], "{source}");
        }
    }

    #[test]
    fn what_it_cannot_decide_stays_undimmed() {
        let source = "#ifdef UNKNOWN\na;\n#else\nb;\n#endif\n#if FOO > 2\nc;\n#endif\n\
                      #define V 0\n#if V\nd;\n#endif\n#if defined(A) && UNKNOWN\ne;\n#endif\n\
                      #if __has_include(<x.h>)\nf;\n#endif\n";
        assert!(dimmed(source).is_empty(), "{:?}", dimmed(source));
    }

    #[test]
    fn a_deep_condition_is_unknown_and_later_conditions_still_work() {
        let condition = "defined(A) || ".repeat(10_000);
        let source = format!("#undef A\n#if {condition}0\nint a;\n#endif\n#if 0\nint b;\n#endif\n");
        assert_eq!(dimmed(&source), ["int b;"]);
    }

    #[test]
    fn deeply_nested_branches_cannot_leave_stale_defines() {
        let source = format!(
            "#undef A\n{}#define A\n{}#ifdef A\nint live;\n#else\nint dead;\n#endif\n",
            "#if 1\n".repeat(5_000),
            "#endif\n".repeat(5_000)
        );
        assert!(dimmed(&source).is_empty());
    }

    #[test]
    fn a_define_in_a_branch_counts_as_far_as_the_branch_is_known() {
        let source = "#ifdef UNKNOWN\n#define M\n#ifdef M\nseen;\n#else\nunseen;\n#endif\n#endif\n\
                      #ifdef M\nafter;\n#else\nnot_after;\n#endif\n";
        assert_eq!(
            dimmed(source),
            ["unseen;"],
            "after the branch, M may or may not be defined"
        );
        let skipped = "#if 0\n#define M\n#endif\n#ifdef M\na;\n#else\nb;\n#endif\n";
        assert_eq!(dimmed(skipped), ["#define M"], "a dimmed define defines nothing");
        let taken = "#if 1\n#define M\n#endif\n#ifdef M\na;\n#else\nb;\n#endif\n";
        assert_eq!(dimmed(taken), ["b;"]);
        let both = "#ifdef X\n#define M\n#else\n#define M 2\n#endif\n#ifndef M\na;\n#endif\n";
        assert_eq!(dimmed(both), ["a;"], "every branch defines it");
    }

    #[test]
    fn a_conditional_being_typed_dims_none_of_its_own_lines() {
        let source = "#if 0\na;\n#endif\n#if 0\nb;\n#if 0\nc;\n#endif\n";
        assert_eq!(dimmed(source), ["a;", "c;"], "the #if being typed");
        let above_the_example =
            "#if 0\n#define HELLO\n#ifdef HELLO\nint x = 10;\n#else\nint x = 20;\n#endif\n";
        assert_eq!(
            dimmed(above_the_example),
            ["int x = 20;"],
            "the chains inside it keep their regions"
        );
    }

    #[test]
    fn includes_affect_only_possible_paths_and_conditions_skip_comments() {
        let source = "#undef A\n#if MAYBE\n#include \"x.h\"\n#elif defined(A)\nno;\n#endif\n#ifdef A\nmaybe;\n#endif\n";
        assert_eq!(dimmed(source), ["no;"]);
        assert_eq!(dimmed("#if (/* note */ 0)\nno;\n#endif\n"), ["no;"]);
        assert_eq!(
            dimmed("#undef A\n#if defined(/* note */ A)\nno;\n#endif\n"),
            ["no;"]
        );
    }
}
