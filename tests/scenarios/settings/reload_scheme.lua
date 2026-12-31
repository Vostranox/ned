-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

local t = ned.test
t.scheme "emacs"
t.resize(120, 42)
local config = t.lua "return ned.dirs.config"
t.keys "M-x settings.menu RET W C-g"
t.eq(t.lua "return ned.opt.keys.key_hints", false)
t.file(config .. "/init.lua", 'ned.opt.keys.scheme = "ned-adv360"\n')
t.keys "M-x settings.reload RET"
t.settle()
t.eq(t.lua [[ return require("ned.layouts").active() ]], "ned-adv360")
t.eq(t.lua "return ned.opt.keys.key_hints", false)
t.keys "M-x settings.menu RET W"
t.eq(t.lua "return ned.opt.keys.key_hints", true)
t.keys "S y"
t.settle()
t.expect_echo_match "^Saved 1 setting to .*settings%.toml$"
local file = assert(io.open(config .. "/settings.toml", "r"))
local text = file:read("a")
file:close()
t.ok(text:find("key_hints = true", 1, true), text)
