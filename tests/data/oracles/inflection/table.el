;;; table.el --- string-inflection's forms and cycles of a table of symbols -*- lexical-binding: t -*-

;; SPDX-License-Identifier: GPL-3.0-or-later
;; Copyright (C) 2026 Vostranox

;; Run with `emacs -Q --batch -l table.el ELPA-FILE' (PROVENANCE.toml): prints one line per symbol, its
;; cells separated by tabs: the symbol, then string-inflection's snake-case, upcase, pascal-case,
;; camel-case, kebab-case and capital-snake-case functions, its all-cycle and its elixir-style cycle.

(load (car command-line-args-left) nil t)
(setq command-line-args-left nil)

(dolist (s '("ThisIsAFunc" "this_is_a_func" "HTTPServer" "myURL2Value" "HTTPServer2Go" "foo_bar" "FOO_BAR"
             "FooBar" "fooBar" "foo-bar" "Foo_Bar" "foo" "FOO" "Foo" "A" "a" "aB" "AB" "ABc" "x2" "x2y" "X2Y"
             "v2Api" "version2" "Ab1C" "foo2bar" "2foo" "foo_2" "foo_2bar" "_foo" "foo_" "__init__" "_FooBar"
             "_foo_bar" "foo__bar" "IOError" "parseHTML" "getHTTPResponseCode" "FOO-BAR" "Foo-Bar" "fooBAR_baz"
             "already_" "XMLHttpRequest" "iPhone" "ǆungla_ǆa" "straße_x" "a_b_c" "A_B_C" "ID" "userID" "UserId"
             "foo_Bar"))
  (princ (mapconcat #'identity
                    (cons s (mapcar (lambda (f) (funcall f s))
                                    '(string-inflection-snake-case-function
                                      string-inflection-upcase-function
                                      string-inflection-pascal-case-function
                                      string-inflection-camel-case-function
                                      string-inflection-kebab-case-function
                                      string-inflection-capital-snake-case-function
                                      string-inflection-all-cycle-function
                                      string-inflection-elixir-style-cycle-function)))
                    "\t"))
  (terpri))

;;; table.el ends here
