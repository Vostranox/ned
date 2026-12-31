-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

local t = ned.test
t.scheme "emacs"
t.open(t.file("other.txt", "NOTES\n"))
t.settle()
t.keys "C-x 3 C-x o"
t.file("book/.project", "")
t.file("book/.ned/project.toml", '[[tasks]]\nname="demo"\ncmd="echo demo"\n')
t.open(t.file("book/start.txt", "BOOK\n"))
t.settle()
t.keys "M-v"
t.settle()
t.ok(t.buffer("project trust: book"), t.screen())
t.keys "C-c C-c"
t.settle()
t.type "Chapter "
t.expect_text("start.txt", "Chapter BOOK\n")
t.expect_text("other.txt", "NOTES\n")
t.eq(t.lua "return #ned.window.list()", 2)
