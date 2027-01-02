-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- Line jumps preview a typed position or select a labelled row in a visible window.

local t = ned.test
t.area_keys()
t.config [[
  ned.keymap.set("global", "<f5>", "jump.line")
]]

local function point()
  return t.lua "return ned.window.current():selections()[1].head"
end

local function line_col()
  return t.lua [[
    local w = ned.window.current()
    local p = w.buffer:line_col(w:selections()[1].head)
    return p.line .. ":" .. p.col
  ]]
end

local function highlights()
  return t.lua [[
    local w = ned.window.current()
    return #ned.decor.namespace("goto-preview"):get(w.buffer, { view = w })
  ]]
end

local lines = {}
for i = 1, 10 do
  lines[#lines + 1] = (i == 3 and "    indented " or "line ") .. i
end
t.lua(("ned.buffer.current():insert(0, %q)"):format(table.concat(lines, "\n") .. "\n"))
t.lua "ned.window.current():set_selections({ 0 })"

t.keys "M-g g"
t.ok(t.screen():find("Go to line", 1, true), "the prompt")
t.type "5"
t.eq(line_col(), "5:0", "the preview")
t.type ":3"
t.eq(line_col(), "5:3")
t.keys "RET"
t.eq(line_col(), "5:3")
t.eq(t.lua "return ned.window.current():selections()[1].mark", 0, "the mark where point was")

t.keys "M-g g"
t.type "8"
t.eq(line_col(), "8:0")
t.eq(highlights(), 1)
t.keys "DEL"
t.eq(line_col(), "5:3", "clearing the answer restores the starting point")
t.eq(highlights(), 0)
t.type "7:1"
t.eq(line_col(), "7:1")
t.type "x"
t.eq(line_col(), "5:3", "invalid input drops the stale preview")
t.eq(highlights(), 0)
t.keys "DEL"
t.eq(line_col(), "7:1", "correcting the answer resumes the preview")
t.eq(highlights(), 1)
t.keys "C-g"
t.eq(line_col(), "5:3", "back where it was")
t.eq(highlights(), 0)

t.keys "M-g g"
t.type "x"
t.keys "RET"
t.expect_messages "Enter a number%."
t.ok(t.screen():find("Go to line", 1, true), "asked again")
t.type "99"
t.keys "RET"
t.eq(point(), t.lua "return ned.window.current().buffer:len()")

t.keys "C-u 2 M-g g"
t.eq(line_col(), "2:0")

t.lua "ned.window.current():set_selections({ 0 })"
t.keys "C-SPC C-f M-g g 3 RET"
t.eq(t.lua "return ned.window.current():selections()[1].mark", 0, "the original mark stays")
t.keys "C-g"
t.lua "ned.window.current():set_selections({ 0, 7, 14 })"
t.keys "M-g g 2 C-g"
t.eq(t.lua "return #ned.window.current():selections()", 3, "previewing over a cursor keeps it")
t.lua "ned.window.current():set_selections({ 0 })"
t.keys "<f5>"
t.keys "t"
t.eq(line_col(), "3:4")

t.keys "<f5> 7"
t.ok(t.screen():find("\n7 [^\n]* Goto line"), "the digit starts the line number: " .. t.screen())
t.keys "RET"
t.eq(line_col(), "7:0")
t.keys "<f5> ESC"
t.eq(line_col(), "7:0", "ESC leaves")
t.keys "<f5> z"
t.ok(t.screen():find("No such candidate: z, hit `C-g' to quit.", 1, true), "said while the next key is read")
t.expect_messages "No such candidate: z, hit `C%-g' to quit%."
t.keys "n"
t.eq(line_col(), "1:0")

t.keys "C-x 2"
t.lua "ned.window.current():set_selections({ 0 })"
t.keys "<f5>"
local shown = t.lua [[
  local r = ned.window.current():visible_range()
  return math.min(r.last_line, 10) - r.first_line + 1
]]
t.keys "u n"
t.eq(t.lua "return ned.window.current() == ned.window.list()[1]", false, "the other window is selected")
t.eq(line_col(), (16 - shown) .. ":0", "the other window's line the sixteenth label stands for")

t.lua [[
  log = ned.buffer.create { name = "build output" }
  log:insert(0, "building\n")
  ned.window.list()[1]:set_buffer(log)
  ned.window.current():set_selections({0})
]]
t.settle()
t.keys "<f5>"
t.lua [[ log:insert(log:len(), "done\n") ]]
t.keys "t"
t.eq(line_col(), "3:4", "the chosen window's text did not change")

t.keys "C-x 1"
t.lua [[ original = ned.window.current(); original:set_selections({0}) ]]
t.keys "<f5>"
t.lua [[ original.buffer:insert(5, "\n") ]]
t.keys "t"
t.eq(point(), 0, "a label for an earlier version no longer jumps")

t.lua [[ original:set_selections({12}) ]]
t.keys "M-g g"
t.type "5"
t.lua [[
  local b = ned.buffer.create { name = "changed" }
  b:insert(0, "abc")
  original:set_buffer(b)
  original:set_selections({1})
]]
t.keys "C-g"
t.eq(t.lua "return original:selections()[1].head", 1, "the old point belongs to another buffer")
