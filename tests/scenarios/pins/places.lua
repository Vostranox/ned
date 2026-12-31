-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Pin locations follow edits and use saved context to relocate after external changes.

local t = ned.test
t.area_keys()
t.lua [[ ned.keys.set("global", "<f8>", "buffer.switch") ]]

local function point()
  return t.lua "return ned.window.current():selections()[1].head"
end

local function buffer()
  return t.lua "return ned.buffer.current().name"
end

local function at(n)
  t.lua(("ned.window.current():set_selections({ %d })"):format(n))
end

local function marks()
  return t.lua [[
    local out = {}
    for _, d in ipairs(ned.decor.namespace("pins"):get(ned.buffer.current())) do
      out[#out + 1] = d.from
    end
    table.sort(out)
    return table.concat(out, " ")
  ]]
end

local function pick(name)
  t.keys "M-x pin.jump RET SPC"
  t.type(name)
  t.keys "RET"
end

local a = t.file("a.txt", "one\ntwo\nthree\nfour\n")
local b = t.file("b.txt", "alpha\nbeta\n")

t.open(a)
at(4)
t.keys "M-x pin.store RET a"
at(14)
t.keys "M-x pin.store RET a"
t.eq(marks(), "14", "one mark, at the new place")
t.open(b)
t.keys "M-x pin.jump RET a"
t.eq(point(), 14, "the slot jumps to where it was stored last")

at(4)
t.keys "M-x pin.set RET"
t.type "home"
t.keys "RET"
at(8)
t.keys "M-x pin.set RET"
t.type "home"
t.keys "RET"
t.eq(marks(), "8 14")
t.open(b)
pick "home"
t.eq(point(), 8, "pin.set moved the pin")

t.lua [[ ned.buffer.current():insert(0, "zero\n") ]]
t.keys "M-x pin.rename RET"
t.type "home"
t.keys "RET"
t.type "start"
t.keys "RET"
t.expect_echo "Renamed home to start"
t.eq(marks(), "13 19")
t.open(b)
pick "start"
t.eq(point(), 13, "the renamed pin went where its text went")

t.open(b)
t.keys "C-u <f8>"
t.type "start"
t.keys "RET"
t.eq(point(), 13, "the wide switcher uses the same moving pin")

t.keys "C-x C-s"
t.settle()
t.keys "C-x k RET"
t.settle()
t.file("a.txt", "zero\nxyz\nthree\nfour\none\ntwo\nthree\nfour\n")
t.open(b)
pick "start"
t.eq(buffer(), "a.txt")
t.eq(point(), 28, "forward from the saved place to its context")

t.open(b)
at(0)
t.keys "M-x pin.set RET"
t.keys "RET"
t.expect_echo "Pinned b.txt"
t.keys "M-x pin.jump RET SPC"
t.type "b.txt"
t.keys "C-. s c"
t.expect_echo "Pin b.txt [c]"
t.open(a)
t.keys "M-x pin.store RET c"
-- Slot a already owns the name a.txt.
t.expect_echo "Pinned a.txt<2> [c]"
pick "b.txt"
t.eq(buffer(), "b.txt", "the named pin is still there")

t.lua [[
  local notes = ned.buffer.create { name = "notes" }
  notes:insert(0, "first\nsecond\n")
  ned.window.current():set_buffer(notes)
  ned.window.current():set_selections({ 6 })
]]
t.keys "M-x pin.store RET n"
t.expect_echo "Pinned notes [n]"
local dir = a:match("^(.*)/[^/]*$")
local listing = t.lua(([[ return ned.dir.open(%q).name ]]):format(dir))
t.settle()
t.keys "M-x pin.store RET d"
t.open(b)
t.keys "M-x pin.jump RET n"
t.eq(buffer(), "notes", "the buffer pin")
t.eq(point(), 6)
t.keys "M-x pin.jump RET d"
t.settle()
t.eq(buffer(), listing, "the directory pin")

local beside = t.file("beside.txt", "abc\nold context for this pin\n")
t.open(beside)
at(4)
t.keys "M-x pin.set RET"
t.type "beside"
t.keys "RET"
t.lua [[ ned.buffer.current():insert(5, "fresh") ]]
t.keys "C-x C-s"
t.settle()
t.keys "C-x k RET"
t.settle()
t.file("beside.txt", "abc\nold context for this pin\nabc\nofreshld context for this pin\n")
t.open(b)
pick "beside"
t.eq(point(), #"abc\nold context for this pin\nabc\n", "find the saved context")

local original = t.file("source.txt", "first\nsecond\n")
t.open(original)
at(6)
t.keys "M-x pin.store RET s"
local copy = original:gsub("source%.txt$", "copy.txt")
t.lua(([[ned.spawn(function() ned.command.run("file.write", { %q }) end)]]):format(copy))
t.settle()
t.eq(buffer(), "copy.txt")
at(0)
t.keys "M-x pin.jump RET s"
t.settle()
t.eq(buffer(), "source.txt", "the first jump after Save As visits the pinned file")
t.eq(point(), 6)

t.open(t.file("replace.txt", "abcdef"))
at(2)
t.keys "M-x pin.store RET r"
t.lua [[ ned.buffer.current():insert(0, "XY") ]]
t.eq(marks(), "4")
at(2)
t.keys "M-x pin.store RET r"
at(0)
t.keys "M-x pin.jump RET r"
t.eq(point(), 2, "storing the same coordinates replaces the moving mark")
t.eq(marks(), "2")
