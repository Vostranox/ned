// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Translate nvim-treesitter's `#lua-match?` patterns at query load time.
//! Reject unsupported Lua constructs to avoid silently changing which nodes match.
//! Lua patterns match bytes using C-locale classes. `-` is a lazy `*`.

/// The caller still needs to compile the regex to catch malformed groups and ranges.
pub fn lua_pattern_to_regex(pattern: &str) -> Result<String, String> {
    let chars: Vec<char> = pattern.bytes().map(char::from).collect();
    // Lua's `.` matches any character, newlines included.
    let mut out = String::from("(?s-u)");
    // Lua reads `* + ? -` literally unless they follow a single-character class.
    let mut after_class = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        after_class = match c {
            '^' if i == 0 => {
                out.push('^');
                false
            }
            '$' if i + 1 == chars.len() => {
                out.push('$');
                false
            }
            '*' | '+' | '?' if after_class => {
                out.push(c);
                false
            }
            '-' if after_class => {
                out.push_str("*?");
                false
            }
            '(' | ')' => {
                out.push(c);
                false
            }
            '%' => {
                let next = *chars.get(i + 1).ok_or("a pattern ends with %")?;
                i += 1;
                out.push_str(&escape_class(next, false)?);
                true
            }
            '[' => {
                let (set, end) = set(&chars, i)?;
                out.push_str(&set);
                i = end;
                true
            }
            '.' => {
                out.push('.');
                true
            }
            _ => {
                push_literal(&mut out, c);
                true
            }
        };
        i += 1;
    }
    Ok(out)
}

fn escape_class(c: char, inside: bool) -> Result<String, String> {
    let members = match c.to_ascii_lowercase() {
        'a' => "A-Za-z",
        'c' => "\\x00-\\x1F\\x7F",
        'd' => "0-9",
        'g' => "!-~",
        'l' => "a-z",
        'p' => "!-/:-@\\[-`{-~",
        's' => "\\t\\n\\x0B\\x0C\\r ",
        'u' => "A-Z",
        'w' => "A-Za-z0-9",
        'x' => "0-9A-Fa-f",
        'b' => return Err("%b (balanced match) has no regex equivalent".to_owned()),
        'f' => return Err("%f (frontier) has no regex equivalent".to_owned()),
        d if d.is_ascii_digit() => return Err(format!("%{c} (back-reference) has no regex equivalent")),
        _ if c.is_ascii_alphanumeric() => return Err(format!("%{c} is not a Lua class")),
        _ => {
            let mut literal = String::new();
            if inside {
                push_set_literal(&mut literal, c);
            } else {
                push_literal(&mut literal, c);
            }
            return Ok(literal);
        }
    };
    let complement = c.is_ascii_uppercase();
    match (inside, complement) {
        (false, false) => Ok(format!("[{members}]")),
        (false, true) => Ok(format!("[^{members}]")),
        (true, false) => Ok(members.to_owned()),
        (true, true) => Err(format!(
            "%{c} (a complemented class) inside a set has no regex equivalent"
        )),
    }
}

/// Return the translated set and the index of its closing `]`.
fn set(chars: &[char], start: usize) -> Result<(String, usize), String> {
    let mut out = String::from("[");
    let mut i = start + 1;
    if chars.get(i) == Some(&'^') {
        out.push('^');
        i += 1;
    }
    let first = i;
    while i < chars.len() {
        let c = chars[i];
        match c {
            // A `]` right after the opening (or `^`) is a member, as in Lua.
            ']' if i > first => {
                out.push(']');
                return Ok((out, i));
            }
            '%' => {
                let next = *chars.get(i + 1).ok_or("a set ends with %")?;
                out.push_str(&escape_class(next, true)?);
                i += 1;
            }
            '-' if i > first && chars.get(i + 1).is_some_and(|n| *n != ']') => out.push('-'),
            _ => push_set_literal(&mut out, c),
        }
        i += 1;
    }
    Err("a set is not closed with ]".to_owned())
}

fn push_literal(out: &mut String, c: char) {
    if regex_syntax_is_meta(c) {
        out.push('\\');
    }
    if c.is_ascii() {
        out.push(c);
    } else {
        out.push_str(&format!("\\x{:02X}", c as u8));
    }
}

fn push_set_literal(out: &mut String, c: char) {
    // Even `&` and `~` can form set operators in a regex (`&&` and `~~`).
    if matches!(c, '\\' | '[' | ']' | '^' | '-' | '&' | '~') {
        out.push('\\');
    }
    if c.is_ascii() {
        out.push(c);
    } else {
        out.push_str(&format!("\\x{:02X}", c as u8));
    }
}

fn regex_syntax_is_meta(c: char) -> bool {
    matches!(
        c,
        '\\' | '.'
            | '+'
            | '*'
            | '?'
            | '('
            | ')'
            | '|'
            | '['
            | ']'
            | '{'
            | '}'
            | '^'
            | '$'
            | '#'
            | '&'
            | '-'
            | '~'
    )
}

#[cfg(test)]
mod tests {
    use regex::bytes::Regex;

    use super::*;

    fn matches(pattern: &str, text: &str) -> bool {
        let translated = lua_pattern_to_regex(pattern).expect("a translatable pattern");
        Regex::new(&translated)
            .unwrap_or_else(|e| panic!("{pattern} -> {translated}: {e}"))
            .is_match(text.as_bytes())
    }

    #[test]
    fn classes_complements_escapes_and_the_lazy_star() {
        assert!(!matches("^.$", "é"));
        assert!(matches("^..$", "é"));
        assert!(matches("^é$", "é"));
        assert!(matches("^%d+$", "042"));
        assert!(!matches("^%D+$", "a1"));
        assert!(matches("^[%u%d_]+$", "A_1"));
        assert!(matches("^%(", "(x"));
        assert!(matches("a%.b", "a.b") && !matches("a%.b", "axb"));
        assert!(matches("^%s*$", " \t"));
        assert!(matches("^%x+$", "beef") && !matches("^%x+$", "beefy"));
        assert!(matches("^a-b$", "aaab") && matches("^a-b$", "b"));
        assert!(matches("^[]]$", "]"));
        assert!(matches("^[a-]$", "-"));
        assert!(matches("x^y$z", "x^y$z"), "anchors only at the ends");
        assert!(matches("^{}|$", "{}|"));
        assert!(
            matches("^*", "*x"),
            "a quantifier with nothing to repeat is a literal"
        );
        assert!(!matches("^*", "x"));
        assert!(matches("^(-)", "-x"));
        assert!(matches("^*-$", "**"), "a literal * repeated by -");
    }
}
