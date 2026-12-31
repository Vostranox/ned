// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Rust v0 (RFC 2603) and legacy symbol paths without hashes or disambiguators.

use std::fmt::Write as _;

pub(super) fn demangle(symbol: &str) -> String {
    V0::demangle(symbol)
        .or_else(|| legacy(symbol))
        .unwrap_or_else(|| symbol.to_owned())
}

struct V0<'a> {
    /// The symbol after `_R`, where back references point.
    sym: &'a [u8],
    at: usize,
    out: String,
    /// The depth limit breaks back reference loops.
    depth: u32,
}

const V0_DEPTH: u32 = 64;

impl<'a> V0<'a> {
    fn demangle(symbol: &str) -> Option<String> {
        let rest = symbol.strip_prefix("_R")?;
        // Only encoding version 0 exists, which names no version.
        if rest.starts_with(|c: char| c.is_ascii_digit()) {
            return None;
        }
        let mut v0 = V0 {
            sym: rest.as_bytes(),
            at: 0,
            out: String::new(),
            depth: 0,
        };
        // The instantiating crate and a vendor suffix (`.llvm.123`) may follow; they are left out.
        v0.path(true)?;
        Some(v0.out)
    }

    fn peek(&self) -> Option<u8> {
        self.sym.get(self.at).copied()
    }

    fn next(&mut self) -> Option<u8> {
        let byte = self.peek()?;
        self.at += 1;
        Some(byte)
    }

    fn eat(&mut self, byte: u8) -> bool {
        let found = self.peek() == Some(byte);
        if found {
            self.at += 1;
        }
        found
    }

    /// `_` is zero, `<digits>_` their base-62 value plus one.
    /// A crate disambiguator can take 11 digits for a 64-bit hash.
    fn base62(&mut self) -> Option<u128> {
        if self.eat(b'_') {
            return Some(0);
        }
        let mut n: u128 = 0;
        loop {
            let digit = match self.next()? {
                b'_' => return n.checked_add(1),
                c @ b'0'..=b'9' => c - b'0',
                c @ b'a'..=b'z' => c - b'a' + 10,
                c @ b'A'..=b'Z' => c - b'A' + 36,
                _ => return None,
            };
            n = n.checked_mul(62)?.checked_add(u128::from(digit))?;
        }
    }

    fn disambiguator(&mut self) -> Option<u128> {
        if self.eat(b's') {
            self.base62()?.checked_add(1)
        } else {
            Some(0)
        }
    }

