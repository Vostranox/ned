// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! LSP snippet syntax. Invalid elements stay literal. Transforms mirror the original text unchanged.

use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::Arc;

use ned_core::edit::MAX_REPEATED;
use ned_text::Eol;

/// Deeper defaults leave the snippet as plain text.
const MAX_NESTING: usize = 32;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Stop {
    /// First placeholder or choice, falling back to the first reference.
    pub field: Range<usize>,
    /// Position in the source, to order fields that expand to the same empty range.
    pub field_order: usize,
    /// A mirror can precede its field. `mirror_order` and `mirror_parents` follow this list.
    pub mirrors: Vec<Range<usize>>,
    pub mirror_order: Vec<usize>,
    /// Editing an enclosing field drops the mirrors inside its default.
    pub mirror_parents: Vec<Option<u32>>,
    pub choices: Vec<Arc<str>>,
    /// Keep the server's indentation when a later choice adds lines.
    pub verbatim_choices: bool,
    /// The stop whose field holds this one (`${1:a ${2:b}}`): editing that field drops this one.
    pub parent: Option<u32>,
}

/// Stop ranges and the exit are byte offsets in the expanded text.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Template {
    pub text: String,
    pub stops: BTreeMap<u32, Stop>,
    /// Where `$0` is, the end of the text when the body has none.
    pub exit: usize,
    /// Source order of the field or mirror starting immediately after `$0`.
    pub exit_before: Option<usize>,
}

impl Template {
    /// Count indentation and missing CR bytes before allocating the expansion.
    pub(super) fn indented_len(&self, indent_bytes: usize, eol: Eol) -> usize {
        if indent_bytes == 0 && eol != Eol::CrLf {
            return self.text.len();
        }
        let lines = self.text.matches('\n').count();
        let extra = if eol == Eol::CrLf {
            lines - self.text.matches("\r\n").count()
        } else {
            0
        };
        self.text
            .len()
            .saturating_add(extra)
            .saturating_add(indent_bytes.saturating_mul(lines))
    }

    #[must_use]
    pub fn indented(self, indent: &str, eol: Eol) -> Template {
        let len = self.indented_len(indent.len(), eol);
        if len == self.text.len() {
            return self;
        }
        // A variable such as the selected text can already contain CRLF.
        // Record the cumulative shift at each original line start.
        let mut offsets = vec![(0, 0)];
        let mut text = String::with_capacity(len);
        let mut start = 0;
        for (at, _) in self.text.match_indices('\n') {
            let line = &self.text[start..at];
            text.push_str(line);
            if eol == Eol::CrLf && !line.ends_with('\r') {
                text.push('\r');
            }
            text.push('\n');
            text.push_str(indent);
            start = at + 1;
            offsets.push((start, text.len() - start));
        }
        text.push_str(&self.text[start..]);
        let shift = |p: usize| p + offsets[offsets.partition_point(|&(at, _)| at <= p) - 1].1;
        let shifted = |r: &Range<usize>| shift(r.start)..shift(r.end);
        let stops = self
            .stops
            .into_iter()
            .map(|(n, stop)| {
                let field = shifted(&stop.field);
                let mirrors = stop.mirrors.iter().map(shifted).collect();
                (
                    n,
                    Stop {
                        field,
                        mirrors,
                        ..stop
                    },
                )
            })
            .collect();
        Template {
            text,
            stops,
            exit: shift(self.exit),
            exit_before: self.exit_before,
        }
    }
}

struct Occurrence {
    stop: u32,
    order: usize,
    range: Range<usize>,
    /// A placeholder or choice holds the stops from this index up to its own.
    /// A bare reference has no default.
    default_from: Option<usize>,
    choices: Vec<Arc<str>>,
    parent: Option<u32>,
}

fn references(stops: &[Occurrence]) -> impl Iterator<Item = &Occurrence> {
    stops.iter().filter(|o| o.default_from.is_none())
}

#[derive(Clone, Copy)]
struct Exit {
    at: usize,
    /// Number of preceding occurrences, for shifting past filled mirrors.
    before: usize,
    order: usize,
}

#[derive(Clone, Copy)]
struct Saved {
    out: usize,
    occurrences: usize,
    exit: Option<Exit>,
}

