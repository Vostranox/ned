// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Emacs query-replace vectors shared by the search engine and editor tests.

pub(crate) fn check(raw: &str, replace: fn(&str, &str, bool) -> String) {
    let mut checked = 0;
    // Emacs prints literal newlines inside the quoted result.
    for entry in raw.split("\nQR\t").skip(1) {
        let (mode, entry) = entry.split_once('\t').unwrap();
        let regexp = match mode {
            "t" => true,
            "nil" => false,
            _ => panic!("unknown query-replace mode {mode}"),
        };
        let (from, rest) = lisp_string(entry);
        let (to, rest) = lisp_string(rest.strip_prefix('\t').unwrap());
        let (want, rest) = lisp_string(rest.strip_prefix('\t').unwrap());
        assert!(
            rest.is_empty() || rest == "\n",
            "unexpected query-replace fields {rest:?}"
        );
        assert_eq!(replace(&from, &to, regexp), want, "{from:?} -> {to:?}");
        checked += 1;
    }
    assert_eq!(checked, 8, "the oracle's eight replacements");
}

fn lisp_string(s: &str) -> (String, &str) {
    let mut out = String::new();
    let mut chars = s.strip_prefix('"').unwrap().chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => out.push(chars.next().unwrap()),
            '"' => return (out, chars.as_str()),
            c => out.push(c),
        }
    }
    panic!("unterminated string in query-replace oracle")
}
