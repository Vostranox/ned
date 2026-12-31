-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

local t = ned.test
t.scheme "emacs"
t.resize(118, 42)
local config = t.lua "return ned.dirs.config"
t.keys "M-x settings.menu RET v z 18 RET C-g C-g"
t.settle()
t.file(config .. "/init.lua", "ned.opt.font.size = 16\n")
t.keys "M-x settings.reload RET"
t.settle()
t.keys "M-x settings.menu RET v"
t.ok(t.screen():find("size 18 *", 1, true), t.screen())
t.eq(t.lua "return ned.opt.font.size", 18)
t.keys "C-g S y"
t.settle()
t.expect_echo_match "init%.lua:1 also sets font%.size and wins at startup$"
local file = assert(io.open(config .. "/settings.toml", "r"))
local saved = file:read("a")
file:close()
t.ok(saved:find("size = 18", 1, true), saved)
