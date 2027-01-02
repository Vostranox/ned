-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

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

-- Selections that share a line form one sort, even when their byte ranges only touch.
local overlap = "cc\nbb\naa\nend\n"
t.open(t.file("overlap.txt", overlap))
t.lua [[ ned.view.current():set_selections({{mark=0,head=4},{mark=4,head=8}}, {region="active"}) ]]
run "edit.sort_lines"
t.expect_text("overlap.txt", "aa\nbb\ncc\nend\n")
local sorted = t.lua "return ned.view.current():selections()"
t.eq(#sorted, 1)
t.eq(sorted[1].mark, 0)
t.eq(sorted[1].head, 8)
t.keys "C-/"
t.expect_text("overlap.txt", overlap)

t.open(t.file("reversed.txt", "bb\r\naa\r\nbb\r\nend\r\n"))
t.lua [[
  ned.view.current():set_selections({{mark=0,head=5},{head=6,mark=12}}, {region="active",primary=2})
]]
run "edit.sort_lines_unique"
t.expect_text("reversed.txt", "aa\r\nbb\r\nend\r\n")
sorted = t.lua "return ned.view.current():selections()"
t.eq(#sorted, 1)
t.eq(sorted[1].head, 0, "the primary selection keeps its backward direction")
t.eq(sorted[1].mark, 8, "the last CRLF stays selected after deduplication")

t.open(t.file("touching.txt", "dd\ncc\nbb\naa\n"))
t.lua [[ ned.view.current():set_selections({{mark=0,head=6},{mark=6,head=11}}, {region="active"}) ]]
run "edit.sort_lines"
t.expect_text("touching.txt", "cc\ndd\naa\nbb\n", "adjacent blocks with no shared line sort separately")
t.eq(t.lua("return #ned.view.current():selections()"), 2)

local protected = "cc\nbb\naa\nzz\nyy\n"
t.open(t.file("protected.txt", protected))
t.lua [[
  ned.buffer.current():set_span(0, 1, {read_only=true})
  ned.view.current():set_selections({{mark=0,head=4},{mark=4,head=8},{mark=9,head=14}}, {region="active"})
]]
run "edit.sort_lines"
t.expect_text("protected.txt", "cc\nbb\naa\nyy\nzz\n", "only the independent writable block is sorted")
sorted = t.lua "return ned.view.current():selections()"
t.eq(#sorted, 3, "the protected group keeps both original selections")
t.eq(sorted[1].head, 4)
t.eq(sorted[2].mark, 4)
t.keys "C-/"
t.expect_text("protected.txt", protected)

local mixed = t.file("mixed.txt", "zz\r\naa\nzz\r\n")
t.open(mixed)
run "edit.sort_lines_unique"
t.keys "C-x C-s"
t.settle()
local saved = assert(io.open(mixed, "rb"))
t.eq(saved:read("a"), "aa\nzz\r\n", "each row kept its own break")
saved:close()
