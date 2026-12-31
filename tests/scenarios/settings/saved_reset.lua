-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

local t = ned.test
local config = t.lua "return ned.dirs.config"
t.file(config .. "/keys/compact.lua", 'return { inherits = "emacs", options = { ["font.size"] = 18 } }')
t.scheme "emacs"
t.resize(132, 43)
t.keys "M-x settings.menu RET v z 14 RET C-g S y"
t.settle()
t.expect_echo_match "^Saved 1 setting"
t.keys "R y S y"
t.settle()
t.expect_echo_match "^Saved 1 setting"
t.keys "C-g M-x settings.change RET keys.scheme RET compact RET"
t.settle()
t.eq(t.lua "return ned.opt.font.size", 18, "a saved reset follows the new scheme immediately")
