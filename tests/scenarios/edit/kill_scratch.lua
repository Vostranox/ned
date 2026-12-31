-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Killing a scratch buffer respects the modified-buffer prompt.

local t = ned.test
t.area_keys()
t.config [[
  ned.keymap.set("global", "<f6>", "buffer.kill_others")
  ned.opt.buffers.kill_others_keep = {}
]]

local function keep()
  t.ok(t.screen():find("Buffer scratch modified; kill anyway? (y, n, s)", 1, true), t.screen())
  t.keys "n"
  t.expect_text("scratch", "notes")
end

t.type "notes"
t.lua [[ ned.buffer.current().role = "tool" ]]
t.keys "C-x k RET"
keep()
t.lua [[ ned.buffer.current().role = "scratch" ]]
t.keys "C-x k RET s"
t.ok(t.screen():find("Write file", 1, true), t.screen())
t.keys "C-g"
t.expect_text("scratch", "notes")
t.keys "C-x 4 0"
keep()
t.open(t.file("main.txt", "main\n"))
t.keys "<f6>"
keep()
t.lua [[
  local output = ned.buffer.create { name = "output" }
  output:insert(0, "from Lua")
]]
t.keys "<f6> y"
t.eq(t.buffer("output"), nil)
t.eq(t.buffer("scratch"), nil)

t.open(t.file("second.txt", "second\n"))
t.keys "C-x C-b"
t.keys "* t x"
t.eq(t.buffer("main.txt"), nil)
t.eq(t.buffer("second.txt"), nil)
t.ok(t.buffer("Messages"), "Messages survives without stopping the other kills")
