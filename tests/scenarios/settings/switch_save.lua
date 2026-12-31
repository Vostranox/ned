-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- The next menu command sees the accepted scheme, even in the same input batch.
local t = ned.test
t.scheme "emacs"
t.resize(118, 42)
t.open(t.file("memo.txt", "untouched\n"))
t.keys "M-x settings.menu RET K"
t.settle()
t.keys "n C-g S y"
t.settle()
t.expect_text("memo.txt", "untouched\n")
t.expect_echo_match "^Saved 1 setting to .*settings%.toml"
local file = assert(io.open(t.lua("return ned.dirs.config") .. "/settings.toml", "r"))
local saved = file:read("a")
file:close()
t.ok(saved:find('scheme = "ned-adv360"', 1, true), saved)
