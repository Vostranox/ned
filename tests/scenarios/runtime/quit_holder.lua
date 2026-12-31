-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Interrupting a sleeping command cancels its pending edit and consumes the interrupt key.
-- requires: lua54 (`<close>`)

local t = ned.test
t.area_keys()
t.config [[
  closed = false
  ned.command.define("test.sleepy_insert", {
    doc = "Insert A after a second.",
    run = function(cx)
      local guard <close> = setmetatable({}, { __close = function() closed = true end })
      ned.sleep(1000)
      cx.buffer:insert("A")
    end,
  })
  ned.keymap.set("global", "<f9>", "test.sleepy_insert")
]]
t.keys "<f9>"
t.interrupt()
t.expect_echo "Cancelled"
t.settle()
t.expect_text("scratch", "")
t.eq(t.lua "return closed", true, "the command unwound through its <close> handler")
t.keys "b"
t.expect_text("scratch", "b")
