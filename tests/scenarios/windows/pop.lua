-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A buffer travels with its point. The original split and the windows around it
-- keep their places, even if another window changed buffer while it was out.
-- ext: pointer

local t = ned.test
t.scheme "ned-adv360"

local function frames()
  return t.lua "return #ned.frame.list()"
end
local function focus(id)
  local current = t.lua "return ned.frame.current().id"
  t.ext("pointer", "focus", current, false)
  t.ext("pointer", "focus", id, true)
  t.settle()
end

local original = t.lua "return ned.frame.current().id"
t.file("draft.txt", "first line\nsecond line\n")
t.file("notes.txt", "notes\n")
t.open "draft.txt"
t.keys "C-x 5 i"
t.expect_echo_match "not popped out"
t.lua [[
  left = ned.window.current()
  right = left:split("right", 24)
  right:select()
  right:set_selections { { head = 14, mark = 11 }, 20 }
]]
local column = t.lua "return right:geometry().col"
t.keys "C-x 5 P"
t.eq(frames(), 2)
local popped = t.lua "return ned.frame.current().id"
t.ok(popped ~= original)
t.eq(t.lua "return ned.buffer.current().name", "draft.txt")
t.eq(t.lua "return ned.window.current():selections()[1].head", 14)
t.eq(t.lua "return ned.window.current():selections()[1].mark", 11)
t.eq(t.lua "return ned.window.current():selections()[2].head", 20)
focus(original)
t.eq(t.lua "return #ned.window.list()", 1)
t.open "notes.txt"
focus(popped)
t.lua [[ ned.window.current():set_selections { 18 } ]]
t.keys "C-x 5 i"
t.eq(frames(), 1)
t.eq(t.lua "return ned.frame.current().id", original)
t.eq(t.lua "return ned.window.current():geometry().col", column)
t.eq(t.lua "return ned.window.current():selections()[1].head", 18)
t.eq(t.lua "return left.buffer.name", "notes.txt")

t.keys "C-x 1"
t.open "notes.txt"
t.keys "C-x 5 P"
popped = t.lua "return ned.frame.current().id"
focus(original)
t.eq(t.lua "return ned.buffer.current().name", "draft.txt")
focus(popped)
t.keys "C-x 5 i"
t.eq(t.lua "return ned.buffer.current().name", "notes.txt")
t.eq(t.lua "return #ned.window.list()", 1)

t.lua [[ ned.display_buffer(ned.buffer.get("draft.txt"), "below", { select = true }) ]]
t.keys "C-x 5 P"
t.open "notes.txt"
t.keys "C-x 5 i"
t.lua [[ ned.window.quit() ]]
t.eq(t.lua "return #ned.window.list()", 2)
t.keys "C-x 0"

t.keys "C-x 3 C-x o C-x 5 P"
popped = t.lua "return ned.frame.current().id"
focus(original)
t.keys "C-x 2 C-x 0"
t.open "draft.txt"
focus(popped)
t.keys "C-x 5 i"
t.eq(t.lua "return #ned.window.list()", 1)
t.eq(t.lua "return ned.buffer.current().name", "notes.txt")

t.keys "C-x 5 P"
popped = t.lua "return ned.frame.current().id"
t.keys "C-x 5 2"
t.keys "C-x 5 2"
local alternate = t.lua "return ned.frame.current().id"
t.keys "C-x 3 C-x o"
t.open "draft.txt"
local last_window = t.lua "return ned.window.current().id"
focus(original)
t.keys "C-x 5 0"
focus(popped)
t.keys "C-x 5 i"
t.eq(frames(), 2)
t.eq(t.lua "return ned.frame.current().id", alternate)
t.eq(t.lua "return ned.window.current().id", last_window)
t.eq(t.lua "return ned.buffer.current().name", "notes.txt")
t.expect_echo_match "original frame is gone"

for _, side in ipairs { "left", "bottom" } do
  t.keys "C-x 1 C-x 3"
  t.lua [[ first = ned.window.list()[1] ]]
  t.lua(([[ ned.display_buffer(ned.buffer.get("draft.txt"), "side",
    { side = %q, width = 20, rows = 4, select = true }) ]]):format(side))
  local before = t.lua "return ned.window.current():geometry()"
  t.keys "C-x 5 P"
  t.eq(frames(), 3)
  t.lua [[ first:close() ]]
  t.keys "C-x 5 i"
  t.eq(frames(), 2)
  t.ok(t.lua(([[ return ned.window.current().id == ned.window.side(%q).id ]]):format(side)))
  local after = t.lua "return ned.window.current():geometry()"
  t.eq(after.cols, before.cols)
  t.eq(after.rows, before.rows)
  t.keys "C-x 0"
end