struct Parser<'a> {
    chars: Vec<char>,
    /// With a multiline selection, indent only new lines from the snippet.
    indent: &'a str,
    at: usize,
    depth: usize,
    too_deep: bool,
    /// Colons of defaults still open at the end, innermost first.
    unclosed: Vec<usize>,
    out: String,
    occurrences: Vec<Occurrence>,
    exit: Option<Exit>,
    variable: &'a dyn Fn(&str) -> Option<String>,
}

/// Unknown variables insert their default, or their name if there is none.
/// An empty value also leaves an explicit default in place.
pub fn parse(body: &str, variable: &dyn Fn(&str) -> Option<String>) -> Template {
    parse_indented(body, variable, "")
}

pub(super) fn parse_indented(
    body: &str,
    variable: &dyn Fn(&str) -> Option<String>,
    indent: &str,
) -> Template {
    let mut p = Parser {
        chars: body.chars().collect(),
        indent,
        at: 0,
        depth: 0,
        too_deep: false,
        unclosed: Vec::new(),
        out: String::with_capacity(body.len()),
        occurrences: Vec::new(),
        exit: None,
        variable,
    };
    p.any_until(None);
    if !p.too_deep {
        let fields = p.fields();
        if fields.len() == p.occurrences.len() || p.fill_mirrors(&fields).is_some() {
            return p.finish(fields);
        }
    }
    Template {
        text: body.to_owned(),
        exit: body.len(),
        ..Template::default()
    }
    .indented(indent, Eol::Lf)
}

