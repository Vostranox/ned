-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A Lua command error rolls back edits on both sides of an await and reports its location.

local t = ned.test
t.area_keys()
t.config [[
  ned.command.define("test.boom", {
    doc = "Insert, then fail.",
    run = function(cx)
      cx.buffer:insert("doomed")
      error("boom in a command")
    end,
  })
  ned.command.define("test.late_boom", {
    doc = "Wait, insert, then fail.",
    run = function(cx)
      ned.sleep(5)
      cx.buffer:insert("doomed")
      error("boom after an await")
    end,
  })
  ned.keymap.set("global", "<f6>", "test.boom")
  ned.keymap.set("global", "<f7>", "test.late_boom")
]]
t.type "kept"
t.keys "<f6>"
t.expect_text("scratch", "kept")
t.expect_echo_match "^test%.boom: init%.lua:%d+: boom in a command$"
t.expect_messages "stack traceback:"
t.keys "<f7>"
t.advance(5)
t.expect_text("scratch", "kept")
t.expect_echo_match "boom after an await"
t.type "!"
t.expect_text("scratch", "kept!")
