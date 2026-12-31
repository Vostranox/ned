-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A password pasted from another application stays out of the kill ring.
-- ext: clip

local t = ned.test
t.area_keys()
local ok, err = t.config [[
  ned.command.define("test.password", {
    doc = "Read a password.",
    run = function()
      matched = ned.prompt.text { prompt = "Password: ", masked = true } == "first-pass"
    end,
  })
  ned.keymap.set("global", "<f5>", "test.password")
  ned.keymap.set("global", "<f6>", "edit.yank")
  ned.keymap.set("global", "<f7>", "clipboard.paste")
]]
t.ok(ok, err)
t.lua [[ ned.kill.new("ordinary") ]]

t.keys "<f5>"
t.settle()
t.ext("clip", "copy_elsewhere", "first-pass")
t.keys "<f6>"
t.settle()
t.eq(t.buffer("Minibuf-1"), "Password: **********")
t.keys "RET"
t.settle()
t.ok(t.lua "return matched", "the prompt got the original text")
t.eq(t.lua "return (ned.kill.get())", "ordinary")

t.keys "<f5>"
t.settle()
t.ext("clip", "copy_elsewhere", "second")
t.keys "<f7>"
t.settle()
t.eq(t.buffer("Minibuf-1"), "Password: ******")
t.keys "C-g"
t.settle()
t.lua [[ ned.kill.new("after") ]]
local ring = t.ext("clip", "state").ring
t.eq(table.concat(ring, "|"), "after|ordinary", "the next copy cannot import either password")
