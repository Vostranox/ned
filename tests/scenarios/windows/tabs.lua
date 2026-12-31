-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Tabs preserve separate window layouts through creation, renaming and switching.

local t = ned.test
t.area_keys()
t.keys "C-x t r dev RET"
t.eq(t.lua "return ned.tab.current().name", "dev")
t.keys "C-x t 2"
t.eq(t.lua "return ned.tab.current().index", 2)
t.eq(t.lua "return ned.tab.current().name", "scratch", "named after its buffer")
t.keys "C-x t o C-x t r <backspace> RET"
t.eq(t.lua "return ned.tab.current().name", "scratch", "automatic names can coincide")
t.keys "C-x t r dev RET C-x t o"
t.lua [[ ned.window.current():set_buffer(ned.buffer.create { name = "main.rs" }) ]]
t.eq(t.lua "return ned.tab.current().name", "main.rs", "and following it")
t.keys "C-x 2 C-x 2"
t.eq(t.lua "return #ned.window.list()", 3, "the second tab has three windows")
t.keys "C-x t o"
t.eq(t.lua "return ned.tab.current().name", "dev")
t.eq(t.lua "return #ned.window.list()", 1, "the first tab kept its one window")

t.keys "C-x t o"
t.keys "C-x t <left>"
t.eq(t.lua "return #ned.window.list()", 2, "one split undone")
t.keys "C-x t <left> C-x t <left>"
t.eq(t.lua "return #ned.window.list()", 1)
t.keys "C-x t <right>"
t.eq(t.lua "return #ned.window.list()", 2, "redone")

t.lua [[ ned.tab.new { name = "notes" } ]]
t.eq(#t.lua "return ned.tab.list()", 3)
t.eq(t.lua "return ned.tab.recent()[1].name", "main.rs", "the most recently used other tab first")
t.keys "C-x t 0"
t.eq(t.lua "return ned.tab.current().name", "main.rs", "closing selects the most recently used tab")
t.eq(#t.lua "return ned.tab.list()", 2)

t.keys "C-x t RET dev RET"
t.eq(t.lua "return ned.tab.current().name", "dev", "`tab.switch` finds a tab by its explicit name")
t.keys "C-x t r RET"
t.eq(t.lua "return ned.tab.current().name", "dev", "accepting the selected name keeps it")
t.keys "C-x t r <backspace> RET"
t.eq(t.lua "return ned.tab.current().name", t.lua "return ned.buffer.current().name",
    "an empty name returns the tab to automatic naming")
t.keys "C-x t RET main.rs RET"
t.eq(t.lua "return ned.tab.current().index", 2, "`tab.switch` finds a tab by the name of its buffer")

t.lua [[ ned.tab.new {name="last"}; ned.tab.select(2) ]]
t.keys "C-x t r"
t.type "middle"
t.lua [[ ned.tab.close(1) ]]
t.keys "RET"
t.settle()
t.eq(t.lua "return ned.tab.list()[1].name","middle")
t.eq(t.lua "return ned.tab.list()[2].name","last")

local message = "A name cannot contain control characters"
local refusal = t.lua [[
  local ok, err = pcall(ned.tab.new, { name = "bad\tname" })
  assert(not ok)
  return { err.kind, err.message }
]]
t.eq(refusal[1], "invalid_argument")
t.ok(refusal[2]:find(message, 1, true), refusal[2])
t.lua [[ ned.kill.new("bad\tname") ]]
t.keys "C-x t RET C-y RET"
t.expect_echo(message)
t.eq(#t.lua "return ned.tab.list()", 2)

-- Closing a tab's selected window leaves the tab in the picker.
t.lua [[
  ned.tab.select(2)
  closing = ned.window.current()
  closing:split("right", 24)
  closing:select()
  ned.tab.select(1)
]]
t.keys "C-x t RET"
t.lua [[ closing:close() ]]
t.keys "RET"
t.settle()
t.eq(t.lua "return ned.tab.current().name", "last")

t.lua [[
  ned.tab.select(1)
  ned.tab.close(2)
  ned.spawn(function() ned.buffer.get("scratch"):kill() end)
]]
t.settle()
t.eq(t.buffer("scratch"), nil)
t.keys "C-x t 2"
t.eq(t.lua "return ned.buffer.current().name", "scratch", "a closed scratch is created again")
