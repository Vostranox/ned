-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
--
-- Ported from janet-mode's table of forms (`janet--set-indentation`), with a few changed and more added:
-- Janet indentation, by Emacs's `lisp-indent-function` rules. A number counts the form's distinguished
-- arguments. "defun" marks a body after the first line. The elements of `[]` and `{}` line up one column
-- after the bracket. Comment lines starting with one `#` (`comment-add` 0) or at least three keep their
-- indentation.

return {
  style = "elisp",
  data_brackets = true,
  lone_comment = "keep",
  forms = {
    ["def"] = "defun",
    ["def-"] = "defun",
    ["defn"] = "defun",
    ["defn-"] = "defun",
    ["defmacro"] = "defun",
    ["defmacro-"] = "defun",
    ["fn"] = "defun",
    ["var"] = "defun",
    ["var-"] = "defun",
    ["do"] = 0,
    ["upscope"] = 0,
    ["if"] = 2,
    ["if-let"] = 2,
    ["if-not"] = 2,
    ["when"] = 1,
    ["when-let"] = 1,
    ["unless"] = 1,
    ["let"] = 1,
    ["while"] = 1,
    ["loop"] = 1,
    ["seq"] = 1,
    ["tabseq"] = 1,
    ["generate"] = 1,
    ["each"] = 2,
    ["eachp"] = 2,
    ["eachk"] = 2,
    ["eachy"] = 2,
    ["for"] = 3,
    ["forv"] = 3,
    ["case"] = 1,
    ["match"] = 1,
    ["try"] = 1,
    ["with"] = 1,
    ["with-dyns"] = 1,
    ["with-syms"] = 1,
    ["with-vars"] = 1,
    ["label"] = 1,
    ["prompt"] = 1,
    ["edefer"] = 1,
    ["defer"] = 1,
  },
}
