// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Case changes can alter the byte length of a word. Capitalization uses Unicode title case.

use std::ops::Range;
use std::sync::Arc;

use ned_base::Pos;
use ned_core::command::{Args, CmdError, CmdResult, Invocation};
use ned_core::cx::Cx;
use ned_core::option::{OptType, OptValue, opt};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::select::{SelCx, ops, run_each};
use ned_core::value::Value;
use ned_lang::syntax::{Class, SyntaxTable};
use ned_text::{Assoc, ChangeSet, Selection, SelectionSet};

use crate::cursors::symbol_at;
use crate::delete::Floor;
use crate::insert::edit_error;
use crate::motion::{TextSyntax, next_cluster, text_syntax};
use crate::words::{Edge, Kind, WordScan};

/// The title case of `c` where it is not its upper case (Unicode's SpecialCasing and the digraphs of
/// UnicodeData), else `None`.
fn special_title(c: char) -> Option<&'static str> {
    Some(match c {
        'ß' => "Ss",
        'ﬀ' => "Ff",
        'ﬁ' => "Fi",
        'ﬂ' => "Fl",
        'ﬃ' => "Ffi",
        'ﬄ' => "Ffl",
        'ﬅ' | 'ﬆ' => "St",
        'և' => "Եւ",
        'ﬓ' => "Մն",
        'ﬔ' => "Մե",
        'ﬕ' => "Մի",
        'ﬖ' => "Վն",
        'ﬗ' => "Մխ",
        'Ǆ' | 'ǅ' | 'ǆ' => "ǅ",
        'Ǉ' | 'ǈ' | 'ǉ' => "ǈ",
        'Ǌ' | 'ǋ' | 'ǌ' => "ǋ",
        'Ǳ' | 'ǲ' | 'ǳ' => "ǲ",
        _ => return None,
    })
}

