-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Expanding incremental search keeps the results list and selected match in sync.

local t = ned.test
t.scheme "ned-adv360"
t.lua [[ned.opt.prompt.command_layouts = { ["isearch.expand"] = "list" }]]
t.lua [[
  ned.keymap.set("search", "C-f", "isearch.expand")
  ned.keymap.set("search", "C-S-f", "isearch.history_pick")
  for keys, command in pairs {
    ["C-f"] = "isearch.expand",
    ["C-t"] = "isearch.abort",
    ["M-a"] = "isearch.export",
    ["M-o"] = "isearch.cursors_all",
    ["M-t"] = "isearch.query_replace",
  } do
    ned.keymap.set("prompt:search-matches", keys, command)
  end
]]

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

local function move_to(pos)
  t.lua(("ned.window.current():set_selections({%d})"):format(pos))
end

local function rows()
  return t.lua [[
    local b = ned.buffer.get("isearch-lines")
    return b and b:text(0, b:len()) or ""
  ]]
end

local function current_row()
  return t.lua [[
    local b = ned.buffer.get("isearch-lines")
    for _, d in ipairs(b and ned.decor.namespace("complete.current"):get(b) or {}) do
      return b:text(d.from, d.to)
    end
    return ""
  ]]
end

local function listing()
  return t.lua [[return ned.buffer.get("isearch-lines") ~= nil]]
end

local function has(haystack, needle, what)
  t.ok(haystack:find(needle, 1, true) ~= nil, (what or needle) .. ": " .. haystack)
end

set_text("alpha foo\nbeta\nfood court foo\ngamma\nfoo end\n")
t.keys "C-s"
t.type "foo"
t.eq(point(), 9, "the first match")
t.keys "C-f"
t.eq(rows(), "1 alpha foo\n3 food court foo\n5 foo end", "every line holding foo")
t.eq(current_row(), "1 alpha foo", "the current match's line is current")
has(t.screen(), "\nfoo ", "the string is the prompt's input")

t.type "d"
t.eq(rows(), "3 food court foo", "`d` narrows the list")
t.eq(point(), 19, "the window shows the match of food")
t.keys "<backspace>"
t.eq(rows(), "1 alpha foo\n3 food court foo\n5 foo end", "deleting widens it again")
t.eq(current_row(), "3 food court foo", "the search stays at the match of the longer string")

t.keys "C-n"
t.eq(point(), 39, "C-n: the next row's match")
t.eq(current_row(), "5 foo end")
t.keys "C-p"
t.eq(point(), 18, "C-p: the previous row's first match")
t.eq(current_row(), "3 food court foo")

t.keys "C-d"
t.keys "t"
t.type "X"
t.eq(rows(), "1 alpha foo\n3 fooXd court foo\n5 foo end", "the edited row at once")
move_to(14)
t.type " foo"
t.eq(rows(), "1 alpha foo\n2 beta foo\n3 fooXd court foo\n5 foo end", "a new row for the new foo")
t.eq(current_row(), "3 fooXd court foo", "the selected row stays the edited one")

t.keys "C-d"
t.keys "RET"
t.eq(point(), 22, "RET: at the selected match")
t.ok(not listing(), "the list closes with the search")
t.expect_text("scratch", "alpha foo\nbeta foo\nfooXd court foo\ngamma\nfoo end\n")
t.keys "C-s C-s"
t.expect_echo_match "^foo  Search"
t.keys "C-g"

move_to(0)
t.keys "C-s"
t.type "court"
t.keys "C-f"
t.eq(rows(), "3 fooXd court foo")
t.keys "C-g"
t.eq(point(), 0, "C-g: back at the start")
t.ok(not listing(), "the list closes")

t.keys "C-s"
t.type "foo"
t.keys "C-f"
t.keys "C-n"
t.eq(point(), 18, "the second row's match")
t.keys "C-f"
t.ok(not listing(), "C-f collapses the list")
t.ok(not t.lua [[return ned.buffer.get("completions") ~= nil]], "and shows no inline prompt's candidates")
t.expect_echo_match "^foo  Search[%d/ ]*$"
t.eq(point(), 18, "at the selected match")
t.keys "C-s"
t.eq(point(), 22, "C-s goes on in the plain search")
t.keys "RET"

move_to(0)
t.keys "C-s"
t.type "fo+X"
t.keys "C-f"
t.eq(rows(), "", "the literal `fo+X` is in no line")
t.keys "M-r"
t.eq(rows(), "3 fooXd court foo", "M-r: the regexp's line")
t.keys "C-g"
t.ok(not listing(), "the list closes")

set_text("food foo food")
move_to(13)
t.keys "C-r"
t.type "foo"
t.eq(point(), 9, "C-r foo: the foo of the last food")
t.keys "C-f"
t.type "d"
t.eq(point(), 9, "d grows the match at point into food")
t.eq(rows(), "1 food foo food")
t.keys "C-g"
t.eq(point(), 13, "C-g: back at the start")

set_text("x1\nx2 x\nx3\nx4 x\nx5\n")
t.lua [[ned.window.current():set_selections({ { head = 14, mark = 3 } }, { region = "active" })]]
t.keys "C-S-s"
t.type "x"
t.keys "C-f"
t.eq(rows(), "2 x2 x\n3 x3\n4 x4 x", "the region's lines")
t.keys "C-g"
t.ok(not listing(), "the list closes")

t.file("lib.rs", "fn main() {\n    let value = 1;\n}\n")
t.open "lib.rs"
t.settle()
t.keys "C-s"
t.type "value"
t.keys "C-f"
t.eq(rows(), "2     let value = 1;", "the line of value")
local function face_at(at)
  return t.lua(([[
    local span = ned.buffer.get("isearch-lines"):span_at(%d)
    return span and span.face or ""
  ]]):format(at))
end
t.eq(face_at(6), "syntax-keyword", "let keeps its colour")
t.eq(face_at(10), "lazy-highlight", "the match over the colours")
t.keys "C-g"
