-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Switching a running search to the original region preserves a typed query and limits the results.

local t = ned.test
t.scheme "ned-adv360"

local TEXT = "x1\nx2 x\nx3\nx4 x\nx5\n"

local function set_text(text)
  t.lua(([[
    local b = ned.window.current().buffer
    b:delete(0, b:len())
    b:insert(0, %q)
    ned.window.current():set_selections({ 0 })
  ]]):format(text))
end

local function point()
  return t.lua "return ned.window.current():selections()[1].head"
end

local function selection()
  return t.lua [[
    local s = ned.window.current():selections()[1]
    return s.mark .. "-" .. s.head
  ]]
end

local function scope()
  return t.lua [[
    local w = ned.window.current()
    local out = {}
    for _, d in ipairs(ned.decor.namespace("isearch-scope"):get(w.buffer, { view = w })) do
      out[#out + 1] = d.from .. "-" .. d.to .. "=" .. d.face
    end
    return table.concat(out, " ")
  ]]
end

local function select_lines(at_start)
  local head, mark = 16, 3
  if at_start then
    head, mark = 3, 16
  end
  t.lua(("ned.window.current():set_selections({ { head = %d, mark = %d } }, { region = 'active' })"):format(head, mark))
end

set_text(TEXT)
select_lines()
t.keys "C-s DEL"
t.type "x"
t.expect_echo "x  Search  7/7"
t.eq(point(), 17, "the x after the region")
t.keys "C-S-s"
t.eq(scope(), "3-16=isearch-scope", "the region shows in isearch-scope")
t.expect_echo "x  Search  1/5"
t.eq(point(), 4, "the region's first x")
t.keys "DEL"
t.expect_echo "Search"
t.eq(point(), 3)
t.type "x"
t.expect_echo "x  Search  1/5"
t.keys "C-s C-s C-s C-s"
t.eq(point(), 15, "the region's last x")
t.keys "C-s"
t.expect_echo "x  Failing search  5/5"
t.keys "C-s"
t.eq(point(), 4, "C-s wraps inside the region")
t.keys "C-g"
t.eq(scope(), "", "the bound goes with the search")
t.eq(point(), 16, "back where the search began")
t.eq(selection(), "3-16")
select_lines()
t.keys "C-S-s"
t.type "x"
t.keys "C-g"
t.eq(selection(), "3-16", "as C-g leaves a C-S-s search")

set_text(TEXT)
select_lines(true)
t.keys "C-s"
t.eq(point(), 16, "the region's text found")
t.keys "C-S-s"
t.expect_echo "Search"
t.eq(point(), 3, "the region's start")
t.eq(scope(), "3-16=isearch-scope")
t.type "x"
t.expect_echo "x  Search  1/5"
t.keys "RET"
t.eq(point(), 4)
t.eq(scope(), "", "the bound goes with the search")

set_text(TEXT)
select_lines(true)
t.keys "C-r DEL"
t.type "x"
t.eq(point(), 0, "the x before the region")
t.keys "C-S-s"
t.expect_echo "x  Search backward  5/5"
t.eq(point(), 14, "the region's last x")
t.keys "C-r C-r C-r C-r"
t.eq(point(), 3, "the region's first x")
t.keys "C-r"
t.expect_echo_match "Failing search backward"
t.keys "RET"

set_text(TEXT)
select_lines()
t.keys "C-M-s DEL"
t.type "x\\d"
t.keys "C-S-s"
t.expect_echo "x\\d  Regexp search  1/3"
t.eq(point(), 5, "x2, the region's first match")
t.keys "C-s C-s"
t.eq(point(), 13, "x4, its last")
t.keys "RET"

set_text(TEXT)
t.keys "C-s"
t.type "x"
t.eq(point(), 1)
t.keys "C-S-s"
t.eq(point(), 4, "the next x")
t.eq(scope(), "", "no bound without a region")
t.expect_echo "x  Search  2/7"
t.keys "RET"

set_text(TEXT)
select_lines()
t.keys "C-S-s"
t.type "x"
t.keys "C-S-s"
t.eq(point(), 7, "the region's second x")
t.expect_echo "x  Search  2/5"
t.keys "C-S-s C-S-s C-S-s C-S-s C-S-s"
t.eq(point(), 4, "wrapped inside the region")
t.keys "RET"

set_text(TEXT)
select_lines()
t.keys "C-s DEL"
t.type "xy"
t.keys "C-S-s"
t.expect_echo_match "^xy  Failing search"
t.keys "DEL"
t.expect_echo "x  Search  1/5"
t.eq(point(), 4, "the region's first x")
t.type "y"
t.keys "C-g"
t.expect_echo "x  Search  1/5"
t.keys "RET"
t.eq(point(), 4)

t.lua [[ned.opt.prompt.command_layouts = { ["isearch.expand"] = "list" }]]
local function rows()
  return t.lua [[
    local b = ned.buffer.get("isearch-lines")
    return b and b:text(0, b:len()) or ""
  ]]
end
set_text(TEXT)
select_lines()
t.keys "C-s DEL"
t.type "x"
t.keys "M-s l"
t.eq(rows(), "1 x1\n2 x2 x\n3 x3\n4 x4 x\n5 x5", "every line")
t.keys "C-S-s"
t.eq(rows(), "2 x2 x\n3 x3\n4 x4 x", "the region's lines")
t.keys "RET"
t.eq(point(), 4, "the region's first x")
select_lines()
t.keys "C-s M-s l C-S-s"
t.type "x"
t.eq(rows(), "2 x2 x\n3 x3\n4 x4 x", "x's lines in the region")
t.keys "RET"
t.eq(point(), 4)
