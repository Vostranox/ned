-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2027 Vostranox

-- A blank row still owns its line break, even if the next row is also blank.

local t = ned.test
t.area_keys()
t.file("rows.txt", "\n\ntag\nother\n")
t.open "rows.txt"

local function search(pattern)
  t.keys "M-x"
  t.type "search.lines"
  t.keys "RET"
  t.type(pattern)
  t.keys "RET"
  t.settle()
end

search("^$")
t.keys "M-a"
t.lua [[
  ned.buffer.get("rows.txt"):delete(0, 1)
  local list = ned.buffer.get "Results"
  local _, at = list:text():find("1:", 1, true)
  list:insert(at, "wrong")
]]
t.settle()
t.expect_text("rows.txt", "\ntag\nother\n")
t.keys "C-c C-k"
t.settle()

-- The second blank line still exists and can be edited.
t.keys "M-a"
t.lua [[
  local list = ned.buffer.get "Results"
  local _, at = list:text():find("2:", 1, true)
  list:insert(at, "prefix")
]]
t.settle()
t.expect_text("rows.txt", "prefix\ntag\nother\n")
t.keys "C-c C-k"
t.settle()
t.expect_text("rows.txt", "\ntag\nother\n")

-- A blank line deleted outside the list must not become an insertion at EOF.
t.file("tail.txt", "head\n\n")
t.open "tail.txt"
search("^$")
t.keys "M-a"
t.lua [[
  ned.buffer.get("tail.txt"):delete(5, 6)
  local list = ned.buffer.current()
  local _, at = list:text():find("2:", 1, true)
  list:insert(at, "wrong")
]]
t.settle()
t.expect_text("tail.txt", "head\n")
t.keys "C-c C-k"
t.settle()

local function empty_tag(name, original, empty)
  t.file(name, original)
  t.open(name)
  search("tag")
  t.keys "r" -- Keep each list separate after a refused abort.
  t.settle()
  t.keys "M-a"
  t.lua [[
    local list = ned.buffer.current()
    local at = list:text():find(":tag", 1, true)
    list:delete(at, at + 3)
  ]]
  t.settle()
  t.expect_text(name, empty)
end

-- A final line emptied through the list can be edited again after commit.
empty_tag("again.txt", "head\ntag", "head\n")
t.keys "C-c C-c"
t.settle()
t.keys "M-a"
t.lua [[
  local list = ned.buffer.current()
  local _, at = list:text():find("2:", 1, true)
  list:insert(at, "new")
]]
t.settle()
t.expect_text("again.txt", "head\nnew")
t.keys "C-c C-k"
t.settle()
t.expect_text("again.txt", "head\n")

-- An abort must never join the removed text to the previous or next line.
local function abort_after_deletion(name, original, empty, at, remaining)
  empty_tag(name, original, empty)
  t.lua(("ned.buffer.get(%q):delete(%d, %d)"):format(name, at, at + 1))
  t.keys "C-c C-k"
  t.settle()
  t.expect_text(name, remaining)
end

abort_after_deletion("first.txt", "tag\nrest\n", "\nrest\n", 0, "rest\n")
abort_after_deletion("last.txt", "head\ntag", "head\n", 4, "head")
