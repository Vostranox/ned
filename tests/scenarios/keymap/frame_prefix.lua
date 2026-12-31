-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- The prefix argument and its one-shot digit map expire together on a key in another frame.
-- ext: pointer

local t = ned.test
t.scheme "emacs"
t.open(t.file("first.txt", ""))
local first = t.lua "return ned.frame.current().id"
t.keys "C-x 5 2"
t.open(t.file("second.txt", ""))
local second = t.lua "return ned.frame.current().id"
t.ok(first ~= second)
t.keys "C-u"
t.ext("pointer", "focus", second, false)
t.ext("pointer", "focus", first, true)
t.keys "2"
t.expect_text("first.txt", "2")
t.ext("pointer", "focus", first, false)
t.ext("pointer", "focus", second, true)
t.keys "3"
t.expect_text("second.txt", "3")
