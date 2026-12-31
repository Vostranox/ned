-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Restoring a window configuration recovers the tab's layout, buffers and view positions.

local t = ned.test
t.area_keys()
t.file("a.txt", "alpha\nbeta\n")
t.file("b.txt", "bee\n")
t.open "a.txt"
t.keys "C-x 3 C-x o"
t.open "b.txt"
t.keys "C-x o"
t.lua [[
  left, right = ned.window.list()[1], ned.window.list()[2]
  right:set_selections({ 2 })
  saved = ned.window.config()
]]
t.eq(t.lua "return table.concat(saved:buffers(), ',')", "a.txt,b.txt")
t.ok(t.lua "return ned.window.current() == left", "back in the left window")

t.keys "C-x 1"
t.eq(t.lua "return #ned.window.list()", 1, "one window left")

t.ok(t.lua "return ned.window.restore(saved)", "restored")
t.eq(t.lua "return #ned.window.list()", 2, "both windows are back")
t.eq(t.lua "return ned.window.list()[1].buffer.name", "a.txt")
t.eq(t.lua "return ned.window.list()[2].buffer.name", "b.txt")
t.eq(t.lua "return ned.window.list()[2]:selections()[1].head", 2, "the selections came back")
t.eq(t.lua "return ned.window.list()[2]:geometry().cols", 40, "side by side, half each")
t.eq(t.lua "return ned.window.current().buffer.name", "a.txt", "the selected window too")

t.keys "C-x t <left>"
t.eq(t.lua "return #ned.window.list()", 1, "the tab's history undoes the restore")
t.keys "C-x t <right>"
t.eq(t.lua "return #ned.window.list()", 2, "and redoes it")

t.keys "C-x 1 C-x 1 C-x t <left>"
t.eq(t.lua "return #ned.window.list()", 2, "a second delete-others adds no history step")

t.lua [[
  local w = ned.window.current()
  local b = ned.buffer.create { name = "draft", text = "one two" }
  w:set_buffer(b)
  w:set_selections({ 1, 5 })
  saved = ned.window.config()
  w:set_selections({ 0 })
  b:insert(0, "a ")
]]
t.ok(t.lua "return ned.window.restore(saved)")
t.eq(t.lua "return #ned.window.current():selections()", 2)
t.eq(t.lua "return ned.window.current():selections()[1].head", 3)
t.eq(t.lua "return ned.window.current():selections()[2].head", 7)
