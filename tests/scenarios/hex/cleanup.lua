-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

local t = ned.test
t.area_keys()
t.config [[
  ned.keymap.set("global", "<f9>", "hex.mode")
  ned.keymap.set("global", "<f6>", "buffer.kill_others")
]]
t.open(t.file("bytes.txt", "abc"))
t.settle()
t.keys "<f9>"
t.settle()
t.type "4"
t.lua [[ ned.buffer.current().kind = "bytes" ]]
t.keys "C-c C-c"
t.settle()
local edited = t.buffer("bytes.txt (hex)")
for _ = 1, 2 do
  t.keys "<f6>"
  t.settle()
  t.ok(t.screen():find("has unsaved bytes; kill anyway?", 1, true), t.screen())
  t.keys "n"
  t.settle()
  t.expect_text("bytes.txt (hex)", edited)
end
