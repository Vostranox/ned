-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: watch

-- A reload during the replacement prompt must leave new lines outside the preview alone.
local t = ned.test
t.scheme "emacs"
local path = t.file("notes.txt", "one\none\n")
t.open "notes.txt"
t.ok(t.ext("watch", "wait_idle"))
t.settle()
t.keys "C-s o n e C-s M-%"

local incoming = "one\none\none more\n"
t.file("notes.txt", incoming)
t.ext("watch", "inject", path, "modified")
t.ok(t.ext("watch", "wait_idle"))
t.settle()
t.expect_text("notes.txt", incoming)
t.keys "z"
t.settle()
local _, previews = t.screen():gsub("onez", "")
t.eq(previews, 1, "only the second match has a preview")
t.keys "RET !"
t.expect_text("notes.txt", "one\nz\none more\n")
t.keys "M-x undo.undo RET"
t.expect_text("notes.txt", incoming)
