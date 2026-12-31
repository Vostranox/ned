-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A line break stays in the list. An abort never takes a matching neighbour for the edited row.
local t = ned.test
t.area_keys()
t.file("notes.txt", "ab\nb\n")
t.open "notes.txt"
t.keys "M-x"
t.type "search.lines"
t.keys "RET"
t.type "ab"
t.keys "RET"
t.settle()
local before = t.buffer "Results"
t.keys "M-a"
t.lua [[
  local list = ned.buffer.get "Results"
  list:with_writable(function()
    list:insert(list:text():find(":ab", 1, true) + 1, "\n")
  end)
]]
t.settle()
t.expect_text("notes.txt", "ab\nb\n")
t.keys "C-c C-k"
t.settle()
t.expect_text("Results", before)

t.keys "M-a"
t.lua [[
  local list = ned.buffer.get "Results"
  local at = list:text():find(":ab", 1, true)
  list:replace(at, at + 1, "")
]]
t.settle()
t.expect_text("notes.txt", "b\nb\n")
t.lua [[ ned.buffer.get("notes.txt"):replace(0, 2, "") ]]
t.settle()
t.keys "C-c C-k"
t.settle()
t.expect_messages "was changed outside the list of lines"
t.expect_text("notes.txt", "b\n")
