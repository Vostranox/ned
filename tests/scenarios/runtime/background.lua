-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A command still hears quit after its input gate opens. A spawned task left behind does not.

local t = ned.test
t.area_keys()
t.config [[
  ned.command.define("test.sleepy_insert", {
    doc = "Insert A after a second.",
    run = function(cx)
      ned.sleep(1000)
      cx.buffer:insert("A")
    end,
  })
  ned.keymap.set("global", "<f9>", "test.sleepy_insert")
  ned.command.define("test.start_sleep", {
    doc = "Start a task that outlives the command.",
    run = function()
      ned.spawn(function() ned.sleep(1000) finished = true end)
      ned.sleep(300)
    end,
  })
  ned.keymap.set("global", "<f8>", "test.start_sleep")
]]

t.keys "<f9> b"
t.advance(200)
t.expect_text("scratch", "b")
t.expect_messages "^⋯ test%.sleepy_insert$"
t.interrupt()
t.advance(800)
t.expect_text("scratch", "b")

t.keys "<f8>"
t.advance(200)
t.advance(100)
t.interrupt()
t.advance(700)
t.eq(t.lua "return finished", true)

t.keys "<f9>"
t.lua [[ ned.spawn(function() answer = ned.prompt.yes_no("Proceed?") end) ]]
t.advance(200)
t.ok(t.screen():find("Proceed?", 1, true), "the background notice leaves the question visible")
t.keys "y"
t.eq(t.lua "return answer", true)
t.advance(800)
t.expect_text("scratch", "bA")
