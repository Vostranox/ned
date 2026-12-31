-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Terminal typing reaches the shell through both the direct PTY path and the core.

local t = ned.test
t.area_keys()
if t.term.engine() ~= "ghostty" then
  print("term/typing: this build has no terminal engine")
  return
end
local name = t.lua(([[ return ned.terminal.open { cmd = %s, name = "sh" }:buffer().name ]]):format(t.source(t.shell("sh> "))))
t.ok(t.term.wait_screen(name, "sh>", 10000), "the shell prompts")

local typed = t.term.type("e c h o SPC v i a SPC b y p a s s RET")
t.eq(typed.routed, 0, "every key went straight to the terminal")
t.ok(t.term.wait_screen(name, "via bypass\n", 10000), "the bypassed keys echo")

t.keys "e c h o SPC v i a SPC c o r e RET"
t.ok(t.term.wait_screen(name, "via core\n", 10000), "the routed keys echo")
t.eq(t.lua [[ return ned.terminal.list()[1]:state() ]], "char")
