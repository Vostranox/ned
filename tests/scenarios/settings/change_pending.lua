-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- A session override must not replace an unsaved edit in settings.change.
local t = ned.test
t.scheme "emacs"
t.keys "M-x settings.change RET frame.opacity RET 80 RET"
t.lua [[ ned.opt.frame.opacity = 75 ]]
t.keys "M-x settings.change RET frame.opacity RET"
local prompt = t.lua "return ned.buffer.current():text()"
t.ok(prompt:find("unsaved 80", 1, true) and prompt:find("0-100", 1, true), prompt)
t.keys "C-g"
t.eq(t.lua "return ned.opt.frame.opacity", 75)

t.keys "M-x settings.change RET prompt.command_layouts RET C-a C-k"
t.type "buffer.switch = float"
t.keys "RET"
t.lua [[ ned.opt.prompt.command_layouts = { ["buffer.switch"] = "list" } ]]
t.keys "M-x settings.change RET prompt.command_layouts RET"
prompt = t.lua "return ned.buffer.current():text()"
t.ok(prompt:find("unsaved", 1, true) and prompt:find("buffer%.switch = float$"), prompt)
t.keys "RET"
t.eq(t.lua "return ned.opt.prompt.command_layouts['buffer.switch']", "list")

t.keys "M-x settings.change RET prompt.command_layouts RET"
t.type ", command.execute = inline"
t.keys "RET"
t.eq(t.lua "return ned.opt.prompt.command_layouts['buffer.switch']", "float")
t.eq(t.lua "return ned.opt.prompt.command_layouts['command.execute']", "inline")
t.keys "M-x settings.save RET y"
t.settle()
local file = assert(io.open(t.lua("return ned.dirs.config") .. "/settings.toml", "r"))
local saved = file:read("a")
file:close()
t.ok(saved:find("opacity = 80", 1, true), saved)
t.ok(saved:find('"buffer.switch" = "float"', 1, true), saved)
t.eq(t.lua "return ned.opt.frame.opacity", 75)
