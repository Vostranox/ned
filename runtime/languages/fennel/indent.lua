-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
--
-- Ported from fennel-mode's `fennel-indent-function` properties, with a few changed and more added:
-- Fennel indentation, by Emacs's `lisp-indent-function` rules. A number counts the form's distinguished
-- arguments. "defun" marks a body after the first line. The elements of `[]` and `{}` line up one column
-- after the bracket.

return {
  style = "elisp",
  data_brackets = true,
  forms = {
    ["fn"] = "defun",
    ["lambda"] = "defun",
    ["λ"] = "defun",
    ["macro"] = "defun",
    ["macros"] = 0,
    ["do"] = 0,
    ["let"] = 1,
    ["when"] = 1,
    ["when-let"] = 1,
    ["if-let"] = 1,
    ["while"] = 1,
    ["for"] = 1,
    ["each"] = 1,
    ["case"] = 1,
    ["case-try"] = 1,
    ["match"] = 1,
    ["match-try"] = 1,
    ["with-open"] = 1,
    ["collect"] = 1,
    ["icollect"] = 1,
    ["fcollect"] = 1,
    ["accumulate"] = 1,
    ["faccumulate"] = 1,
    ["doto"] = 1,
    ["eval-compiler"] = 0,
    ["import-macros"] = 0,
  },
}