    fn decimal(&mut self) -> Option<usize> {
        let start = self.at;
        if !self.eat(b'0') {
            while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                self.at += 1;
            }
        }
        std::str::from_utf8(&self.sym[start..self.at]).ok()?.parse().ok()
    }

    /// Punycode identifiers stay encoded.
    fn ident(&mut self) -> Option<&'a str> {
        self.eat(b'u');
        let len = self.decimal()?;
        self.eat(b'_');
        let sym = self.sym;
        let ident = sym.get(self.at..self.at.checked_add(len)?)?;
        self.at += len;
        std::str::from_utf8(ident).ok()
    }

    fn backref(&mut self, from: usize, print: impl FnOnce(&mut Self) -> Option<()>) -> Option<()> {
        let target = usize::try_from(self.base62()?)
            .ok()
            .filter(|target| *target < from)?;
        let after = self.at;
        self.at = target;
        print(self)?;
        self.at = after;
        Some(())
    }

    fn skip(&mut self, parse: impl FnOnce(&mut Self) -> Option<()>) -> Option<()> {
        let printed = self.out.len();
        parse(self)?;
        self.out.truncate(printed);
        Some(())
    }

    fn nested(&mut self, parse: impl FnOnce(&mut Self) -> Option<()>) -> Option<()> {
        self.depth += 1;
        if self.depth > V0_DEPTH {
            return None;
        }
        parse(self)?;
        self.depth -= 1;
        Some(())
    }

    /// `<path>`; `in_value` paths write generic arguments as `::<…>`.
    fn path(&mut self, in_value: bool) -> Option<()> {
        self.nested(|v| {
            let from = v.at;
            match v.next()? {
                b'C' => {
                    v.disambiguator()?;
                    let name = v.ident()?;
                    v.out.push_str(name);
                }
                b'M' => {
                    v.disambiguator()?;
                    v.skip(|v| v.path(false))?;
                    v.out.push('<');
                    v.ty()?;
                    v.out.push('>');
                }
                b'X' => {
                    v.disambiguator()?;
                    v.skip(|v| v.path(false))?;
                    v.trait_impl()?;
                }
                b'Y' => v.trait_impl()?,
                b'N' => {
                    let namespace = v.next()?;
                    v.path(in_value)?;
                    let index = v.disambiguator()?;
                    let name = v.ident()?;
                    v.nested_name(namespace, name, index);
                }
                b'I' => {
                    v.path(in_value)?;
                    if in_value {
                        v.out.push_str("::");
                    }
                    v.list(b'<', b'>', Self::generic_arg)?;
                }
                b'B' => v.backref(from, |v| v.path(in_value))?,
                _ => return None,
            }
            Some(())
        })
    }

    fn trait_impl(&mut self) -> Option<()> {
        self.out.push('<');
        self.ty()?;
        self.out.push_str(" as ");
        self.path(false)?;
        self.out.push('>');
        Some(())
    }

    fn nested_name(&mut self, namespace: u8, name: &str, index: u128) {
        if namespace.is_ascii_lowercase() {
            if !name.is_empty() {
                self.out.push_str("::");
                self.out.push_str(name);
            }
            return;
        }
        self.out.push_str("::{");
        match namespace {
            b'C' => self.out.push_str("closure"),
            b'S' => self.out.push_str("shim"),
            other => self.out.push(char::from(other)),
        }
        if !name.is_empty() {
            self.out.push(':');
            self.out.push_str(name);
        }
        let _ = write!(self.out, "#{index}}}");
    }

    fn list(&mut self, open: u8, close: u8, mut item: impl FnMut(&mut Self) -> Option<()>) -> Option<usize> {
        self.out.push(char::from(open));
        let mut count = 0;
        while !self.eat(b'E') {
            if count > 0 {
                self.out.push_str(", ");
            }
            item(self)?;
            count += 1;
        }
        self.out.push(char::from(close));
        Some(count)
    }

    fn generic_arg(&mut self) -> Option<()> {
        if self.eat(b'L') {
            self.base62()?;
            self.out.push_str("'_");
            Some(())
        } else if self.eat(b'K') {
            self.constant()
        } else {
            self.ty()
        }
    }

    fn ty(&mut self) -> Option<()> {
        self.nested(|v| {
            let from = v.at;
            let tag = v.next()?;
            if let Some(basic) = basic_type(tag) {
                v.out.push_str(basic);
                return Some(());
            }
            match tag {
                b'A' => {
                    v.out.push('[');
                    v.ty()?;
                    v.out.push_str("; ");
                    v.constant()?;
                    v.out.push(']');
                }
                b'S' => {
                    v.out.push('[');
                    v.ty()?;
                    v.out.push(']');
                }
                b'T' => {
                    let printed = v.out.len();
                    if v.list(b'(', b')', Self::ty)? == 1 {
                        v.out.insert(v.out.len() - 1, ',');
                    }
                    debug_assert!(v.out.len() > printed);
                }
                b'R' | b'Q' => {
                    v.out.push('&');
                    if v.eat(b'L') {
                        v.base62()?;
                    }
                    if tag == b'Q' {
                        v.out.push_str("mut ");
                    }
                    v.ty()?;
                }
                b'P' => {
                    v.out.push_str("*const ");
                    v.ty()?;
                }
                b'O' => {
                    v.out.push_str("*mut ");
                    v.ty()?;
                }
                b'F' => v.fn_sig()?,
                b'D' => v.dyn_bounds()?,
                b'B' => v.backref(from, Self::ty)?,
                _ => {
                    v.at = from;
                    v.path(false)?;
                }
            }
            Some(())
        })
    }

    fn fn_sig(&mut self) -> Option<()> {
        if self.eat(b'G') {
            self.base62()?;
        }
        if self.eat(b'U') {
            self.out.push_str("unsafe ");
        }
        if self.eat(b'K') {
            let abi = if self.eat(b'C') { "C" } else { self.ident()? };
            let _ = write!(self.out, "extern \"{}\" ", abi.replace('_', "-"));
        }
        self.out.push_str("fn");
        self.list(b'(', b')', Self::ty)?;
        if !self.eat(b'u') {
            self.out.push_str(" -> ");
            self.ty()?;
        }
        Some(())
    }

    fn dyn_bounds(&mut self) -> Option<()> {
        self.out.push_str("dyn ");
        if self.eat(b'G') {
            self.base62()?;
        }
        let mut first = true;
        while !self.eat(b'E') {
            if !first {
                self.out.push_str(" + ");
            }
            first = false;
            self.path(false)?;
            while self.eat(b'p') {
                // An associated type binding joins the trait's generic arguments.
                let open = self.out.ends_with('>');
                if open {
                    self.out.pop();
                    self.out.push_str(", ");
                } else {
                    self.out.push('<');
                }
                let name = self.ident()?;
                self.out.push_str(name);
                self.out.push_str(" = ");
                self.ty()?;
                self.out.push('>');
            }
        }
        if !self.eat(b'L') {
            return None;
        }
        self.base62().map(drop)
    }

    fn constant(&mut self) -> Option<()> {
        let from = self.at;
        match self.next()? {
            b'p' => self.out.push('_'),
            b'B' => self.backref(from, |v| v.nested(Self::constant))?,
            ty @ (b'a' | b'b' | b'c' | b'h' | b'i' | b'j' | b'l' | b'm' | b'n' | b'o' | b's' | b't'
            | b'x' | b'y') => {
                let negative = self.eat(b'n');
                let start = self.at;
                while self
                    .peek()
                    .is_some_and(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
                {
                    self.at += 1;
                }
                let hex = std::str::from_utf8(&self.sym[start..self.at]).ok()?;
                if !self.eat(b'_') {
                    return None;
                }
                let value = if hex.is_empty() {
                    0
                } else {
                    u128::from_str_radix(hex, 16).ok()?
                };
                match ty {
                    b'b' => self.out.push_str(if value == 0 { "false" } else { "true" }),
                    b'c' => {
                        let c = char::from_u32(u32::try_from(value).ok()?)?;
                        let _ = write!(self.out, "{c:?}");
                    }
                    _ => {
                        let _ = write!(self.out, "{}{value}", if negative { "-" } else { "" });
                    }
                }
            }
            _ => return None,
        }
        Some(())
    }
}

