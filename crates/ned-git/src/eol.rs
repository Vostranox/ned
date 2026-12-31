// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Git's line-ending rules for gutter comparisons and index edits. Follow `convert_attrs`
//! precedence here. `core.eol` affects checkout only.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;

use encoding_rs::{Encoding, UTF_8, UTF_16BE, UTF_16LE};
use ned_text::{ChangeSet, Eol, Text, TextMeta};
use tokio_util::bytes::Bytes;

use crate::error::GitError;
use crate::gutter::{GutterHunk, Lines, offset};

pub(crate) const ATTRIBUTES: [&str; 6] = ["text", "crlf", "eol", "ident", "filter", "working-tree-encoding"];

pub(crate) const SETTINGS: &str = r"^(core\.autocrlf|filter\..+\.(clean|smudge|process))$";

/// When Git strips CR before LF on the way into the index.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LineEnds {
    Never,
    Always,
    Auto,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Route {
    Stored,
    /// Compare checkout bytes for filters, `ident` and legacy encodings. Git's iconv tables
    /// can differ from ned's, for example on the Shift JIS backslash.
    Checkout,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EolRule {
    pub line_ends: LineEnds,
    /// Git converts this worktree encoding to UTF-8 for storage.
    pub worktree_encoding: Option<Arc<str>>,
    /// The index reader sets this separately. Existing CRLF text suppresses automatic conversion.
    pub index_has_crlf: bool,
    pub route: Route,
}

impl EolRule {
    pub fn none() -> EolRule {
        EolRule {
            line_ends: LineEnds::Never,
            worktree_encoding: None,
            index_has_crlf: false,
            route: Route::Stored,
        }
    }

    fn of(attributes: &Attributes, settings: &Settings) -> Result<EolRule, GitError> {
        let [text, crlf, eol, ident, filter, encoding] = &attributes.0;
        let decided = text.line_ends().or_else(|| crlf.line_ends());
        let named = matches!(eol, State::Value(v) if v == b"lf" || v == b"crlf");
        let line_ends = match decided {
            Some(LineEnds::Never) => LineEnds::Never,
            Some(LineEnds::Auto) => LineEnds::Auto,
            Some(LineEnds::Always) => LineEnds::Always,
            None if named => LineEnds::Always,
            None if settings.autocrlf => LineEnds::Auto,
            None => LineEnds::Never,
        };
        let worktree_encoding: Option<Arc<str>> = match encoding {
            State::Set | State::Unset => {
                return Err(GitError::repository(
                    "true/false are no valid working-tree-encodings",
                ));
            }
            State::Value(name) if !name.is_empty() && !is_utf8_name(name) => {
                Some(Arc::from(String::from_utf8_lossy(name)))
            }
            State::Value(_) | State::Unspecified => None,
        };
        let filtered = matches!(filter, State::Value(name) if settings.drivers.contains(name));
        let legacy = worktree_encoding
            .as_ref()
            .is_some_and(|name| !is_utf16_name(name.as_bytes()));
        Ok(EolRule {
            line_ends,
            worktree_encoding,
            index_has_crlf: false,
            route: if *ident == State::Set || filtered || legacy {
                Route::Checkout
            } else {
                Route::Stored
            },
        })
    }
}

impl EolRule {
    /// UTF-16 needs a byte-order mark unless `UTF-16LE` or `UTF-16BE` specifies the order.
    pub fn reads_as(&self, disk: &TextMeta) -> bool {
        let name = self.worktree_encoding.as_deref().unwrap_or_default();
        match utf_name(name.as_bytes()) {
            Some(which) if which.eq_ignore_ascii_case(b"16LE") => disk.encoding == UTF_16LE,
            Some(which) if which.eq_ignore_ascii_case(b"16BE") => disk.encoding == UTF_16BE,
            _ => is_utf16(disk.encoding) && disk.bom,
        }
    }
}

fn is_utf8_name(name: &[u8]) -> bool {
    utf_name(name) == Some(b"8")
}

fn is_utf16_name(name: &[u8]) -> bool {
    utf_name(name).is_some_and(|which| {
        ["16", "16LE", "16BE", "16LE-BOM", "16BE-BOM"]
            .iter()
            .any(|known| which.eq_ignore_ascii_case(known.as_bytes()))
    })
}

fn utf_name(name: &[u8]) -> Option<&[u8]> {
    let (utf, rest) = name.split_at_checked(3)?;
    utf.eq_ignore_ascii_case(b"utf")
        .then(|| rest.strip_prefix(b"-").unwrap_or(rest))
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum State {
    #[default]
    Unspecified,
    Set,
    Unset,
    Value(Vec<u8>),
}

impl State {
    fn parse(info: &[u8]) -> State {
        match info {
            b"unspecified" => State::Unspecified,
            b"set" => State::Set,
            b"unset" => State::Unset,
            value => State::Value(value.to_vec()),
        }
    }

    fn line_ends(&self) -> Option<LineEnds> {
        match self {
            State::Set => Some(LineEnds::Always),
            State::Unset => Some(LineEnds::Never),
            State::Value(v) if v == b"input" => Some(LineEnds::Always),
            State::Value(v) if v == b"auto" => Some(LineEnds::Auto),
            State::Value(_) | State::Unspecified => None,
        }
    }
}

/// Indexed in `ATTRIBUTES` order.
#[derive(Clone, Debug, Default)]
struct Attributes([State; ATTRIBUTES.len()]);

#[derive(Debug, Default)]
struct Settings {
    /// `core.autocrlf` is `true` or `input`.
    autocrlf: bool,
    drivers: HashSet<Vec<u8>>,
}

impl Settings {
    /// Reads `git config -z --get-regexp`'s output: `key\nvalue\0`, or `key\0` for a key without a value.
    fn parse(out: &[u8]) -> Settings {
        let mut settings = Settings::default();
        for entry in out.split(|&b| b == 0).filter(|entry| !entry.is_empty()) {
            let (key, value) = match memchr::memchr(b'\n', entry) {
                Some(at) => (&entry[..at], Some(&entry[at + 1..])),
                None => (entry, None),
            };
            if key == b"core.autocrlf" {
                settings.autocrlf = value.is_none_or(is_true);
            } else if let Some(driver) = key.strip_prefix(b"filter.")
                && let Some(dot) = memchr::memrchr(b'.', driver)
            {
                settings.drivers.insert(driver[..dot].to_vec());
            }
        }
        settings
    }
}

/// `check-attr` rejects invalid booleans. `core.autocrlf=input` also counts as true.
fn is_true(value: &[u8]) -> bool {
    let value = value.to_ascii_lowercase();
    !matches!(value.as_slice(), b"" | b"false" | b"no" | b"off") && !is_zero(&value)
}

/// Whether the lowercase `value` is a zero as git reads integers (`0`, `-0`, `0x0`, `0k`).
fn is_zero(value: &[u8]) -> bool {
    let digits = value
        .strip_prefix(b"-")
        .or_else(|| value.strip_prefix(b"+"))
        .unwrap_or(value);
    let digits = digits.strip_prefix(b"0x").unwrap_or(digits);
    let digits = match digits {
        [number @ .., b'k' | b'm' | b'g'] => number,
        number => number,
    };
    !digits.is_empty() && digits.iter().all(|&b| b == b'0')
}

/// `git check-attr -z --stdin` emits NUL-terminated triples of path, attribute and state.
pub(crate) fn rules(attributes: &[u8], settings: &[u8]) -> HashMap<Vec<u8>, Result<EolRule, GitError>> {
    let settings = Settings::parse(settings);
    let mut paths: HashMap<&[u8], Attributes> = HashMap::new();
    let mut fields = attributes.split(|&b| b == 0);
    while let (Some(path), Some(name), Some(info)) = (fields.next(), fields.next(), fields.next()) {
        if let Some(i) = ATTRIBUTES.iter().position(|a| a.as_bytes() == name) {
            paths.entry(path).or_default().0[i] = State::parse(info);
        }
    }
    paths
        .into_iter()
        .map(|(path, attributes)| (path.to_vec(), EolRule::of(&attributes, &settings)))
        .collect()
}

/// Match Git's `gather_stats` when deciding whether a file is binary.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    crlf: u64,
    lone_cr: u64,
    nul: u64,
    nonprintable: u64,
    ascii: u64,
    /// The bytes from 0x80 on, which git counts as printable.
    high: u64,
    /// UTF-8 lead bytes count multibyte characters for the encoded size estimate.
    leads: u64,
    /// The chunk before ended with a CR, which counts once the byte after it is known.
    after_cr: bool,
    last: Option<u8>,
}

const fn each(byte: u8) -> u64 {
    u64::from_ne_bytes([byte; 8])
}

impl Counts {
    pub fn of(bytes: &[u8]) -> Counts {
        let mut counts = Counts::default();
        counts.add(bytes);
        counts.end();
        counts
    }

    fn of_text(text: &Text) -> Counts {
        let mut counts = Counts::default();
        for chunk in text.chunks(0..text.len()) {
            counts.add(chunk.as_bytes());
            if counts.lone_cr > 0 || counts.nul > 0 {
                break;
            }
        }
        counts.end();
        counts
    }

    fn add(&mut self, bytes: &[u8]) {
        const TOP: u64 = each(0x80);
        let Some(&last) = bytes.last() else {
            return;
        };
        if std::mem::take(&mut self.after_cr) {
            self.cr(bytes.first().copied());
        }
        self.last = Some(last);
        let (words, rest) = bytes.as_chunks::<8>();
        let mut at = 0;
        for word in words {
            let word = u64::from_le_bytes(*word);
            let low = word & !TOP;
            // Mark bytes below 0x20 or equal to 0x7f in each byte's top bit.
            let control = (!(low + each(0x60)) | (low + each(1))) & !word & TOP;
            let high = word & TOP;
            self.ascii += u64::from(8 - (control | high).count_ones());
            if high != 0 {
                self.high += u64::from(high.count_ones());
                self.leads += u64::from((high & (word << 1)).count_ones());
            }
            let mut found = control;
            while found != 0 {
                let i = at + found.trailing_zeros() as usize / 8;
                self.control(bytes, i);
                found &= found - 1;
            }
            at += 8;
        }
        for (i, &byte) in rest.iter().enumerate() {
            match byte {
                0x80.. => {
                    self.high += 1;
                    self.leads += u64::from(byte >= 0xc0);
                }
                ..0x20 | 0x7f => self.control(bytes, at + i),
                _ => self.ascii += 1,
            }
        }
    }

    fn control(&mut self, bytes: &[u8], i: usize) {
        match bytes[i] {
            b'\n' => {}
            b'\r' if i + 1 == bytes.len() => self.after_cr = true,
            b'\r' => self.cr(bytes.get(i + 1).copied()),
            // Git counts backspace, tab, form feed and escape as printable.
            0x08 | b'\t' | 0x0c | 0x1b => self.ascii += 1,
            0 => {
                self.nul += 1;
                self.nonprintable += 1;
            }
            _ => self.nonprintable += 1,
        }
    }

    fn cr(&mut self, next: Option<u8>) {
        if next == Some(b'\n') {
            self.crlf += 1;
        } else {
            self.lone_cr += 1;
        }
    }

    /// A trailing CR is lone. Git ignores a final `^Z` when counting control bytes.
    fn end(&mut self) {
        if std::mem::take(&mut self.after_cr) {
            self.lone_cr += 1;
        }
        if self.last == Some(0x1a) {
            self.nonprintable = self.nonprintable.saturating_sub(1);
        }
    }

    /// Git's `convert_is_binary`, for a text with `printable` printable bytes.
    fn binary_with(&self, printable: u64) -> bool {
        self.lone_cr > 0 || self.nul > 0 || (printable >> 7) < self.nonprintable
    }

    pub fn is_binary(&self) -> bool {
        self.binary_with(self.ascii + self.high)
    }

    pub fn is_crlf_text(&self) -> bool {
        self.crlf > 0 && !self.is_binary()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Clean {
    AsIs,
    /// Each CR right before an LF goes; any other CR is a character of its line.
    StripCr,
}

impl Clean {
    pub fn of(rule: &EolRule, text: &Text, meta: &TextMeta) -> Clean {
        if rule.route == Route::Checkout {
            return Clean::AsIs;
        }
        let stored_as_utf8 = rule.worktree_encoding.is_some();
        // Without conversion Git sees raw UTF-16 bytes, including NULs that signal binary data.
        if !stored_as_utf8 && is_utf16(meta.encoding) {
            return Clean::AsIs;
        }
        let strips = match rule.line_ends {
            LineEnds::Never => false,
            LineEnds::Always => true,
            LineEnds::Auto => {
                !rule.index_has_crlf && holds_cr(text) && {
                    let encoding = if stored_as_utf8 { UTF_8 } else { meta.encoding };
                    let bom = meta.bom && !stored_as_utf8;
                    !is_binary_in(text, encoding, bom)
                }
            }
        };
        if strips { Clean::StripCr } else { Clean::AsIs }
    }
}

fn is_utf16(encoding: &'static Encoding) -> bool {
    encoding == UTF_16LE || encoding == UTF_16BE
}

fn holds_cr(text: &Text) -> bool {
    text.chunks(0..text.len())
        .any(|chunk| memchr::memchr(b'\r', chunk.as_bytes()).is_some())
}

fn is_binary_in(text: &Text, encoding: &'static Encoding, bom: bool) -> bool {
    let counts = Counts::of_text(text);
    if encoding == UTF_8 {
        let mark = if bom { 3 } else { 0 };
        return counts.binary_with(counts.ascii + counts.high + mark);
    }
    if encoding.is_ascii_compatible() {
        // The controls are the UTF-8 text's, and another character takes one to four bytes. The text is
        // encoded only when that range leaves the answer open.
        let (least, most) = (counts.ascii + counts.leads, counts.ascii + 4 * counts.leads);
        let binary = counts.binary_with(least);
        if binary == counts.binary_with(most) {
            return binary;
        }
    }
    let whole = text.slice(0..text.len()).to_cow();
    Counts::of(&encoding.encode(&whole).0).is_binary()
}

pub fn strip_crlf(text: &Text) -> String {
    stripped(text.chunks(0..text.len()), text.len())
}

pub(crate) fn stripped<'a>(chunks: impl Iterator<Item = &'a str>, len: usize) -> String {
    let mut out = String::with_capacity(len);
    // A CR at the end of the chunk before waits for the byte after it.
    let mut held = false;
    for chunk in chunks.filter(|chunk| !chunk.is_empty()) {
        if std::mem::take(&mut held) && !chunk.starts_with('\n') {
            out.push('\r');
        }
        let bytes = chunk.as_bytes();
        let mut from = 0;
        for at in memchr::memchr_iter(b'\r', bytes) {
            let next = bytes.get(at + 1);
            if next.is_none_or(|&b| b == b'\n') {
                out.push_str(&chunk[from..at]);
                from = at + 1;
                held = next.is_none();
            }
        }
        out.push_str(&chunk[from..]);
    }
    if held {
        out.push('\r');
    }
    out
}

/// Adapt lone LFs to the buffer's local line ending. Preserve stored CRLFs because Git
/// shows them as changed until the file is stored again.
pub fn buffer_form(stored: &Lines, hunk: &GutterHunk, now: &Text, clean: Clean, eol: Eol) -> String {
    let lines = String::from_utf8_lossy(stored.lines(hunk.base_lines.clone()));
    if clean == Clean::AsIs || break_at(now, &hunk.lines).unwrap_or(eol) != Eol::CrLf {
        return lines.into_owned();
    }
    let mut out = String::with_capacity(lines.len() + hunk.base_lines.len());
    for line in lines.split_inclusive('\n') {
        match line.strip_suffix('\n') {
            Some(content) if !content.ends_with('\r') => {
                out.push_str(content);
                out.push_str("\r\n");
            }
            _ => out.push_str(line),
        }
    }
    out
}

fn break_at(text: &Text, lines: &Range<u32>) -> Option<Eol> {
    let own = (!lines.is_empty())
        .then(|| line_break(text, lines.start))
        .flatten();
    own.or_else(|| line_break(text, lines.start.checked_sub(1)?))
        .or_else(|| line_break(text, lines.start))
}

fn line_break(text: &Text, line: u32) -> Option<Eol> {
    let rope = text.rope();
    let end = line as usize + 1;
    if end >= rope.len_lines() {
        return None;
    }
    let lf = rope.line_to_byte(end) - 1;
    let crlf = lf > rope.line_to_byte(line as usize) && rope.byte(lf - 1) == b'\r';
    Some(if crlf { Eol::CrLf } else { Eol::Lf })
}

/// Compare endings at edit starts to distinguish conversions from ordinary line insertions.
pub fn line_breaks_changed(before: &Text, edits: &ChangeSet, now: &Text) -> bool {
    edits.edits().iter().enumerate().any(|(i, edit)| {
        let line = |text: &Text, at| line_break(text, text.line_of(at));
        line(before, edit.at.start) != line(now, edits.post_range(i).start)
    })
}

#[derive(Clone, Debug)]
pub struct StoredLines {
    bytes: Bytes,
    /// Where each line starts, the first after the byte-order mark, and the end of the bytes.
    starts: Vec<u32>,
}

impl StoredLines {
    /// Reject mismatched line breaks and encodings whose shift state spans lines.
    pub fn split(bytes: Bytes, encoding: &'static Encoding, decoded: &Lines) -> Option<StoredLines> {
        let mark = match Encoding::for_bom(&bytes) {
            Some((declared, len)) if declared == encoding => len,
            _ => 0,
        };
        let mut starts = vec![offset(mark)];
        let end = if decoded.cr_only { b'\r' } else { b'\n' };
        if is_utf16(encoding) {
            let ending = if encoding == UTF_16LE { [end, 0] } else { [0, end] };
            let (units, _) = bytes[mark..].as_chunks::<2>();
            starts.extend(
                units
                    .iter()
                    .enumerate()
                    .filter(|(_, unit)| **unit == ending)
                    .map(|(i, _)| offset(mark + 2 * i + 2)),
            );
        } else {
            starts.extend(memchr::memchr_iter(end, &bytes).map(|at| offset(at + 1)));
        }
        if starts.last() != Some(&offset(bytes.len())) {
            starts.push(offset(bytes.len()));
        }
        let split = StoredLines { bytes, starts };
        let count = offset(split.starts.len() - 1);
        let alone = |line: u32| {
            let bytes = split.lines(line..line + 1);
            let Some(text) = encoding.decode_without_bom_handling_and_without_replacement(bytes) else {
                return false;
            };
            let expected = decoded.lines(line..line + 1);
            if decoded.cr_only
                && let Some(body) = text.strip_suffix('\r')
            {
                expected.strip_suffix(b"\n") == Some(body.as_bytes())
            } else {
                text.as_bytes() == expected
            }
        };
        let splits = count == decoded.line_count() && (encoding == UTF_8 || (0..count).all(alone));
        splits.then_some(split)
    }

    fn lines(&self, r: Range<u32>) -> &[u8] {
        &self.bytes[self.starts[r.start as usize] as usize..self.starts[r.end as usize] as usize]
    }

    /// Partial staging must preserve every unselected byte, including the byte-order mark.
    fn replaced<'a>(&self, parts: impl Iterator<Item = (Range<u32>, &'a [u8])>) -> Bytes {
        let mut out = Vec::with_capacity(self.bytes.len() + 256);
        let mut next = 0;
        for (lines, with) in parts {
            out.extend_from_slice(&self.bytes[next..self.starts[lines.start as usize] as usize]);
            out.extend_from_slice(with);
            next = self.starts[lines.end as usize] as usize;
        }
        out.extend_from_slice(&self.bytes[next..]);
        Bytes::from(out)
    }
}

