-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: term

local t = ned.test
t.scheme "emacs"
if t.term.engine() ~= "ghostty" then return end
t.file("demo/.project", "")
local full = t.file("demo/My File.c", "right\n")
local sub = t.file("demo/sub/File.c", "wrong\n"):gsub("[/\\]File%.c$", "")
local argv = t.script("echo 'My File.c:1:2:TODO'; read x", "'My File.c:1:2:TODO'; [Console]::ReadLine()")
local name = t.lua(([[
  return ned.terminal.open { name = "grep", cmd = %s, cwd = %q, placement = "window" }:buffer().name
]]):format(t.source(argv), sub))
t.ok(t.term.wait_screen(name, "TODO", 10000))
t.keys "M-m ["
t.lua [[
  local w = ned.window.current()
  w:set_selections({assert(w.buffer:text():find("File.c", 1, true)) - 1})
]]
t.keys "M-x terminal.open_link RET"
t.settle()
t.eq(t.lua [[ return ned.buffer.current().path ]], full)