fn basic_type(tag: u8) -> Option<&'static str> {
    Some(match tag {
        b'a' => "i8",
        b'b' => "bool",
        b'c' => "char",
        b'd' => "f64",
        b'e' => "str",
        b'f' => "f32",
        b'h' => "u8",
        b'i' => "isize",
        b'j' => "usize",
        b'l' => "i32",
        b'm' => "u32",
        b'n' => "i128",
        b'o' => "u128",
        b'p' => "_",
        b's' => "i16",
        b't' => "u16",
        b'u' => "()",
        b'v' => "...",
        b'x' => "i64",
        b'y' => "u64",
        b'z' => "!",
        _ => return None,
    })
}

fn legacy(symbol: &str) -> Option<String> {
    let mut rest = symbol.strip_prefix("_ZN")?;
    let mut parts = Vec::new();
    // What follows the closing `E` is a suffix of the compiler's (`.llvm.123`), left out like the hash.
    while !rest.starts_with('E') {
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        let len: usize = rest.get(..digits)?.parse().ok()?;
        let end = digits.checked_add(len)?;
        parts.push(rest.get(digits..end)?);
        rest = &rest[end..];
    }
    if parts.last().is_some_and(|part| is_hash(part)) {
        parts.pop();
    }
    let mut path = String::new();
    for (i, part) in parts.iter().enumerate() {
        if i > 0 {
            path.push_str("::");
        }
        unescape(part, &mut path)?;
    }
    Some(path)
}

