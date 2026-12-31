// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The vectors capture Emacs rect.el behaviour in character offsets. See `PROVENANCE.toml`.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "the test reads its vectors on its own thread, not the core"
)]

/// Keep the `rect` module so the `rect::` test filter includes these integration tests.
mod rect {
    use std::fs;
    use std::path::Path;
    use std::sync::Arc;

    use ned_core::select::rect::{Indent, Rect, corners, extract, kill, pieces, yank};
    use ned_text::{ChangeSet, Text};
    use serde_json::Value;

    /// The TAB stops of the vectors (`tab-width` in `rect.el`).
    const TAB_WIDTH: u32 = 4;

    fn cases() -> Vec<Value> {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/scenarios/rect/oracle/rect.json");
        let source = fs::read_to_string(&path).expect("the vectors");
        match serde_json::from_str(&source).expect("JSON") {
            Value::Array(cases) => cases,
            other => panic!("the vectors are a list, not {other}"),
        }
    }

    fn cases_of(command: &str) -> Vec<Value> {
        let found: Vec<Value> = cases()
            .into_iter()
            .filter(|c| c["input"]["command"] == command)
            .collect();
        assert!(!found.is_empty(), "no case of {command}");
        found
    }

    fn byte_of(name: &str, text: &str, chars: &Value) -> usize {
        let n = usize::try_from(chars.as_u64().expect("a position")).expect("small");
        text.char_indices()
            .map(|(i, _)| i)
            .chain(std::iter::once(text.len()))
            .nth(n)
            .unwrap_or_else(|| panic!("{name}: character {n} past the end"))
    }

    fn strings(v: &Value) -> Vec<Arc<str>> {
        v.as_array()
            .map(|parts| {
                parts
                    .iter()
                    .map(|p| Arc::from(p.as_str().expect("a string")))
                    .collect()
            })
            .unwrap_or_default()
    }

    struct Start {
        name: String,
        text: String,
        head: usize,
        mark: Option<usize>,
        indent: Indent,
        prefix: bool,
    }

    fn start(case: &Value) -> Start {
        let input = &case["input"];
        let text = input["text"].as_str().expect("a text").to_owned();
        let name = case["name"].as_str().expect("a name");
        Start {
            name: name.to_owned(),
            head: byte_of(name, &text, &input["point"]),
            mark: (!input["mark"].is_null()).then(|| byte_of(name, &text, &input["mark"])),
            indent: Indent {
                tab_width: TAB_WIDTH,
                tabs: input["tabs"] == true,
            },
            prefix: !input["prefix"].is_null(),
            text,
        }
    }

    fn changed(text: &str, change: &ChangeSet) -> String {
        let mut t = Text::from(text);
        change.apply(&mut t);
        t.slice(0..t.len()).to_string()
    }

    fn expect(s: &Start, state: &Value, text: &str, head: usize, mark: usize) {
        assert_eq!(text, state["text"].as_str().expect("a text"), "{}: text", s.name);
        assert_eq!(head, byte_of(&s.name, text, &state["point"]), "{}: point", s.name);
        assert_eq!(mark, byte_of(&s.name, text, &state["mark"]), "{}: mark", s.name);
    }

    #[test]
    fn killing_matches_emacs() {
        for case in cases_of("kill-rectangle") {
            let s = start(&case);
            let state = &case["states"][0];
            let mark = s.mark.expect("a mark");
            let source = Text::from(s.text.as_str());
            if case["input"]["read_only"] == true {
                let copied = extract(&source, s.head, mark, TAB_WIDTH);
                assert_eq!(copied, strings(&state["killed"]), "{}: copied", s.name);
                continue;
            }
            let (edit, killed) = kill(&source, s.head, mark, TAB_WIDTH, s.prefix);
            assert_eq!(killed, strings(&state["killed"]), "{}: killed", s.name);
            let text = changed(&s.text, &edit.change);
            expect(&s, state, &text, edit.head, edit.mark);
        }
    }

    #[test]
    fn yanking_matches_emacs() {
        for case in cases_of("yank-rectangle") {
            let s = start(&case);
            let state = &case["states"][0];
            let lines = strings(&case["input"]["killed"]);
            let edit = yank(
                &Text::from(s.text.as_str()),
                s.head,
                &lines,
                s.indent,
                "\n",
                &ned_base::CancelToken::detached(),
            )
            .expect("small rectangle");
            let text = changed(&s.text, &edit.change);
            expect(&s, state, &text, edit.head, edit.mark);
        }
    }

    /// Skip wider blocks because typing replaces each cursor's piece.
    #[test]
    fn typing_into_a_block_without_width_matches_emacs() {
        let mut replayed = 0;
        for case in cases_of("string-insert-rectangle") {
            if case["input"]["read_only"] == true || case["input"]["tabs"] == true {
                continue;
            }
            let s = start(&case);
            let text = Text::from(s.text.as_str());
            let block = Rect::of(&text, s.head, s.mark.expect("a mark"), TAB_WIDTH);
            if block.left != block.right {
                continue;
            }
            let string = case["input"]["string"].as_str().expect("a string");
            let mut typed = s.text.clone();
            let cut: Vec<_> = pieces(&text, block, TAB_WIDTH).collect();
            for piece in cut.into_iter().rev() {
                let pad = " ".repeat(piece.short as usize);
                typed.replace_range(piece.range, &format!("{pad}{string}"));
            }
            assert_eq!(
                typed,
                case["states"][0]["text"].as_str().expect("a text"),
                "{}",
                s.name
            );
            replayed += 1;
        }
        assert!(replayed > 0, "no case of a block without width");
    }

    #[test]
    fn corner_presses_match_emacs() {
        for case in cases_of("rectangle-exchange-point-and-mark") {
            if !case["input"]["prefix"].is_null() {
                continue;
            }
            let s = start(&case);
            let text = Text::from(s.text.as_str());
            let (mut head, mut mark) = (s.head, s.mark.expect("a mark"));
            let states = case["states"].as_array().expect("the presses");
            for (press, state) in states.iter().enumerate() {
                // A repeated press ends as `exchange-point-and-mark`, so the one after it is no repeat.
                (head, mark) = corners(&text, head, mark, TAB_WIDTH, press % 2 == 1);
                expect(&s, state, &s.text, head, mark);
            }
        }
    }
}