impl Parser<'_> {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.at).copied()
    }

    fn peek_at(&self, offset: usize) -> Option<char> {
        self.chars.get(self.at + offset).copied()
    }

    fn push_literal(&mut self, c: char) {
        self.out.push(c);
        if c == '\n' {
            self.out.push_str(self.indent);
        }
    }

    fn any_until(&mut self, parent: Option<u32>) {
        let pending = self.unclosed.len();
        while let Some(c) = self.peek() {
            match c {
                '}' if self.depth > 0 => return,
                '\\' if matches!(self.peek_at(1), Some('$' | '}' | '\\')) => {
                    self.out.push(self.chars[self.at + 1]);
                    self.at += 2;
                }
                '$' if self.element(parent) => {}
                // An unclosed default leaves every outer default open too. Only the
                // top level reads that text again, skipping the failed openings.
                '$' if self.too_deep || (self.depth > 0 && self.unclosed.len() > pending) => return,
                _ => {
                    self.push_literal(c);
                    self.at += 1;
                }
            }
        }
    }

    fn read_default(&mut self, parent: Option<u32>) -> bool {
        let colon = self.at;
        if self.unclosed.last() == Some(&colon) {
            self.unclosed.pop();
            return false;
        }
        if self.depth == MAX_NESTING {
            self.too_deep = true;
            return false;
        }
        self.at += 1;
        self.depth += 1;
        self.any_until(parent);
        self.depth -= 1;
        if self.peek() != Some('}') {
            if self.depth > 0 {
                self.unclosed.push(colon);
            }
            return false;
        }
        self.at += 1;
        true
    }

    fn element(&mut self, parent: Option<u32>) -> bool {
        let start = self.at;
        self.at += 1;
        let read = match self.peek() {
            Some(c) if c.is_ascii_digit() => {
                let n = self.number();
                self.mirror(n, parent);
                true
            }
            Some(c) if c == '_' || c.is_ascii_alphabetic() => {
                let name = self.name();
                self.insert_variable(&name);
                true
            }
            Some('{') => {
                self.at += 1;
                self.braced(parent)
            }
            _ => false,
        };
        if !read {
            self.at = start;
        }
        read
    }

    fn braced(&mut self, parent: Option<u32>) -> bool {
        let saved = self.save();
        let ok = match self.peek() {
            Some(c) if c.is_ascii_digit() => {
                let n = self.number();
                self.braced_stop(n, parent)
            }
            Some(c) if c == '_' || c.is_ascii_alphabetic() => {
                let name = self.name();
                self.braced_variable(&name, parent)
            }
            _ => false,
        };
        if !ok {
            self.restore(saved);
        }
        ok
    }

    fn save(&self) -> Saved {
        Saved {
            out: self.out.len(),
            occurrences: self.occurrences.len(),
            exit: self.exit,
        }
    }

    fn restore(&mut self, saved: Saved) {
        self.out.truncate(saved.out);
        self.occurrences.truncate(saved.occurrences);
        self.exit = saved.exit;
    }

    fn braced_stop(&mut self, n: u32, parent: Option<u32>) -> bool {
        let start = self.out.len();
        let order = self.at;
        let default_from = self.occurrences.len();
        match self.peek() {
            Some('}') => {
                self.at += 1;
                self.mirror(n, parent);
                true
            }
            Some(':') => {
                // `$0` cannot hold other stops.
                if !self.read_default(Some(n).filter(|&n| n != 0).or(parent)) {
                    return false;
                }
                let end = self.out.len();
                self.stop(n, order, start..end, Some(default_from), Vec::new(), parent);
                true
            }
            Some('|') => {
                self.at += 1;
                let Some(choices) = self.choices() else {
                    return false;
                };
                let first = choices.first().map_or("", |c| &**c);
                for c in first.chars() {
                    self.push_literal(c);
                }
                let end = self.out.len();
                self.stop(n, order, start..end, Some(default_from), choices, parent);
                true
            }
            Some('/') => {
                self.at += 1;
                if !self.skip_transform() {
                    return false;
                }
                self.mirror(n, parent);
                true
            }
            _ => false,
        }
    }

    fn braced_variable(&mut self, name: &str, parent: Option<u32>) -> bool {
        match self.peek() {
            Some('}') => {
                self.at += 1;
                self.insert_variable(name);
                true
            }
            Some(':') => {
                let saved = self.save();
                if !self.read_default(parent) {
                    return false;
                }
                if let Some(value) = (self.variable)(name).filter(|v| !v.is_empty()) {
                    // The value replaces the default, whose stops and `$0` go with it.
                    self.restore(saved);
                    self.out.push_str(&value);
                }
                true
            }
            Some('/') => {
                self.at += 1;
                if !self.skip_transform() {
                    return false;
                }
                self.insert_variable(name);
                true
            }
            _ => false,
        }
    }

    fn insert_variable(&mut self, name: &str) {
        let value = (self.variable)(name);
        self.out.push_str(value.as_deref().unwrap_or(name));
    }

    fn choices(&mut self) -> Option<Vec<Arc<str>>> {
        let mut choices = Vec::new();
        let mut value = String::new();
        loop {
            match self.peek()? {
                '\\' if matches!(self.peek_at(1), Some('$' | '}' | '\\' | ',' | '|')) => {
                    value.push(self.chars[self.at + 1]);
                    self.at += 2;
                }
                ',' => {
                    choices.push(Arc::from(std::mem::take(&mut value)));
                    self.at += 1;
                }
                '|' if self.peek_at(1) == Some('}') => {
                    choices.push(Arc::from(value));
                    self.at += 2;
                    return Some(choices);
                }
                c => {
                    value.push(c);
                    self.at += 1;
                }
            }
        }
    }

    /// The format in `${1/regex/format/options}` can contain nested braces and slashes.
    fn skip_transform(&mut self) -> bool {
        let mut slashes = 0;
        let mut depth = 0;
        while let Some(c) = self.peek() {
            self.at += 1;
            match c {
                '\\' => self.at += 1,
                '{' if slashes == 1 => depth += 1,
                '}' if depth > 0 => depth -= 1,
                '/' if depth == 0 => slashes += 1,
                '}' if slashes >= 2 => return true,
                _ => {}
            }
        }
        false
    }

    fn number(&mut self) -> u32 {
        let mut n: u32 = 0;
        while let Some(d) = self.peek().and_then(|c| c.to_digit(10)) {
            n = n.saturating_mul(10).saturating_add(d);
            self.at += 1;
        }
        n
    }

    fn name(&mut self) -> String {
        let mut name = String::new();
        while let Some(c) = self.peek().filter(|c| *c == '_' || c.is_ascii_alphanumeric()) {
            name.push(c);
            self.at += 1;
        }
        name
    }

    /// Leave a gap until all fields are known and unused variable defaults have been dropped.
    fn mirror(&mut self, n: u32, parent: Option<u32>) {
        let at = self.out.len();
        self.stop(n, self.at, at..at, None, Vec::new(), parent);
    }

    fn stop(
        &mut self,
        n: u32,
        order: usize,
        range: Range<usize>,
        default_from: Option<usize>,
        choices: Vec<Arc<str>>,
        parent: Option<u32>,
    ) {
        if n == 0 {
            let before = default_from.unwrap_or(self.occurrences.len());
            self.exit.get_or_insert(Exit {
                at: range.start,
                before,
                order,
            });
            return;
        }
        self.occurrences.push(Occurrence {
            stop: n,
            order,
            range,
            default_from,
            choices,
            parent,
        });
    }

    fn fields(&self) -> BTreeMap<u32, usize> {
        let mut fields = BTreeMap::new();
        for (i, o) in self.occurrences.iter().enumerate() {
            let first = fields.entry(o.stop).or_insert(i);
            if o.default_from.is_some() && self.occurrences[*first].default_from.is_none() {
                *first = i;
            }
        }
        fields
    }

    /// A placeholder follows its children in `occurrences`. Copies inside its default
    /// shift only its end. Earlier copies shift both ends.
    fn fill_mirrors(&mut self, fields: &BTreeMap<u32, usize>) -> Option<()> {
        let mut text = String::with_capacity(self.out.len());
        let mut values = BTreeMap::new();
        let mut left = MAX_REPEATED;
        let mut shift = Vec::with_capacity(self.occurrences.len() + 1);
        let mut from = 0;
        shift.push(0);
        for o in &self.occurrences {
            if o.default_from.is_none() {
                text.push_str(&self.out[from..o.range.start]);
                from = o.range.end;
                self.copy_field(o.stop, fields, &mut values, &mut text, &mut left, 0)?;
            }
            shift.push(text.len() - from);
        }
        text.push_str(&self.out[from..]);
        self.out = text;
        for (i, o) in self.occurrences.iter_mut().enumerate() {
            o.range.start += shift[o.default_from.unwrap_or(i)];
            o.range.end += shift[i + 1];
        }
        if let Some(exit) = &mut self.exit {
            exit.at += shift[exit.before];
        }
        Some(())
    }

    /// Charge literal bytes and nested copies against the same limit before writing them.
    fn copy_field(
        &self,
        n: u32,
        fields: &BTreeMap<u32, usize>,
        values: &mut BTreeMap<u32, Range<usize>>,
        text: &mut String,
        left: &mut usize,
        depth: usize,
    ) -> Option<()> {
        if let Some(value) = values.get(&n) {
            *left = left.checked_sub(value.len())?;
            text.extend_from_within(value.clone());
            return Some(());
        }
        let i = fields[&n];
        let field = &self.occurrences[i];
        let Some(start) = field.default_from else {
            return Some(());
        };
        if depth == MAX_NESTING {
            return None;
        }
        *left = left.checked_sub(field.range.len())?;
        let at = text.len();
        // A reference back to a field being filled sees an empty value.
        values.insert(n, at..at);
        let mut from = field.range.start;
        for inner in references(&self.occurrences[start..i]) {
            text.push_str(&self.out[from..inner.range.start]);
            self.copy_field(inner.stop, fields, values, text, left, depth + 1)?;
            from = inner.range.end;
        }
        text.push_str(&self.out[from..field.range.end]);
        values.insert(n, at..text.len());
        Some(())
    }

    fn finish(self, fields: BTreeMap<u32, usize>) -> Template {
        let Parser {
            out,
            occurrences,
            exit,
            ..
        } = self;
        let mut stops: BTreeMap<u32, Stop> = BTreeMap::new();
        for (i, o) in occurrences.iter().enumerate() {
            let stop = stops.entry(o.stop).or_default();
            if fields.get(&o.stop) == Some(&i) {
                stop.field = o.range.clone();
                stop.field_order = o.order;
                stop.choices.clone_from(&o.choices);
                stop.parent = o.parent;
            } else {
                stop.mirrors.push(o.range.clone());
                stop.mirror_order.push(o.order);
                stop.mirror_parents.push(o.parent);
            }
        }
        // Several empty parts can share the exit offset. An enclosing
        // placeholder is recorded after its children but starts before them.
        let exit_before = exit.and_then(|exit| {
            occurrences[exit.before..]
                .iter()
                .filter(|o| o.range.start == exit.at && o.order > exit.order)
                .map(|o| o.order)
                .min()
        });
        Template {
            exit: exit.map_or(out.len(), |exit| exit.at),
            exit_before,
            text: out,
            stops,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(body: &str) -> Template {
        parse(body, &|_| None)
    }

    fn texts(t: &Template) -> Vec<(u32, &str, Vec<&str>)> {
        t.stops
            .iter()
            .map(|(n, s)| {
                let mirrors = s.mirrors.iter().map(|m| &t.text[m.clone()]).collect();
                (*n, &t.text[s.field.clone()], mirrors)
            })
            .collect()
    }

    #[test]
    fn choices_nesting_and_escapes() {
        let t = plain("${1|one,t\\,wo|} \\$1 ${2:a ${3:b}}\\}");
        assert_eq!(t.text, "one $1 a b}");
        assert_eq!(t.stops[&1].choices, [Arc::from("one"), Arc::from("t,wo")]);
        assert_eq!(texts(&t)[1..], [(2, "a b", vec![]), (3, "b", vec![])]);
        assert_eq!(t.stops[&3].parent, Some(2));
        assert_eq!(t.stops[&2].parent, None);
    }

    #[test]
    fn mirrors_include_the_mirrors_in_their_defaults() {
        let t = plain("${1:${2:x}+$2} = $1");
        assert_eq!(t.text, "x+x = x+x");
        assert_eq!(texts(&t), [(1, "x+x", vec!["x+x"]), (2, "x", vec!["x"])]);
        assert_eq!(plain("$1 ${1:$2} ${2:$3} ${3:ü}").text, "ü ü ü ü");
        assert_eq!(plain("${1:$2}${2:$1}").text, "");
    }

    #[test]
    fn discarded_defaults_are_never_expanded_again() {
        let calls = std::cell::Cell::new(0);
        let t = parse("${1:ü}${2:$1$1}$2$0${TM_FILENAME:$2$2$2$0}", &|_| {
            calls.set(calls.get() + 1);
            Some("file".to_owned())
        });
        assert_eq!(calls.get(), 1);
        assert_eq!(t.text, "üüüüüfile");
        assert_eq!(t.exit, "üüüüü".len());
        assert_eq!(texts(&t), [(1, "ü", vec!["ü", "ü"]), (2, "üü", vec!["üü"])]);
    }

    #[test]
    fn variables_and_transforms() {
        assert_eq!(plain("${1:x} ${1/(.*)/${1:/upcase}/g}!").text, "x x!");
        let t = parse("$TM_FILENAME ${FOO:dflt} ${UNKNOWN} ${1/a/b/g} ${1:x}", &|name| {
            (name == "TM_FILENAME").then(|| "main.c".to_owned())
        });
        assert_eq!(t.text, "main.c dflt UNKNOWN x x");
        assert_eq!(texts(&t), [(1, "x", vec!["x"])]);
    }

    #[test]
    fn unclosed_defaults_keep_valid_inner_fields_without_repeated_expansion() {
        let calls = std::cell::Cell::new(0);
        let open = "${1:${VAR:".repeat(8);
        let body = format!("{open}${{2:ü}} $NAME $2");
        let t = parse(&body, &|_| {
            calls.set(calls.get() + 1);
            Some("value".to_owned())
        });
        assert_eq!(t.text, format!("{open}ü value ü"));
        assert_eq!(texts(&t), [(2, "ü", vec!["ü"])]);
        assert_eq!(t.stops[&2].parent, None);
        assert!(calls.get() <= 2, "at most one retry for an unclosed default");

        let t = plain("${1:a ${2:b $ c} ${3:x");
        assert_eq!(t.text, "${1:a b $ c ${3:x");
        assert_eq!(texts(&t), [(2, "b $ c", vec![])]);
    }

    #[test]
    fn deeply_nested_defaults_stay_as_written() {
        for opening in ["${1:", "${VAR:"] {
            let nested = format!("{}x{}", opening.repeat(MAX_NESTING), "}".repeat(MAX_NESTING));
            assert_eq!(plain(&nested).text, "x");
            let body = format!("{}x{}", opening.repeat(20_000), "}".repeat(20_000));
            let t = plain(&body);
            assert_eq!(t.text, body);
            assert_eq!(t.exit, body.len());
            assert!(t.stops.is_empty());
        }
    }

    #[test]
    fn every_range_lies_on_a_character_boundary() {
        for body in ["${1:€€$0", "${V:€$0}é", "${1:€ ${2:é$0", "€${1:ü}$0"] {
            let t = parse(body, &|name| (name == "V").then(|| "ü".to_owned()));
            let ranges = t
                .stops
                .values()
                .flat_map(|s| std::iter::once(&s.field).chain(&s.mirrors));
            for r in ranges {
                assert!(
                    t.text.is_char_boundary(r.start) && t.text.is_char_boundary(r.end),
                    "{body}"
                );
            }
            assert!(
                t.text.is_char_boundary(t.exit),
                "{body}: exit {} in {:?}",
                t.exit,
                t.text
            );
        }
    }
}
