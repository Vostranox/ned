-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Event handlers run after the command in priority order, breaking ties by registration order.

local t = ned.test
t.area_keys()
t.config [[
  order = {}
  local function add(what) return function() order[#order + 1] = what end end
  ned.on("test.ping", add("low"), { priority = -10 })
  ned.on("test.ping", add("first"))
  ned.on("test.ping", add("high"), { priority = 50 })
  ned.on("test.ping", add("once"), { once = true })
  removed = ned.on("test.ping", add("removed"))
  removed:remove()
  ned.command.define("test.ping", { doc = "Ping.", run = function() ned.emit("test.ping", true) end })
  ned.keymap.set("global", "<f5>", "test.ping")

  changes = {}
  ned.on("buffer.changed", function(ev)
    local c = ev.changes
    local from, to = c:range(c:count())
    changes[#changes + 1] = ("%s %d edits, last %d..%d %q (%s, replaced %d)"):format(
      ev.buffer.name, c:count(), from, to, c:text(c:count()), c:origin(1), c:replaced(1))
  end, { buffer = ned.buffer.current() })

  slept = {}
  ned.on("test.later", function(ev)
    ned.sleep(10)
    slept[#slept + 1] = ev.data
  end, { async = true })
  ned.command.define("test.later", { doc = "Later.", run = function() ned.emit("test.later", "woke") end })
  ned.keymap.set("global", "<f6>", "test.later")

  failures = 0
  ned.on("test.fail", function() failures = failures + 1; error("handler bug") end)
  ned.command.define("test.fail", { doc = "Fail.", run = function() ned.emit("test.fail", 0) end })
  ned.keymap.set("global", "<f7>", "test.fail")
]]

t.keys "<f5> <f5>"
t.eq(t.lua 'return table.concat(order, " ")', "high first once low high first low")

t.type "ab"
t.keys "DEL"
t.eq(t.lua 'return table.concat(changes, "; ")',
  'scratch 2 edits, last 1..2 "b" (user, replaced 0); scratch 1 edits, last 1..1 "" (user, replaced 1)',
  "typed-ahead keys of one batch arrive as one event; a deletion replaces one byte")

t.keys "<f6>"
t.eq(t.lua "return #slept", 0, "the async handler sleeps")
t.advance(10)
t.eq(t.lua "return slept[1]", "woke")

t.keys "<f7> <f7> <f7> <f7>"
t.eq(t.lua "return failures", 3, "disabled after three failures in a row")
t.expect_messages "disabled after 3 failures in a row"
