-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Sorting uses byte order on the selected lines or the whole buffer, with optional deduplication.

local t = ned.test
t.area_keys()
t.open(t.file("words.txt", "pear\napple\nfig\napple\nBanana\n"))

local function run(command)
  t.keys "M-x"
  t.type(command)
  t.keys "RET"
  t.settle()
end

run "edit.sort_lines"
t.eq(t.buffer("words.txt"), "Banana\napple\napple\nfig\npear\n", "the buffer's lines, by byte order")
t.keys "C-/"
t.eq(t.buffer("words.txt"), "pear\napple\nfig\napple\nBanana\n", "one undo step")

run "edit.sort_lines_unique"
t.eq(t.buffer("words.txt"), "Banana\napple\nfig\npear\n", "sorted, each line once")
t.keys "C-/"

t.lua [[
  local v = ned.view.current()
  local b = v.buffer
  v:set_selections({ { mark = b:pos({ line = 2 }), head = b:pos({ line = 4, col = 2 }) } }, { region = "active" })
]]
run "edit.sort_lines_unique"
t.eq(t.buffer("words.txt"), "pear\napple\nfig\nBanana\n", "lines 2 to 4 sorted, the repeated apple once")

t.open(t.file("crlf.txt", "pear\r\napple\r\nfig\r\napple\r\n"))
run "edit.sort_lines"
t.eq(t.buffer("crlf.txt"), "apple\r\napple\r\nfig\r\npear\r\n", "CRLF lines sorted, each break whole")
t.keys "C-/"
run "edit.sort_lines_unique"
t.eq(t.buffer("crlf.txt"), "apple\r\nfig\r\npear\r\n", "CRLF lines sorted, each once")

for i, selection in ipairs { "{mark=7,head=15}", "{mark=18,head=7}" } do
  local name = ("scope%d.txt"):format(i)
  t.open(t.file(name, "BEGIN\nbbb\naaa\nbbb\nEND\nEND\n"))
  t.lua(('ned.view.current():set_selections({%s}, {region="active"})'):format(selection))
  run "edit.sort_lines"
  local s = t.lua "return ned.view.current():selections()[1]"
  t.eq(s.head, i == 1 and 17 or 6, "direction and last break")
  t.eq(s.mark, i == 1 and 6 or 18)
  run "edit.sort_lines_unique"
  t.eq(t.buffer(name), "BEGIN\naaa\nbbb\nEND\nEND\n", "sort the same lines again")
end

local mixed = t.file("mixed.txt", "zz\r\naa\nzz\r\n")
t.open(mixed)
run "edit.sort_lines_unique"
t.keys "C-x C-s"
t.settle()
local saved = assert(io.open(mixed, "rb"))
t.eq(saved:read("a"), "aa\nzz\r\n", "each row kept its own break")
saved:close()
