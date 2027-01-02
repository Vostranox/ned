-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- Truncation and visual-line mode change which screen rows line commands operate on.

local t = ned.test
t.area_keys()

local function rows_of(from, to)
  return t.lua(([[
    local w = ned.window.current()
    local _, first = w:xy_of(%d)
    local _, last = w:xy_of(%d)
    return last - first + 1
  ]]):format(from, to))
end

local function visual_line_on()
  return t.lua [[
    local o = ned.window.current().buffer.opt.ui
    return o.word_wrap == true and o.truncate_lines == false
  ]]
end

local function point()
  return t.lua "return ned.window.current():selections()[1].head"
end

local cols = t.lua "return ned.window.current():geometry().cols"
local width = cols * 7 // 2
local words = {}
for i = 1, width // 5 do
  words[#words + 1] = ("w%03d"):format(i)
end
local line = table.concat(words, " ")
t.lua(([[
  local b = ned.window.current().buffer
  b:insert(0, %q .. "\nshort\n")
  ned.window.current():set_selections({ 0 })
]]):format(line))
t.settle()

t.keys "M-x"
t.type "view.toggle_truncate_lines"
t.keys "RET"
t.expect_echo "Truncate long lines enabled"
t.settle()
-- The end is off screen, so xy_of has no cell for it.
t.eq(t.lua(("local _, last = ned.window.current():visual_line(0); return last >= %d"):format(#line - 1)), true,
  "a truncated line takes one row")

local function first_row()
  local row = t.screen():match("^[^\n]*")
  return (row:gsub("·", " "))
end
local before = first_row()
local gutter = before:find("w001", 1, true) - 1
local width = #before - gutter
t.keys "C-x <"
t.settle()
local from = width - 2
t.eq(first_row():sub(gutter + 1, gutter + 20), line:sub(from + 1, from + 20),
  "the window scrolled by its width minus two (" .. width .. " columns)")
local x = t.lua(("local x = ned.window.current():xy_of(%d); return x"):format(point()))
t.ok(x ~= nil, "point's column is on screen")
t.keys "C-x >"

t.keys "M-x"
t.type "view.toggle_truncate_lines"
t.keys "RET"
t.expect_echo "Truncate long lines disabled"
t.settle()
t.eq(rows_of(0, #line), 4, "a wrapped line takes four rows")

local middle = width + width // 2
t.lua(("ned.window.current():set_selections({ %d })"):format(middle))
t.settle()
t.keys "C-x <"
t.settle()
t.eq(point(), middle, "scrolling left kept point")
t.eq(first_row():sub(gutter + 1, gutter + 20), line:sub(from + 1, from + 20),
  "the first scroll used the whole line")
t.keys "C-x >"
t.settle()
t.eq(point(), middle, "scrolling back kept point")
t.eq(rows_of(0, #line), 4, "scrolling back restored wrapping")

t.keys "M-x"
t.type "view.visual_line_mode"
t.keys "RET"
t.settle()
t.expect_echo "Visual-Line mode enabled in current buffer"
t.eq(t.lua "return ned.window.current().buffer.opt.ui.word_wrap", true, "word wrap on")
t.ok(visual_line_on(), "visual-line on")
t.keys "C-h m"
t.ok(t.buffer("Help"):find("Minor modes enabled in this buffer: visual%-line"), "the lighter: " .. t.buffer("Help"))
t.lua [[
  for _, v in ipairs(ned.view.list()) do
    if v.buffer.name == "scratch" then v:select() end
  end
]]
t.lua "ned.window.current():set_selections({ 0 })"
t.keys "C-e"
local row_end = t.lua "local _, e = ned.window.current():visual_line(0); return e"
t.eq(point(), row_end, "C-e ends the row")
t.ok(point() < #line, "not the line's end")

local path = t.file("notes.txt", line .. "\n")
t.open(path)
t.settle()
t.ok(visual_line_on(), "on in text modes")
t.lua "ned.window.current():set_selections({ 0 })"
local first_row_end = t.lua "local _, e = ned.window.current():visual_line(0); return e"
t.keys "C-k"
t.eq(t.lua "return ned.window.current().buffer:text():sub(1, 4)", line:sub(first_row_end + 2, first_row_end + 5),
  "C-k killed the first row and the blank it wraps at")

-- The later cuts rewrap the line. All three use the original row boundaries.
t.open(t.file("overlap.txt", line .. "\n"))
t.settle()
local second = first_row_end + 1
local second_end = t.lua(("local _, e = ned.window.current():visual_line(%d); return e"):format(second))
t.lua(("ned.window.current():set_selections({1, 5, %d}, {primary=2})"):format(second + 2))
t.keys "C-k"
t.expect_text("overlap.txt", line:sub(1, 1) .. line:sub(second + 1, second + 2) .. line:sub(second_end + 2) .. "\n")
t.keys "C-y"
t.settle()
t.expect_text("overlap.txt", line .. "\n")

t.open(t.file("end.txt", "one\ntwo\nlast"))
t.keys "M-x view.half_page_down RET"
t.eq(point(), 8, "stop at the start of the last line")
