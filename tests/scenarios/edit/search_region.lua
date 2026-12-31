-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Search, replacement and cursor creation stay within the moving region bounds.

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

local function cursors()
  return t.lua "return #ned.window.current():selections()"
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

local function select_lines()
  t.lua "ned.window.current():set_selections({ { head = 16, mark = 3 } }, { region = 'active' })"
end

set_text(TEXT)
select_lines()
t.keys "C-S-s"
t.eq(scope(), "3-16=isearch-scope", "the region shows in isearch-scope")
t.type "x"
t.expect_echo "x  Search  1/5"
t.eq(point(), 4, "the first x of the region")
t.keys "C-s C-s C-s C-s"
t.eq(point(), 15, "the region's last x")
t.keys "C-s"
t.expect_echo "x  Failing search  5/5"
t.keys "C-s"
t.eq(point(), 4, "C-s wraps inside the region")
t.keys "RET"
t.eq(scope(), "", "the bound goes with the search")

select_lines()
t.keys "C-S-s"
t.type "x"
t.keys "M-%"
t.type "y"
t.keys "RET"
t.keys "!"
t.expect_text("scratch", "x1\ny2 y\ny3\ny4 y\nx5\n")

set_text(TEXT)
select_lines()
t.keys "C-S-s x M-%"
t.lua [[ned.buffer.get("scratch"):insert(0, "x0\n")]]
t.keys "y RET !"
t.expect_text("scratch", "x0\nx1\ny2 y\ny3\ny4 y\nx5\n")

set_text(TEXT)
select_lines()
t.keys "C-S-s"
t.type "x"
t.keys "M-o"
t.eq(cursors(), 5, "a cursor on each x of the region")
t.keys "C-g C-g"

set_text(TEXT)
t.keys "C-S-s"
t.eq(scope(), "", "no bound without a region")
t.type "x"
t.expect_echo "x  Search  1/7"
t.eq(point(), 1)
t.keys "RET"

set_text("xa abcd\n")
t.lua "ned.window.current():set_selections({ { head = 5, mark = 0 } }, { region = 'active' })"
t.keys "C-S-s M-r"
t.type "a\\w*"
t.expect_echo_match "  2/2$"
t.eq(point(), 5, "ab, cut at the bound")
t.keys "C-s"
t.expect_echo_match "Failing"
t.keys "C-s"
t.eq(point(), 2, "C-s wraps inside the bound, to a")
t.keys "M-o"
t.eq(cursors(), 2, "a cursor on each match the bound holds")
t.keys "C-g C-g"

set_text(TEXT)
select_lines()
t.keys "C-S-s"
t.lua "ned.window.current().buffer:insert(16, 'yy')"
t.lua "ned.window.current().buffer:insert(3, 'yy')"
t.eq(scope(), "5-18=isearch-scope", "the shading moved with the text and took in neither insertion")
t.keys "C-g C-g"

set_text(TEXT)
select_lines()
t.keys "C-S-s"
t.type "x"
t.keys "M-a"
t.settle()
t.expect_text("lines: x", 'lines "x" in scratch   5 matches in 3 lines\n      2:x2 x\n      3:x3\n      4:x4 x\n')
