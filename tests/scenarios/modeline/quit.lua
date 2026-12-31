-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A busy Lua mode-line segment can be interrupted without blocking later updates.

local t = ned.test
t.area_keys()
t.config [[
  ned.option.define { name = "test.trigger", type = ned.t.int, default = 0, doc = "Fires the spinner." }
  ned.modeline.segment {
    name = "user.spin", deps = { "option.changed:test.trigger" },
    render = function()
      if ned.opt.test.trigger == 0 then return "calm" end
      local x = 0
      while true do x = x + 1 end
    end,
  }
]]
t.settle()
t.ok(t.lua "return ned.modeline.format()":find("calm"), "computed once")
local cg = t.interrupt_when_busy(30)
t.lua "ned.opt.test.trigger = 1"
t.settle()
t.expect_stopped_within(cg, 50)
t.expect_echo "Cancelled"
t.ok(t.lua "return ned.modeline.format()":find("calm"), "the segment keeps what it showed")
t.type "ok"
t.settle()
t.expect_text("scratch", "ok")
t.eq(t.lua "return 40 + 2", 42, "the VM answers")
