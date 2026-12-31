-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A session command can override the live setting while the menu edit awaits Save.
local t = ned.test
t.scheme "emacs"
t.resize(120, 42)
local config = t.lua "return ned.dirs.config"
t.keys "M-x settings.menu RET l C-g"
t.settle()
t.eq(t.lua "return ned.opt.lsp.enable", true)
t.keys "M-x lsp.disable RET"
t.settle()
t.eq(t.lua "return ned.opt.lsp.enable", false)
t.file(config .. "/init.lua", "ned.opt.font.size = 16\n")
t.keys "M-x settings.reload RET"
t.settle()
t.eq(t.lua "return ned.opt.lsp.enable", false)
t.keys "M-x settings.menu RET"
t.ok(t.buffer("menu"):find("l  enable on *", 1, true), t.buffer("menu"))
t.keys "S y"
t.settle()
local file = assert(io.open(config .. "/settings.toml", "r"))
local text = file:read("a")
file:close()
t.ok(text:find("[lsp]\nenable = true", 1, true), text)
t.eq(t.lua "return ned.opt.lsp.enable", false)
t.ok(t.buffer("menu"):find("l  enable off", 1, true), t.buffer("menu"))
