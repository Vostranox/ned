-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Spawned Lua tasks return results through await and support cooperative cancellation.

local t = ned.test
t.area_keys()
t.config [[
  ned.command.define("test.await", {
    doc = "Insert what a task returns.",
    run = function(cx)
      local task = ned.spawn(function()
        ned.sleep(20)
        return "done", 42
      end)
      local word, number = task:await()
      cx.buffer:insert(word .. number)
    end,
  })
  ned.command.define("test.start", {
    doc = "Start a long detached task.",
    run = function()
      long = ned.spawn(function()
        local ok, err = pcall(ned.sleep, 100000)
        outcome = ok and "slept" or tostring(err)
      end, { detached = true, name = "test.long" })
    end,
  })
  ned.command.define("test.stop", { doc = "Cancel the long task.", run = function() long:cancel() end })
  ned.command.define("test.fail", {
    doc = "Start a task that fails.",
    run = function() ned.spawn(function() error("task boom") end, { name = "test.failing" }) end,
  })
  ned.keymap.set("global", "<f5>", "test.await")
  ned.keymap.set("global", "<f6>", "test.start")
  ned.keymap.set("global", "<f7>", "test.stop")
  ned.keymap.set("global", "<f8>", "test.fail")
]]
t.keys "<f5>"
t.advance(20)
t.expect_text("scratch", "done42")

t.keys "<f6>"
t.eq(t.lua "return long.done", false, "the long task runs")
t.keys "<f7>"
t.settle()
t.eq(t.lua "return long.done", true, "the cancelled task ended")
t.ok(t.lua("return outcome"):find("cancelled", 1, true), "its sleep failed with cancelled")

t.keys "<f8>"
t.expect_messages "test%.failing: .*task boom"

t.config([[
  ned.command.define("test.cycle", {
    doc = "Spawn a task whose result refers back to its handle.",
    run = function()
      local obj = {}
      obj.task = ned.spawn(function() return obj end)
      weak = setmetatable({ obj }, { __mode = "v" })
    end,
  })
  ned.command.define("test.await_late", {
    doc = "Await a detached task that fails later.",
    run = function()
      local late = ned.spawn(function()
        ned.sleep(50)
        error("late boom")
      end, { detached = true, name = "test.late" })
      late:await()
    end,
  })
  ned.command.define("test.sleep_long", {
    doc = "Sleep longer than the clock reaches.",
    run = function() too_long = tostring(select(2, pcall(ned.sleep, 1e300))) end,
  })
  ned.keymap.set("global", "<f9>", "test.cycle")
  ned.keymap.set("global", "<f10>", "test.await_late")
  ned.keymap.set("global", "<f11>", "test.sleep_long")
]], "local.lua")
t.keys "<f9>"
t.settle()
local collected = t.lua "collectgarbage() collectgarbage() return weak[1] == nil"
t.eq(collected, true, "the result and the handle it refers to were collected")

t.keys "<f10>"
t.interrupt()
t.expect_echo "Cancelled"
t.advance(50)
t.expect_messages "test%.late: .*late boom"

t.keys "<f11>"
t.ok(t.lua("return too_long"):find("not a duration", 1, true), t.lua "return too_long")