fn capitalized(syntax: &TextSyntax, range: Range<Pos>, text: &str) -> String {
    let scan = WordScan::new(syntax, Kind::Word);
    let mut out = String::with_capacity(range.len());
    let mut previous = None;
    let mut at = range.start;
    while at < range.end {
        let Some(c) = scan.chars.at(at) else { break };
        let next = next_cluster(&scan.chars, at).min(range.end);
        if scan.in_run(at) {
            if previous.is_none_or(|left| scan.boundary(left, c, at, Edge::Start)) {
                match special_title(c) {
                    Some(title) => out.push_str(title),
                    None => out.extend(c.to_uppercase()),
                }
            } else {
                out.extend(c.to_lowercase());
            }
            // Preserve the rest of the grapheme (combining marks, variation selectors).
            let tail = at + c.len_utf8();
            if tail < next {
                out.push_str(&text[tail - range.start..next - range.start]);
            }
        } else {
            out.push_str(&text[at - range.start..next - range.start]);
        }
        previous = Some(c);
        at = next;
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Change {
    Up,
    Down,
    Capitalize,
}

enum CaseTarget {
    Convert(Selection),
    Unchanged { advance: bool },
    Blocked(CmdError),
}

impl Change {
    fn apply(self, syntax: &TextSyntax, range: Range<Pos>) -> Option<String> {
        let original = syntax.text.slice(range.clone()).to_cow();
        let new = match self {
            Change::Up => original.to_uppercase(),
            Change::Down => original.to_lowercase(),
            Change::Capitalize => capitalized(syntax, range, &original),
        };
        (new.as_str() != original.as_ref()).then_some(new)
    }

    fn replace(
        self,
        s: &mut SelCx<'_, '_>,
        range: Range<Pos>,
        targets: &mut [CaseTarget],
    ) -> Result<bool, CmdError> {
        let syntax = text_syntax(s).ok_or_else(ned_core::edit::prepared::changed)?;
        // Marks within a shared replacement follow their own word offsets.
        // Leave marks elsewhere to run_each, which also sees other groups' edits.
        for target in &mut *targets {
            if let CaseTarget::Convert(sel) = target {
                sel.mark = sel.mark.filter(|p| (range.start..=range.end).contains(p));
            }
        }
        let Some(new) = self.apply(&syntax, range.clone()) else {
            return Ok(false);
        };
        // Shorter counts can end inside the merged replacement. The converted
        // prefix gives the new byte position even when a character expands.
        let map = |p| {
            if p == range.end {
                range.start + new.len()
            } else if p == range.start {
                p
            } else {
                self.apply(&syntax, range.start..p)
                    .map_or(p, |s| range.start + s.len())
            }
        };
        for target in targets {
            if let CaseTarget::Convert(sel) = target {
                sel.head = map(sel.head);
                sel.mark = sel.mark.map(map);
            }
        }
        drop(syntax);
        s.replace(range, &new).map_err(edit_error)?;
        Ok(true)
    }
}

#[derive(Clone, Copy)]
enum Scope {
    Words,
    Region,
    RegionOrWords,
}

/// A rectangle is one edit. Check all rows before changing any text or replacing the corners.
fn change_block(cx: &mut Cx<'_>, inv: &Invocation, change: Change, mut rows: SelectionSet) -> CmdResult {
    let syntax = TextSyntax::of(cx.editor(), inv.buffer).ok_or_else(ned_core::edit::prepared::changed)?;
    let mut edits = ChangeSet::builder(syntax.text.len());
    let mut nonempty = false;
    for row in rows.as_slice() {
        inv.cancel.check()?;
        let range = ops::region_or_mark(row)?;
        nonempty |= !range.is_empty();
        if let Some(new) = change.apply(&syntax, range.clone()) {
            edits.replace(range, &new);
        }
    }
    drop(syntax);
    let edits = edits.build();
    if !edits.is_empty() {
        cx.edit(inv.buffer)
            .and_then(|mut tx| tx.apply_user_changes(&edits))
            .map_err(edit_error)?;
    }
    rows.update(|_, row| {
        let reversed = row.mark.is_some_and(|mark| mark > row.head);
        let (head, mark) = if reversed {
            (Assoc::Before, Assoc::After)
        } else {
            (Assoc::After, Assoc::Before)
        };
        row.head = edits.map(row.head, head);
        row.mark = row.mark.map(|p| edits.map(p, mark));
    });
    let ed = cx.editor();
    ed.flush(inv.buffer);
    ed.views[inv.view].sels = rows;
    if nonempty {
        ops::deactivate(ed, inv.view);
    }
    Ok(())
}

struct CaseGroup {
    first: usize,
    last: usize,
    range: Range<Pos>,
}

/// Resolve word counts before any cursor can be moved by another cursor's replacement.
/// Overlapping words are capitalized as one run, even when point is inside a word.
fn word_targets(
    cx: &mut Cx<'_>,
    inv: &Invocation,
    scope: Scope,
    change: Change,
) -> Result<(Vec<CaseTarget>, Vec<CaseGroup>), CmdError> {
    let ed = cx.editor();
    let b = ned_core::view::flushed_buffer_of(ed, inv.view)?;
    let count = ed.views[inv.view].sels.len();
    let guarded = count > 1 && ed.buffers.get(b).is_some_and(|buf| buf.spans().has_guards());
    let syntax = TextSyntax::of(ed, b).ok_or_else(ned_core::edit::prepared::changed)?;
    let floor = Floor::of(ed, inv.view);
    let n = inv.prefix.numeric();
    let mut targets = Vec::with_capacity(count);
    let mut groups: Vec<CaseGroup> = Vec::new();
    for i in 0..count {
        inv.cancel.check()?;
        let sels = &ed.views[inv.view].sels;
        let sel = &sels.as_slice()[i];
        let region = match scope {
            Scope::RegionOrWords => ops::active_region(sels, sel),
            _ => None,
        };
        let advance = n > 0 && region.is_none();
        let (mut range, target) = if let Some(range) = region {
            (range, *sel)
        } else {
            let to = floor.raise(syntax.forward_word(sel.head, n));
            (
                sel.head.min(to)..sel.head.max(to),
                Selection {
                    head: sel.head.max(to),
                    ..*sel
                },
            )
        };
        // A protected prefix must not prevent another cursor from changing a
        // writable suffix. Remember the refusal before that suffix can change size.
        if guarded
            && !range.is_empty()
            && let Err(err) = ned_core::edit::readonly::check(ed, b, &range)
        {
            targets.push(if change.apply(&syntax, range).is_some() {
                CaseTarget::Blocked(edit_error(err))
            } else {
                CaseTarget::Unchanged { advance }
            });
            continue;
        }
        targets.push(CaseTarget::Convert(target));
        // A backward word count may reach past several shorter active regions.
        let mut first = i;
        while let Some(previous) = groups.last()
            && previous.range.end > range.start
            && previous.range.start < range.end
        {
            first = previous.first;
            range.start = range.start.min(previous.range.start);
            range.end = range.end.max(previous.range.end);
            groups.pop();
        }
        groups.push(CaseGroup {
            first,
            last: i,
            range,
        });
    }
    Ok((targets, groups))
}

/// `Region` uses even an inactive mark. `RegionOrWords` requires an active, nonempty region.
fn change_case(cx: &mut Cx<'_>, inv: &Invocation, change: Change, scope: Scope) -> CmdResult {
    if !matches!(scope, Scope::Words)
        && let Some(rows) = ops::block_selections(cx.editor(), inv)?
    {
        return change_block(cx, inv, change, rows);
    }
    let (mut targets, mut groups) = match scope {
        Scope::Region => (Vec::new(), Vec::new()),
        _ => word_targets(cx, inv, scope, change)?,
    };
    let active = if matches!(scope, Scope::Words) {
        ops::SuspendedRegion::for_heads(cx, inv)?
    } else {
        None
    };
    let mut owner = None;
    let mut nonempty = false;
    let result = run_each(cx, inv, |s| {
        let mut sel = CaseTarget::Convert(s.selection());
        let i = s.index();
        // Inactive marks can be anywhere, so explicit region commands keep
        // using the live selection. Word groups are visited right to left.
        let group = match scope {
            Scope::Region => Some((
                ops::region_or_mark(&s.selection())?,
                std::slice::from_mut(&mut sel),
            )),
            _ => groups
                .pop_if(|g| g.last == i)
                .map(|g| (g.range, &mut targets[g.first..=i])),
        };
        if let Some((range, members)) = group {
            owner = Some(i);
            if !change.replace(s, range.clone(), members)? {
                owner = None;
            }
            nonempty |= !range.is_empty();
        }
        let target = match targets.get(i).unwrap_or(&sel) {
            CaseTarget::Blocked(err) => return Err(err.clone()),
            CaseTarget::Unchanged { advance } => {
                // No write is needed. A writable suffix may have changed byte length.
                if *advance && let Some(syntax) = text_syntax(s) {
                    s.set_head(syntax.forward_word(s.selection().head, inv.prefix.numeric()));
                }
                nonempty = true;
                return Ok(());
            }
            CaseTarget::Convert(target) => target,
        };
        if owner.is_some_and(|index| index != i && Some(index) != s.last_edit_index()) {
            return Err(CmdError::user(ned_core::select::each::OVERLAP));
        }
        s.set_head(target.head);
        if target.mark.is_some() {
            s.set_mark(target.mark);
        }
        Ok(())
    });
    // The post-edit hook deactivates only after a commit. Equal text skips the commit.
    if nonempty && result.is_ok() {
        ops::deactivate(cx.editor(), inv.view);
    } else if let Some(saved) = active {
        saved.restore(cx.editor(), inv.view);
    }
    result
}

fn upcase_dwim(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    change_case(cx, inv, Change::Up, Scope::RegionOrWords)
}

fn downcase_dwim(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    change_case(cx, inv, Change::Down, Scope::RegionOrWords)
}

fn capitalize_dwim(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    change_case(cx, inv, Change::Capitalize, Scope::RegionOrWords)
}

ned_core::declare_options! {
    /// The forms `case.inflection_all_cycle` turns a symbol through, in order.
    /// The forms are `snake` (`foo_bar`), `upper_snake` (`FOO_BAR`), `pascal` (`FooBar`),
    /// `camel` (`fooBar`), `kebab` (`foo-bar`) and `capital_snake` (`Foo_Bar`); the default
    /// is all of them, and `{ "snake", "upper_snake", "pascal" }` a shorter cycle.
    /// Where `-` is punctuation (Rust, C) the cycle passes over `kebab`. Set in
    /// `init.lua` as `ned.option.set("case.inflection_forms", { "snake", "upper_snake", "pascal" })` or in
    /// `settings.toml` as `inflection_forms = ["snake", "upper_snake", "pascal"]` under `[case]`.
    /// `\[case.inflection_cycle]` uses a separate cycle between `snake_case` and `PascalCase`.
    /// To use the configured forms, put `ned.keymap.set("global", "C-M-i", "case.inflection_all_cycle")`
    /// in `init.lua`.
    pub INFLECTION_FORMS: Vec<Inflection> = "case.inflection_forms", default Inflection::ALL.to_vec(),
        scopes GLOBAL | MODE | BUFFER;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Inflection {
    Snake,
    UpperSnake,
    Pascal,
    Camel,
    Kebab,
    CapitalSnake,
}

impl Inflection {
    pub const ALL: [Inflection; 6] = [
        Inflection::Snake,
        Inflection::UpperSnake,
        Inflection::Pascal,
        Inflection::Camel,
        Inflection::Kebab,
        Inflection::CapitalSnake,
    ];

    /// The forms used by `case.inflection_cycle`.
    pub const ELIXIR: [Inflection; 2] = [Inflection::Snake, Inflection::Pascal];

    pub fn name(self) -> &'static str {
        match self {
            Inflection::Snake => "snake",
            Inflection::UpperSnake => "upper_snake",
            Inflection::Pascal => "pascal",
            Inflection::Camel => "camel",
            Inflection::Kebab => "kebab",
            Inflection::CapitalSnake => "capital_snake",
        }
    }

    /// `FOO_BAR` matches two forms, so the first match in [`Inflection::ALL`] wins.
    fn matches(self, core: &str) -> bool {
        let cased = |c: char| c.is_lowercase() || c.is_uppercase() || c.is_ascii_digit();
        let only = |keep: fn(char) -> bool| !core.is_empty() && core.chars().all(|c| keep(c) || c == '_');
        let mut chars = core.chars();
        let first = chars.next();
        let rest = chars.as_str();
        match self {
            Inflection::Snake => only(|c| c.is_lowercase() || c.is_ascii_digit()),
            Inflection::UpperSnake => only(|c| c.is_uppercase() || c.is_ascii_digit()),
            Inflection::Pascal => {
                first.is_some_and(char::is_uppercase)
                    && rest.chars().all(cased)
                    && rest.chars().any(char::is_lowercase)
            }
            Inflection::Camel => {
                first.is_some_and(char::is_lowercase)
                    && rest.chars().all(cased)
                    && rest.chars().any(char::is_uppercase)
            }
            Inflection::Kebab => core.contains('-'),
            Inflection::CapitalSnake => {
                first.is_some_and(char::is_uppercase)
                    && rest.chars().all(|c| cased(c) || c == '_')
                    && core.contains('_')
            }
        }
    }

    fn join(self, words: &[String]) -> String {
        let capitalized = || words.iter().map(|w| capitalize(w));
        match self {
            Inflection::Snake => words.join("_"),
            Inflection::UpperSnake => words.join("_").to_uppercase(),
            Inflection::Pascal => capitalized().collect(),
            Inflection::Camel => words
                .iter()
                .take(1)
                .cloned()
                .chain(capitalized().skip(1))
                .collect(),
            Inflection::Kebab => words.join("-"),
            Inflection::CapitalSnake => capitalized().collect::<Vec<_>>().join("_"),
        }
    }
}

impl OptValue for Inflection {
    fn from_value(v: &Value) -> Option<Self> {
        match v {
            Value::Str(name) => Inflection::ALL.into_iter().find(|f| f.name() == &**name),
            _ => None,
        }
    }

    fn to_value(&self) -> Value {
        Value::Str(Arc::from(self.name()))
    }

    fn opt_type() -> OptType {
        OptType::Enum(Inflection::ALL.iter().map(|f| Arc::from(f.name())).collect())
    }
}

/// Preserve leading and trailing separators in every form, including both ends of `__init__`.
fn affixes(symbol: &str) -> (&str, &str, &str) {
    let affix = |c: char| c == '_' || c == '-';
    let core = symbol.trim_start_matches(affix);
    let prefix = &symbol[..symbol.len() - core.len()];
    let trimmed = core.trim_end_matches(affix);
    (prefix, trimmed, &core[trimmed.len()..])
}

/// Split `HTTPServer` before the last capital in the run. Without lowercase letters,
/// split only at separators so `FOO2BAR` can cycle back to `foo2bar`.
fn words(core: &str) -> Vec<String> {
    let has_lowercase = core.chars().any(char::is_lowercase);
    let mut out = Vec::new();
    let mut start = 0;
    let mut prev: Option<char> = None;
    let mut chars = core.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        let next = chars.peek().map(|&(_, n)| n);
        if c == '_' || c == '-' {
            out.push(&core[start..i]);
            start = i + c.len_utf8();
        } else if has_lowercase
            && c.is_uppercase()
            && prev.is_some_and(|p| {
                p.is_lowercase()
                    || p.is_ascii_digit()
                    || (p.is_uppercase() && next.is_some_and(char::is_lowercase))
            })
        {
            out.push(&core[start..i]);
            start = i;
        }
        prev = Some(c);
    }
    out.push(&core[start..]);
    out.into_iter()
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect()
}

fn capitalize(word: &str) -> String {
    let mut out = String::with_capacity(word.len());
    let mut in_word = false;
    for c in word.chars() {
        let alnum = c.is_alphanumeric();
        if alnum && !in_word {
            match special_title(c) {
                Some(title) => out.push_str(title),
                None => out.extend(c.to_uppercase()),
            }
        } else {
            out.push(c);
        }
        in_word = alnum;
    }
    out
}

fn inflect(symbol: &str, form: Inflection) -> String {
    let (prefix, core, suffix) = affixes(symbol);
    format!("{prefix}{}{suffix}", form.join(&words(core)))
}

/// Skip identical spellings when several forms coincide, as for `foo`.
fn cycled(symbol: &str, forms: &[Inflection]) -> Option<String> {
    let core = affixes(symbol).1;
    let own = Inflection::ALL.into_iter().find(|f| f.matches(core));
    let start = own
        .and_then(|own| forms.iter().position(|&f| f == own))
        .map_or(0, |i| i + 1);
    (0..forms.len())
        .map(|k| inflect(symbol, forms[(start + k) % forms.len()]))
        .find(|new| new != symbol)
}

/// Duplicates can send the cycle back early. Skip kebab-case when `-` would split
/// the symbol and break the cycle.
fn cycle_forms(mut forms: Vec<Inflection>, table: &SyntaxTable) -> Vec<Inflection> {
    let mut seen = Vec::with_capacity(forms.len());
    forms.retain(|&f| {
        let first = !seen.contains(&f);
        seen.push(f);
        first
    });
    let hyphen_joins = matches!(table.get('-').class(), Class::Word | Class::Symbol);
    if !hyphen_joins {
        forms.retain(|&f| f != Inflection::Kebab);
    }
    forms
}

fn inflect_symbols(cx: &mut Cx<'_>, inv: &Invocation, change: impl Fn(&str) -> Option<String>) -> CmdResult {
    let mut found = false;
    let mut transformed = None;
    run_each(cx, inv, |s| {
        let head = s.selection().head;
        // Visits run right to left. Points in the same symbol now sit at
        // its start. Follow the accepted edit without cycling it again.
        if let Some((owner, start, end)) = transformed
            && s.last_edit_index() == Some(owner)
            && head >= start
        {
            s.set_head(end);
            return Ok(());
        }
        let (range, new) = {
            let Some(syntax) = text_syntax(s) else {
                return Ok(());
            };
            let Some(range) = symbol_at(&syntax, head) else {
                return Ok(());
            };
            found = true;
            let symbol = syntax.text.slice(range.clone()).to_cow();
            match change(&symbol) {
                Some(new) if new != symbol => (range, new),
                _ => return Ok(()),
            }
        };
        s.replace(range.clone(), &new).map_err(edit_error)?;
        let end = range.start + new.len();
        transformed = Some((s.index(), range.start, end));
        s.set_head(end);
        Ok(())
    })?;
    if !found {
        cx.editor().message("No symbol at point");
    }
    Ok(())
}

fn inflection_cycle(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    inflect_symbols(cx, inv, |symbol| cycled(symbol, &Inflection::ELIXIR))
}

fn inflection_all_cycle(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let forms = opt(cx.editor(), INFLECTION_FORMS, inv.buffer, inv.view);
    if forms.is_empty() {
        return Err(CmdError::user("case.inflection_forms names no form"));
    }
    let Some(syntax) = TextSyntax::of(cx.editor(), inv.buffer) else {
        return Ok(());
    };
    let forms = cycle_forms(forms, &syntax.lang().syntax.table);
    inflect_symbols(cx, inv, |symbol| cycled(symbol, &forms))
}

fn to_form(cx: &mut Cx<'_>, inv: &Invocation, form: Inflection) -> CmdResult {
    inflect_symbols(cx, inv, |symbol| Some(inflect(symbol, form)))
}

fn snake_case(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    to_form(cx, inv, Inflection::Snake)
}

fn upper_snake_case(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    to_form(cx, inv, Inflection::UpperSnake)
}

fn pascal_case(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    to_form(cx, inv, Inflection::Pascal)
}

fn camel_case(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    to_form(cx, inv, Inflection::Camel)
}

fn kebab_case(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    to_form(cx, inv, Inflection::Kebab)
}

fn capital_snake_case(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    to_form(cx, inv, Inflection::CapitalSnake)
}

const COMMANDS: &[crate::SyncCommand] = &[
    (
        "case.upcase_word",
        "Uppercase the next N words at every cursor (the previous ones for a negative count).",
        |cx, inv, _| change_case(cx, inv, Change::Up, Scope::Words),
    ),
    (
        "case.downcase_word",
        "Lowercase the next N words at every cursor (the previous ones for a negative count).",
        |cx, inv, _| change_case(cx, inv, Change::Down, Scope::Words),
    ),
    (
        "case.upcase_region",
        "Uppercase the text between point and mark at every cursor.",
        |cx, inv, _| change_case(cx, inv, Change::Up, Scope::Region),
    ),
    (
        "case.downcase_region",
        "Lowercase the text between point and mark at every cursor.",
        |cx, inv, _| change_case(cx, inv, Change::Down, Scope::Region),
    ),
    (
        "case.capitalize_word",
        "Capitalize the next N words at every cursor (the previous ones for a negative count).",
        |cx, inv, _| change_case(cx, inv, Change::Capitalize, Scope::Words),
    ),
    (
        "case.upcase_dwim",
        "Uppercase each active selection. At cursors without a selection, uppercase the next N words \
         (the previous ones for a negative count).",
        upcase_dwim,
    ),
    (
        "case.downcase_dwim",
        "Lowercase each active selection. At cursors without a selection, lowercase the next N words \
         (the previous ones for a negative count).",
        downcase_dwim,
    ),
    (
        "case.capitalize_dwim",
        "Capitalize each active selection. At cursors without a selection, capitalize the next N words \
         (the previous ones for a negative count).",
        capitalize_dwim,
    ),
    (
        "case.inflection_cycle",
        "Turn the symbol at every cursor from snake_case to PascalCase, anything else to snake_case.",
        inflection_cycle,
    ),
    (
        "case.inflection_all_cycle",
        "Turn the symbol at every cursor into its next form in case.inflection_forms: foo_bar, FOO_BAR, \
         FooBar, fooBar, foo-bar, Foo_Bar by default.",
        inflection_all_cycle,
    ),
    (
        "case.snake_case",
        "Turn the symbol at every cursor into snake_case: foo_bar.",
        snake_case,
    ),
    (
        "case.upper_snake_case",
        "Turn the symbol at every cursor into UPPER_SNAKE_CASE: FOO_BAR.",
        upper_snake_case,
    ),
    (
        "case.pascal_case",
        "Turn the symbol at every cursor into PascalCase: FooBar.",
        pascal_case,
    ),
    (
        "case.camel_case",
        "Turn the symbol at every cursor into camelCase: fooBar.",
        camel_case,
    ),
    (
        "case.kebab_case",
        "Turn the symbol at every cursor into kebab-case: foo-bar.",
        kebab_case,
    ),
    (
        "case.capital_snake_case",
        "Turn the symbol at every cursor into Capital_Snake_Case: Foo_Bar.",
        capital_snake_case,
    ),
];

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    crate::install_per_selection_edits(reg, COMMANDS)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// TSV columns follow `Inflection::ALL` between the symbol and the two cycle results.
    const STRING_INFLECTION: &str =
        include_str!("../../../tests/data/oracles/inflection/string-inflection.tsv");

    const DIFFERS: [&str; 8] = [
        "_foo", "foo_", "__init__", "_FooBar", "_foo_bar", "already_", "X2Y", "A",
    ];

    #[test]
    fn the_forms_and_cycles_are_string_inflections() {
        let mut agreed = 0;
        for line in STRING_INFLECTION.lines() {
            let mut cells = line.split('\t');
            let symbol = cells.next().unwrap_or_default();
            let emacs: Vec<&str> = cells.collect();
            let ours: Vec<String> = Inflection::ALL
                .into_iter()
                .map(|form| inflect(symbol, form))
                .chain(
                    [&Inflection::ALL[..], &Inflection::ELIXIR[..]]
                        .map(|forms| cycled(symbol, forms).unwrap_or_else(|| symbol.to_owned())),
                )
                .collect();
            if DIFFERS.contains(&symbol) {
                assert_ne!(ours, emacs, "{symbol} is no longer a difference");
            } else {
                assert_eq!(ours, emacs, "{symbol}");
                agreed += 1;
            }
        }
        assert_eq!(agreed, 44, "the oracle read");
    }

    #[test]
    fn ends_and_all_caps_digits_stay_where_string_inflection_loses_them() {
        let all = |symbol: &str| Inflection::ALL.map(|form| inflect(symbol, form));
        assert_eq!(all("_foo"), ["_foo", "_FOO", "_Foo", "_foo", "_foo", "_Foo"]);
        assert_eq!(
            all("_FooBar"),
            [
                "_foo_bar", "_FOO_BAR", "_FooBar", "_fooBar", "_foo-bar", "_Foo_Bar"
            ]
        );
        assert_eq!(
            all("__init__"),
            [
                "__init__", "__INIT__", "__Init__", "__init__", "__init__", "__Init__"
            ]
        );
        assert_eq!(
            inflect("already_", Inflection::Pascal),
            "Already_",
            "Emacs: Already"
        );
        assert_eq!(all("X2Y"), ["x2y", "X2Y", "X2y", "x2y", "x2y", "X2y"]);
        assert_eq!(
            inflect("FOO2BAR", Inflection::Snake),
            "foo2bar",
            "Emacs: foo2_bar"
        );
        // Emacs stops at `A`. Skip the unchanged PascalCase spelling to reach camelCase.
        assert_eq!(cycled("A", &Inflection::ALL).as_deref(), Some("a"));
        assert_eq!(
            cycled("_FooBar", &Inflection::ALL).as_deref(),
            Some("_fooBar"),
            "Emacs: _foo_bar"
        );
    }
}
