-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Reload changes the live configuration, not the starting point of a TOML merge.
local t = ned.test
t.scheme "emacs"
local config = t.lua "return ned.dirs.config"
local path = config .. "/settings.toml"
t.file(path, [[
[prompt.command_layouts]
"buffer.switch" = "list" # first
"command.execute" = "list" # second
]])
t.lua [[ned.opt.prompt.command_layouts = { ["buffer.switch"] = "list", ["command.execute"] = "list" }]]
t.keys "M-x settings.menu RET c C <home> C-k"
t.type "buffer.switch = float, command.execute = float"
t.keys "RET C-g C-g"
t.settle()
t.file(config .. "/init.lua", [[
ned.opt.prompt.command_layouts = { ["buffer.switch"] = "float", ["command.execute"] = "list" }
]])
t.keys "M-x settings.reload RET"
t.settle()
t.eq(t.lua "return ned.opt.prompt.command_layouts['command.execute']", "float")
t.keys "M-x settings.save RET y"
t.settle()
local file = assert(io.open(path, "r"))
local text = file:read("a")
file:close()
t.ok(text:find('"buffer.switch" = "float" # first', 1, true), text)
t.ok(text:find('"command.execute" = "float" # second', 1, true), text)