/// Supply line ranges in order with their replacement bytes in stored form.
pub fn splice_stage(index: &StoredLines, parts: &[(Range<u32>, Bytes)]) -> Bytes {
    index.replaced(parts.iter().map(|(lines, with)| (lines.clone(), with.as_ref())))
}

pub fn splice_unstage(index: &StoredLines, head: &StoredLines, staged: &[GutterHunk]) -> Bytes {
    index.replaced(
        staged
            .iter()
            .map(|hunk| (hunk.lines.clone(), head.lines(hunk.base_lines.clone()))),
    )
}

#[cfg(test)]
mod tests {
    use encoding_rs::{BIG5, GB18030, ISO_2022_JP, SHIFT_JIS, WINDOWS_1252};

    use super::*;
    use crate::gutter::Base;

    struct Dice(u64);

    impl Dice {
        fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            usize::try_from(self.0 % n as u64).expect("small")
        }

        fn pick<'a>(&mut self, from: &[&'a str]) -> &'a str {
            from[self.below(from.len())]
        }
    }

    /// Git's `gather_stats` and `convert_is_binary`, byte for byte.
    fn git_counts(bytes: &[u8]) -> (u64, u64, u64, u64, u64) {
        let (mut crlf, mut lone_cr, mut nul, mut nonprintable, mut printable) = (0, 0, 0, 0u64, 0);
        let mut i = 0;
        while i < bytes.len() {
            match bytes[i] {
                b'\r' if bytes.get(i + 1) == Some(&b'\n') => {
                    crlf += 1;
                    i += 1;
                }
                b'\r' => lone_cr += 1,
                b'\n' => {}
                0x08 | b'\t' | 0x1b | 0x0c => printable += 1,
                0 => {
                    nul += 1;
                    nonprintable += 1;
                }
                ..0x20 | 0x7f => nonprintable += 1,
                _ => printable += 1,
            }
            i += 1;
        }
        if bytes.last() == Some(&0x1a) {
            nonprintable -= 1;
        }
        (crlf, lone_cr, nul, nonprintable, printable)
    }

    fn rule(line_ends: LineEnds) -> EolRule {
        EolRule {
            line_ends,
            ..EolRule::none()
        }
    }

    fn meta(encoding: &'static Encoding, bom: bool) -> TextMeta {
        TextMeta {
            encoding,
            bom,
            eol: Eol::Lf,
        }
    }

    fn rule_of(attributes: &[(&str, &str)], settings: &[u8]) -> EolRule {
        let mut out = Vec::new();
        for name in ATTRIBUTES {
            let state = attributes
                .iter()
                .find(|(n, _)| *n == name)
                .map_or("unspecified", |(_, s)| s);
            for field in ["a b.txt", name, state] {
                out.extend_from_slice(field.as_bytes());
                out.push(0);
            }
        }
        let mut rules = rules(&out, settings);
        assert_eq!(rules.len(), 1);
        rules
            .remove(b"a b.txt".as_slice())
            .expect("the path")
            .expect("a rule")
    }

    #[test]
    fn attributes_decide_in_the_order_git_reads_them() {
        use LineEnds::{Always, Auto, Never};
        const ON: &[u8] = b"core.autocrlf\ntrue\0";
        /// The attributes, then the rule without and with `core.autocrlf`.
        type Case = (&'static [(&'static str, &'static str)], LineEnds, LineEnds);
        let cases: [Case; 14] = [
            (&[], Never, Auto),
            (&[("text", "set")], Always, Always),
            (&[("text", "unset")], Never, Never),
            (&[("text", "auto")], Auto, Auto),
            (&[("text", "input")], Always, Always),
            // Git ignores `text=true` and falls back to `crlf`, then `core.autocrlf`.
            (&[("text", "true")], Never, Auto),
            (&[("text", "true"), ("crlf", "unset")], Never, Never),
            (&[("text", "set"), ("crlf", "unset")], Always, Always),
            (&[("crlf", "input")], Always, Always),
            (&[("eol", "crlf")], Always, Always),
            (&[("eol", "lf")], Always, Always),
            (&[("crlf", "unset"), ("eol", "crlf")], Never, Never),
            (&[("text", "auto"), ("eol", "lf")], Auto, Auto),
            (&[("eol", "native")], Never, Auto),
        ];
        for (attributes, plain, autocrlf) in cases {
            assert_eq!(rule_of(attributes, b"").line_ends, plain, "{attributes:?}");
            assert_eq!(
                rule_of(attributes, ON).line_ends,
                autocrlf,
                "{attributes:?} under core.autocrlf"
            );
        }
    }

    #[test]
    fn ident_and_a_configured_driver_take_the_checkout_route() {
        const DRIVER: &[u8] = b"filter.a.b.clean\ncat\0filter.lfs.process\ngit-lfs filter-process\0";
        let route = |attributes: &[(&str, &str)]| rule_of(attributes, DRIVER).route;
        assert_eq!(route(&[("ident", "set")]), Route::Checkout);
        assert_eq!(route(&[("ident", "unset")]), Route::Stored);
        assert_eq!(route(&[("filter", "a.b")]), Route::Checkout);
        assert_eq!(route(&[("filter", "lfs")]), Route::Checkout);
        assert_eq!(
            route(&[("filter", "none")]),
            Route::Stored,
            "a driver without a command"
        );
        assert_eq!(route(&[("filter", "set")]), Route::Stored);
        let text = Text::from("a\r\n");
        let filtered = rule_of(&[("text", "set"), ("ident", "set")], b"");
        assert_eq!(Clean::of(&filtered, &text, &meta(UTF_8, false)), Clean::AsIs);
    }

    #[test]
    fn git_reads_utf16_in_the_byte_order_the_name_or_the_mark_says() {
        let reads = |name: &str, encoding, bom| {
            rule_of(&[("working-tree-encoding", name)], b"").reads_as(&meta(encoding, bom))
        };
        for (name, little, big) in [("UTF-16LE", true, false), ("utf16be", false, true)] {
            assert_eq!(reads(name, UTF_16LE, false), little, "{name}");
            assert_eq!(reads(name, UTF_16BE, false), big, "{name}");
            assert!(!reads(name, UTF_8, false), "{name}");
        }
        for name in ["UTF-16", "UTF-16LE-BOM"] {
            assert!(reads(name, UTF_16LE, true), "{name}");
            assert!(!reads(name, UTF_16BE, false), "{name}");
            assert!(!reads(name, UTF_8, true), "{name}");
        }
    }

    #[test]
    fn a_working_tree_encoding_is_compared_as_stored_only_when_git_and_ned_read_it_alike() {
        let rule = |value: &str| rule_of(&[("working-tree-encoding", value)], b"");
        for name in [
            "UTF-16",
            "utf16",
            "UTF-16LE",
            "utf-16be",
            "UTF-16LE-BOM",
            "Utf16be-bom",
        ] {
            let rule = rule(name);
            assert_eq!(rule.worktree_encoding.as_deref(), Some(name));
            assert_eq!(rule.route, Route::Stored, "{name}");
        }
        for name in [
            "SHIFT-JIS",
            "EUC-JP",
            "ISO-8859-1",
            "UTF-32",
            "UTF-7",
            "UTF-16//IGNORE",
        ] {
            let rule = rule(name);
            assert_eq!(rule.worktree_encoding.as_deref(), Some(name));
            assert_eq!(rule.route, Route::Checkout, "{name}");
        }
        for name in ["UTF-8", "utf8", "Utf-8", "unspecified"] {
            assert_eq!(rule(name), EolRule::none(), "{name}");
        }
        let refused = EolRule::of(
            &Attributes(std::array::from_fn(|i| {
                if i == 5 { State::Set } else { State::Unspecified }
            })),
            &Settings::default(),
        );
        assert!(refused.is_err_and(|err| err.to_string().contains("no valid working-tree-encodings")));
    }

    #[test]
    fn counts_are_git_s_however_the_text_is_cut() {
        const PARTS: [&str; 16] = [
            "a",
            "word ",
            "\r\n",
            "\r\n",
            "\n",
            "\r",
            "\t",
            "\0",
            "\u{1b}",
            "\u{7f}",
            "\u{1a}",
            "é",
            "日本",
            "\u{1}",
            "\u{c}\u{8}",
            "a longer run of plain text",
        ];
        let mut dice = Dice(7);
        for _ in 0..2000 {
            let text: String = (0..dice.below(24)).map(|_| dice.pick(&PARTS)).collect();
            let bytes = text.as_bytes();
            let mut counts = Counts::default();
            let mut rest = bytes;
            while !rest.is_empty() {
                let (part, after) = rest.split_at(1 + dice.below(rest.len()));
                counts.add(part);
                rest = after;
            }
            counts.end();
            assert_eq!(
                (
                    counts.crlf,
                    counts.lone_cr,
                    counts.nul,
                    counts.nonprintable,
                    counts.ascii + counts.high
                ),
                git_counts(bytes),
                "{text:?}"
            );
            assert_eq!(
                counts.leads,
                text.chars().filter(|c| !c.is_ascii()).count() as u64,
                "{text:?}"
            );
        }
    }

    #[test]
    fn a_legacy_encoding_is_judged_by_the_bytes_git_reads() {
        let mut dice = Dice(11);
        for encoding in [SHIFT_JIS, GB18030, BIG5, WINDOWS_1252, ISO_2022_JP] {
            // Vary the encoded length around Git's 128 printable bytes per control byte.
            for wide in 28..132 {
                let filler = if encoding == WINDOWS_1252 { "é" } else { "日" };
                let mut text = filler.repeat(wide);
                text.push_str("\u{1}\r\n");
                for _ in 0..dice.below(4) {
                    text.push('a');
                }
                let bytes = encoding.encode(&text).0;
                let text = Text::from(text.as_str());
                assert_eq!(
                    is_binary_in(&text, encoding, false),
                    Counts::of(&bytes).is_binary(),
                    "{} with {wide}",
                    encoding.name()
                );
            }
        }
    }

    #[test]
    fn the_rule_the_index_and_the_encoding_decide_whether_crs_go() {
        let crlf = Text::from("a\r\nb\r\n");
        let of = |rule: &EolRule, meta: &TextMeta| Clean::of(rule, &crlf, meta);
        let utf8 = meta(UTF_8, false);
        assert_eq!(of(&rule(LineEnds::Never), &utf8), Clean::AsIs);
        assert_eq!(of(&rule(LineEnds::Always), &utf8), Clean::StripCr);
        assert_eq!(of(&rule(LineEnds::Auto), &utf8), Clean::StripCr);
        let held = EolRule {
            index_has_crlf: true,
            ..rule(LineEnds::Auto)
        };
        assert_eq!(of(&held, &utf8), Clean::AsIs, "the index holds CRLFs");
        let forced = EolRule {
            index_has_crlf: true,
            ..rule(LineEnds::Always)
        };
        assert_eq!(of(&forced, &utf8), Clean::StripCr, "they do not matter to `text`");
        let utf16 = meta(UTF_16LE, true);
        assert_eq!(of(&rule(LineEnds::Auto), &utf16), Clean::AsIs, "git reads NULs");
        assert_eq!(of(&rule(LineEnds::Always), &utf16), Clean::AsIs);
        let encoded = EolRule {
            worktree_encoding: Some(Arc::from("UTF-16LE-BOM")),
            ..rule(LineEnds::Auto)
        };
        assert_eq!(of(&encoded, &utf16), Clean::StripCr, "git reads it as UTF-8");
    }

    fn form(stored: &str, now: &str, eol: Eol) -> String {
        let (base, now) = (
            Base::new(Bytes::copy_from_slice(stored.as_bytes())),
            Text::from(now),
        );
        let hunks = base.diff_as(&now, Clean::StripCr);
        assert_eq!(hunks.len(), 1, "{hunks:?}");
        buffer_form(base.lines(), &hunks[0], &now, Clean::StripCr, eol)
    }

    #[test]
    fn a_hunk_s_stored_lines_take_the_line_break_at_the_hunk() {
        let lf = Eol::Lf;
        assert_eq!(
            form("1\n2\n3\n", "1\nTWO\r\n3\n", lf),
            "2\r\n",
            "the replaced line's"
        );
        assert_eq!(form("1\n2\n3\n", "1\r\nTWO\n3\r\n", Eol::CrLf), "2\n");
        assert_eq!(form("1\n2\n3\n", "1\r\n3\n", lf), "2\r\n", "the line above's");
        assert_eq!(
            form("0\n1\n", "1\r\n", lf),
            "0\r\n",
            "the line below's at the top"
        );
        assert_eq!(
            form("1\n2\n", "", Eol::CrLf),
            "1\r\n2\r\n",
            "the file's own in an empty text"
        );
        assert_eq!(form("1\n2\n", "", lf), "1\n2\n");
        assert_eq!(
            form("1\n2", "1\r\nTWO\r\n", lf),
            "2",
            "a last line keeps having no break"
        );
        assert_eq!(
            form("1\n2\n", "1\r\nTWO", lf),
            "2\r\n",
            "a last line's comes from the one above"
        );
        assert_eq!(
            form("1\nx\r\n", "1\r\ny\r\n", lf),
            "x\r\n",
            "a stored CRLF stays as stored"
        );
        assert_eq!(form("1\nx\r\n", "1\ny\n", lf), "x\r\n");
        let (base, now) = (Base::new(Bytes::from_static(b"1\n2\n")), Text::from("1\r\n2\r\n"));
        let all = base.diff(&now);
        assert_eq!(
            buffer_form(base.lines(), &all[0], &now, Clean::AsIs, Eol::CrLf),
            "1\n2\n",
            "stored bytes when git converts nothing"
        );
    }

    #[test]
    fn the_buffer_form_cleans_to_the_stored_lines() {
        const PARTS: [&str; 9] = ["a", "b", "c", "\n", "\n", "x\ry", "é", "\n", "d\n"];
        let mut dice = Dice(3);
        for _ in 0..2000 {
            let stored: String = (0..dice.below(12)).map(|_| dice.pick(&PARTS)).collect();
            let stored = strip_crlf(&Text::from(stored.as_str()));
            let mut now = String::new();
            for line in stored.split_inclusive('\n') {
                match dice.below(6) {
                    0 => {}
                    1 => now.push_str("new\r\n"),
                    2 => now.push_str("new\n"),
                    3 => now.push_str(line),
                    _ => now.push_str(&line.replace('\n', "\r\n")),
                }
            }
            let base = Base::new(Bytes::copy_from_slice(stored.as_bytes()));
            let now = Text::from(now.as_str());
            for hunk in base.diff_as(&now, Clean::StripCr) {
                let form = buffer_form(base.lines(), &hunk, &now, Clean::StripCr, Eol::CrLf);
                assert_eq!(
                    strip_crlf(&Text::from(form.as_str())).as_bytes(),
                    base.lines().lines(hunk.base_lines.clone()),
                    "{stored:?} in {now:?}"
                );
            }
        }
    }

    fn split(bytes: &[u8], encoding: &'static Encoding) -> Option<StoredLines> {
        let mark = Encoding::for_bom(bytes)
            .filter(|(e, _)| *e == encoding)
            .map_or(0, |(_, len)| len);
        let text = encoding
            .decode_without_bom_handling(&bytes[mark..])
            .0
            .into_owned();
        let decoded = Lines::of(Bytes::from(text));
        StoredLines::split(Bytes::copy_from_slice(bytes), encoding, &decoded)
    }

    #[test]
    fn a_splice_changes_the_bytes_of_the_lines_it_names_only() {
        // "日本\nテ\n語" in Shift JIS, whose trail bytes reach into ASCII.
        let sjis = b"\x93\xfa\x96{\n\x83e\n\x8c\xea";
        let index = split(sjis, SHIFT_JIS).expect("splits");
        let staged = splice_stage(&index, &[(1..2, Bytes::from_static(b"x\n"))]);
        assert_eq!(staged.as_ref(), b"\x93\xfa\x96{\nx\n\x8c\xea");
        assert_eq!(splice_stage(&index, &[]).as_ref(), sjis);
        // UTF-16 with its mark: U+0A00 and U+010A hold a byte 0x0A that is no line break.
        let utf16 = b"\xff\xfea\0\n\0\0\x0a\x0a\x01\n\0b\0";
        let index = split(utf16, UTF_16LE).expect("splits");
        let added = Bytes::from_static(b"N\0\n\0");
        assert_eq!(
            splice_stage(&index, &[(0..0, added.clone()), (2..3, added)]).as_ref(),
            b"\xff\xfeN\0\n\0a\0\n\0\0\x0a\x0a\x01\n\0N\0\n\0"
        );
        let big = b"\xfe\xff\0a\0\n\0b";
        let index = split(big, UTF_16BE).expect("splits");
        assert_eq!(
            splice_stage(&index, &[(1..2, Bytes::new())]).as_ref(),
            b"\xfe\xff\0a\0\n"
        );
    }

    #[test]
    fn unstaging_brings_the_stored_bytes_of_head_back() {
        let hunk = |lines: Range<u32>, base_lines: Range<u32>| GutterHunk {
            kind: crate::gutter::HunkKind::Changed,
            lines,
            base_lines,
        };
        let head = split(b"\xef\xbb\xbf1\r\n2\r\n3\r\n", UTF_8).expect("splits");
        let index = split(b"1\nTWO\n3\nfour\n", UTF_8).expect("splits");
        assert_eq!(
            splice_unstage(&index, &head, &[hunk(1..2, 1..2), hunk(3..4, 3..3)]).as_ref(),
            b"1\n2\r\n3\n"
        );
        assert_eq!(
            splice_unstage(&index, &head, &[hunk(0..1, 0..1)]).as_ref(),
            b"1\r\nTWO\n3\nfour\n"
        );
    }

    #[test]
    fn a_shift_state_that_lasts_over_a_line_break_is_not_split() {
        assert!(
            split(b"\x1b$BF|\x1b(B\n\x1b$BK\\\x1b(B\n", ISO_2022_JP).is_some(),
            "each line ends in ASCII"
        );
        // "日" shifts in, and the state goes on after the line break.
        assert!(split(b"\x1b$BF|\n", ISO_2022_JP).is_none());
        assert!(split(b"a\n\x1b$BF|\x1b(B", ISO_2022_JP).is_some());
        let decoded = Lines::of(Bytes::from_static(b"a\nb\nc\n"));
        assert!(
            StoredLines::split(Bytes::from_static(b"a\nb\n"), UTF_8, &decoded).is_none(),
            "another text's lines"
        );
    }
}