fn is_hash(part: &str) -> bool {
    part.len() == 17 && part.starts_with('h') && part[1..].bytes().all(|b| b.is_ascii_hexdigit())
}

fn unescape(part: &str, out: &mut String) -> Option<()> {
    // An identifier that starts with an escape carries a `_` before it.
    let mut rest = if part.starts_with("_$") { &part[1..] } else { part };
    while let Some(c) = rest.chars().next() {
        if let Some(after) = rest.strip_prefix("..") {
            out.push_str("::");
            rest = after;
        } else if let Some(after) = rest.strip_prefix('$') {
            let (code, after) = after.split_once('$')?;
            out.push(escaped(code)?);
            rest = after;
        } else {
            out.push(c);
            rest = &rest[c.len_utf8()..];
        }
    }
    Some(())
}

fn escaped(code: &str) -> Option<char> {
    Some(match code {
        "SP" => '@',
        "BP" => '*',
        "RF" => '&',
        "LT" => '<',
        "GT" => '>',
        "LP" => '(',
        "RP" => ')',
        "C" => ',',
        _ => char::from_u32(u32::from_str_radix(code.strip_prefix('u')?, 16).ok()?)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_lengths_and_constant_references_are_bounded() {
        let huge = format!("_ZN{}E", usize::MAX);
        assert_eq!(demangle(&huge), huge);
        let mut v = V0 {
            sym: b"pB_",
            at: 1,
            depth: V0_DEPTH,
            out: String::new(),
        };
        assert!(v.constant().is_none());
    }

    #[test]
    fn v0_symbols_are_demangled_into_paths() {
        for (symbol, path) in [
            (
                "_RNCNvNtNtCsgs34kxgyJPO_12ned_platform5audit5testss_50a_fork_is_found_with_its_stack_and_never_deadlocks0B7_",
                "ned_platform::audit::tests::a_fork_is_found_with_its_stack_and_never_deadlocks::{closure#0}",
            ),
            (
                "_RNCNCINvNtNtCsgHYyB3hU8Ec_3std6thread9lifecycle15spawn_uncheckedNCINvNtNtCsgs34kxgyJPO_\
                 12ned_platform5audit5tests7auditedNCNvB15_s_3foo0E0uEs_00B19_",
                "std::thread::lifecycle::spawn_unchecked::<ned_platform::audit::tests::audited<\
                 ned_platform::audit::tests::foo::{closure#0}>::{closure#0}, ()>::{closure#1}::{closure#0}",
            ),
            (
                "_RNvMsj_NtCsgHYyB3hU8Ec_3std2fsNtB5_11OpenOptions5__open",
                "<std::fs::OpenOptions>::_open",
            ),
            (
                "_RINvMs2_NtCsgHYyB3hU8Ec_3std2fsNtB6_4File4openReECsgs34kxgyJPO_12ned_platform",
                "<std::fs::File>::open::<&str>",
            ),
            (
                "_RNvXs_NtCs1234_3foo3barINtB4_3BazTjhEEINtNtCs5678_4core3ops2FnTmEE4call",
                "<foo::bar::Baz<(usize, u8)> as core::ops::Fn<(u32,)>>::call",
            ),
            (
                "_RINvCs1234_3foo3fooFUKCRmEuDNtCs5678_4core4Sendp4ItemhEL_Kja_E.llvm.7",
                "foo::foo::<unsafe extern \"C\" fn(&u32), dyn core::Send<Item = u8>, 10>",
            ),
        ] {
            assert_eq!(demangle(symbol), path, "{symbol}");
        }
    }
}
