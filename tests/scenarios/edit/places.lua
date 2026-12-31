-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Cursor restoration remembers the last position and clamps it when the file changes.

local t = ned.test
t.area_keys()
local path = t.file("notes.txt", "one\ntwo\nthree\nfour\n")
local other = t.file("other.txt", "alpha\nbeta\n")

local function point()
  return t.lua [[ local v = ned.view.current() local p = v.buffer:line_col(v:selections()[1].head) return p.line .. ":" .. p.col ]]
end
local function kill()
  t.lua [[ ned.spawn(function() ned.buffer.current():kill() end) ]]
  t.settle()
end

t.open(other)
t.lua [[ local v = ned.view.current() v:set_selections({ v.buffer:pos { line = 2, col = 2 } }) ]]
kill()
t.open(other)
t.eq(point(), "1:0", "off: no place kept")
kill()

t.lua [[ ned.opt.files.restore_cursor = true ]]
t.open(path)
t.settle()
t.lua [[ local v = ned.view.current() v:set_selections({ v.buffer:pos { line = 4, col = 2 } }) ]]
kill()
t.open(path)
t.settle()
t.eq(point(), "4:2", "where it was killed")

t.lua [[ local v = ned.view.current() v:set_selections({ v.buffer:pos { line = 3, col = 1 } }) ]]
t.open(other)
t.settle()
t.lua [[ ned.spawn(function() ned.buffer.get("notes.txt"):kill() end) ]]
t.settle()
t.open(path)
t.settle()
t.eq(point(), "3:1", "a buried buffer's place is its last cursor")

t.lua [[ local v = ned.view.current() v:set_selections({ v.buffer:pos { line = 4, col = 3 } }) ]]
kill()
t.file("notes.txt", "one\ntwo\nthree\nf\n")
t.open(path)
t.settle()
t.eq(point(), "4:1", "the line kept, the column cut to its end")

t.lua [[ local w=ned.view.current(); w:set_selections({w.buffer:len()}) ]]
kill()
t.open(path)
t.settle()
t.eq(point(),"5:0","the empty line after the last newline")
