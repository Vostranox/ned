// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Batch Emacs `indent-region` supplies the Common Lisp, Emacs Lisp and Scheme expectations.
//! Clojure, Fennel and Janet round-trip hand-indented examples.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use std::fs;
use std::path::{Path, PathBuf};

use ned_base::LanguageId;
use ned_lang::Pack;
use ned_lang::indent::Indenter;
use ned_lang::pack;
use ned_lang::syntax::{Overrides, PpssCache, Syntax};
use ned_text::Text;

fn oracles() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/data/oracles/lisp-indent")
}

fn pack(name: &str) -> Pack {
    let builtin = pack::builtin()
        .iter()
        .find(|pack| pack.name() == name)
        .unwrap_or_else(|| panic!("no built-in pack {name}"));
    Pack::parse(LanguageId(0), &builtin.files()).unwrap_or_else(|e| panic!("{e}"))
}

fn indent(name: &str, source: &str) -> String {
    if source.is_empty() {
        return String::new();
    }
    let pack = pack(name);
    let text = Text::from(source);
    let (overrides, cache) = (Overrides::new(), PpssCache::new());
    let syntax = Syntax::new(&text, &pack.def.syntax.syntax, &overrides, &cache);
    let indenter = Indenter::new(&pack.def.indent, &syntax, None);
    let mut lines: Vec<String> = source.split('\n').map(str::to_owned).collect();
    for (line, whitespace) in indenter.region(0, text.line_count() - 1) {
        let line = &mut lines[line as usize];
        *line = format!("{whitespace}{}", line.trim_start_matches([' ', '\t']));
    }
    lines.join("\n")
}

fn against_emacs(dir: &str, ext: &str) {
    let base = oracles().join(dir);
    let input = fs::read_to_string(base.join(format!("input.{ext}"))).expect("the input");
    let expected = fs::read_to_string(base.join(format!("expected.{ext}"))).expect("the oracle");
    let got = indent(dir, &input);
    let differences = differences(&got, &expected);
    assert!(
        differences.is_empty(),
        "{dir}: {} differing lines, ned {}, emacs {}\n{}",
        differences.len(),
        got.lines().count(),
        expected.lines().count(),
        differences.join("\n")
    );
}

#[test]
fn lisp_dialects_indent_like_emacs() {
    for (name, ext) in [("elisp", "el"), ("commonlisp", "lisp"), ("scheme", "scm")] {
        against_emacs(name, ext);
    }
}

fn round_trip(pack: &str, pretty: &str) {
    let flat: String = pretty
        .split('\n')
        .map(|l| l.trim_start_matches(' '))
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(indent(pack, &flat), pretty, "{pack}");
}

#[test]
fn clojure_as_clojure_mode_indents_it() {
    round_trip(
        "clojure",
        r#"(ns demo.core
  (:require [clojure.string :as str]
            [clojure.set :as set]))

(defn greet
  "Says hello."
  [name]
  (let [greeting (str "Hello, " name)
        loud (str/upper-case greeting)]
    (when (seq name)
      (println loud))))

(defn- helper [x]
  (if (pos? x)
    (inc x)
    (dec x)))

(def table {:a 1
            :b 2})

(fn [x]
  (* x x))

(map (fn [x] (inc x))
     [1 2 3])

(some-function
 10
 20)

(cond
  (> 1 2) :greater
  :else :other)

(deftype Point [x y]
  Object
  (toString [this]
    (str x "," y)))

(loop [i 0]
  (when (< i 3)
    (recur (inc i))))

(with-open [r (reader "file")]
  (slurp r))

(letfn [(twice [x]
          (* x 2))
        (thrice [x]
          (* x 3))]
  (twice (thrice 1)))

(try
  (risky)
  (catch Exception e
    (log e))
  (finally
    (cleanup)))"#,
    );
}

#[test]
fn fennel_as_fennel_mode_indents_it() {
    round_trip(
        "fennel",
        r#"(fn square [x]
  (* x x))

(local t {:a 1
          :b 2})

(let [x 1
      y 2]
  (print x y))

(each [_ v (ipairs [1 2 3])]
  (print v))

(when (> 1 0)
  (print "yes"))

(print "a"
       "b")"#,
    );
}

#[test]
fn janet_as_janet_mode_indents_it() {
    round_trip(
        "janet",
        r#"(defn square [x]
  (* x x))

(def table @{:a 1
             :b 2})

(let [x 1
      y 2]
  (print x y))

(each v [1 2 3]
  (print v))

(if (> 1 0)
    (print "yes")
  (print "no"))

# A comment.
(print "a"
       "b")"#,
    );
}

fn differences(got: &str, expected: &str) -> Vec<String> {
    let mut a = got.lines();
    let mut b = expected.lines();
    let mut differences = Vec::new();
    for index in 1.. {
        match (a.next(), b.next()) {
            (None, None) => break,
            (g, e) if g != e => differences.push(format!("line {index}: ned {g:?}, emacs {e:?}")),
            _ => {}
        }
    }
    differences
}
