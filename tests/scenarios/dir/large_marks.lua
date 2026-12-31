-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

local t = ned.test
t.scheme "emacs"

for i = 1, 600 do t.file(("many/f%03d"):format(i), "") end
t.open "many"
t.settle()
t.keys "t n"
t.eq(#t.lua "return ned.dir.marked()", 600)
t.settle()
local function at_point()
  return t.lua [[
    local v = ned.view.current()
    local at = v:selections()[1].head
    return v.buffer:text(at, at + 4)
  ]]
end
t.eq(at_point(), "f002", "navigation survives the redraw")
local function drawn()
  return t.lua [[
    local b = ned.buffer.current()
    return select(2, b:text(0, b:len()):gsub("\n%* ", ""))
  ]]
end
t.eq(drawn(), 600)
t.keys "U"
t.settle()
t.eq(#t.lua "return ned.dir.marked()", 0)
t.eq(at_point(), "f002")
t.eq(drawn(), 0)

t.keys "m t t"
t.settle()
local marked = t.lua "return ned.dir.marked()"
t.eq(#marked, 1, "two toggles over an incremental edit must restore the original selection")
t.ok(marked[1]:match("f002$"))
t.eq(drawn(), 1)
