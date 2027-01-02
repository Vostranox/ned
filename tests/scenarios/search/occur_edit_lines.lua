-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- A line break stays in the list. An abort never takes a matching neighbour for the edited row.
local t = ned.test
t.area_keys()

local function search(name, text, pattern)
  t.file(name, text)
  t.open(name)
  t.keys "M-x"
  t.type "search.lines"
  t.keys "RET"
  t.type(pattern)
  t.keys "RET"
  t.settle()
end

local function replace_row(row, old, new)
  t.lua(([[
    local list = ned.buffer.get "Results"
    local _, at = list:text():find(%q, 1, true)
    list:replace(at, at + %d, %q)
  ]]):format(row .. ":", #old, new))
  t.settle()
end

-- A row removed before its first edit must not target the duplicate that moved up.
search("tags.txt", "tag\ntag\n", "tag")
t.lua [[ ned.buffer.get("tags.txt"):delete(0, 4) ]]
t.keys "M-a"
replace_row(1, "tag", "wrong")
t.expect_text("tags.txt", "tag\n")
t.keys "C-c C-c"
t.settle()
t.expect_echo "Applied 0 edits, 1 refused"
t.keys "C-c C-k"
t.settle()

-- The surviving row still follows its source after a whole-field replacement and abort.
t.keys "M-a"
replace_row(2, "tag", "new")
t.expect_text("tags.txt", "new\n")
t.keys "C-c C-k"
t.settle()
t.expect_text("tags.txt", "tag\n")
t.keys "M-a"
replace_row(2, "tag", "kept")
t.keys "C-c C-c"
t.settle()
t.expect_text("tags.txt", "kept\n")
t.eq(t.lua [[ return ned.buffer.get("tags.txt").modified ]], false, "the surviving row was saved")

search("notes.txt", "ab\nb\n", "ab")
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
