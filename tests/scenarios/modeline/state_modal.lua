-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

local t = ned.test
t.scheme "ned-adv360"
local file = t.file("a.txt", "one\n")
t.open(file)

local function letter(want)
  local bar = t.lua "return ned.modeline.format()"
  t.eq(bar:match("^ ([A-Z])  "), want, bar)
end

letter "N"
t.lua [[ ned.modal.enter("insert") ]]
letter "I"
t.lua(("ned.dir.open(%q)"):format(file:match("^(.*)/a%.txt$")))
t.settle()
letter "S"

-- Switching schemes removes the starting states. A key counts only while its prefix is reachable.
t.lua [[ ned.opt.keys.scheme = "emacs" ]]
t.settle()
t.lua [[
  ned.modal.enter("special")
  local tools = ned.keymap.define("tools")
  ned.keymap.set(tools, "x", "modal.normal_toggle")
]]
letter(nil)
t.lua [[ prefix = ned.keymap.set("global", "<f9>", ned.keymap.ref("tools")) ]]
letter "S"
t.lua [[ prefix:remove() ]]
letter(nil)

-- A live normal state in another buffer also makes the distinction useful.
t.lua [[ ned.modal.enter("normal", ned.buffer.get("a.txt")) ]]
letter "S"
t.lua [[ ned.modal.enter("modeless", ned.buffer.get("a.txt")) ]]
letter(nil)

-- A normal state supplied by init.lua works even with the Emacs scheme.
local ok, err = t.config(t.key_example "modal")
t.ok(ok, err)
t.settle()
letter "S"
