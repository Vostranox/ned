-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A slot can hold a place or the text of a region. A place follows edits.
-- The picker can rename, delete or move a pin to another slot.

local t = ned.test
t.area_keys()
t.lua [[ ned.keys.set("global", "<f9>", "pin.store") ]]

local function point()
  return t.lua "return ned.window.current():selections()[1].head"
end

local function buffer()
  return t.lua "return ned.buffer.current().name"
end

local function marks()
  return t.lua [[
    local out = {}
    for _, d in ipairs(ned.decor.namespace("pins"):get(ned.buffer.current())) do
      out[#out + 1] = d.from .. ":" .. d.kind .. ":" .. tostring(d.face)
    end
    return table.concat(out, " ")
  ]]
end

local a = t.file("a.txt", "one\ntwo\nthree\n")
local b = t.file("b.txt", "alpha\nbeta\n")

t.open(a)
t.lua [[ ned.window.current():set_selections({ 4 }) ]]
t.keys "<f9> a"
t.expect_echo "Pinned a.txt [a]"
t.eq(marks(), "4:fringe:pin-mark", "the pin's fringe mark")
t.open(b)
t.keys "M-x pin.jump RET a"
t.eq(buffer(), "a.txt", "the slot's file")
t.eq(point(), 4, "at the pinned place")

t.lua [[
  local b = ned.buffer.current()
  b:insert(0, "zero\n")
]]
t.eq(marks(), "9:fringe:pin-mark", "the mark moved with the text")
t.open(b)
t.keys "M-x pin.jump RET a"
t.eq(point(), 9, "the jump went where the pinned line went")

t.open(b)
t.lua [[ ned.window.current():set_selections({ { mark = 0, head = 5 } }, { region = "active" }) ]]
t.keys "<f9> t"
t.expect_echo "Pinned “alpha” [t]"
t.lua [[ ned.window.current():set_selections({ 11 }) ]]
t.keys "M-x pin.jump RET t"
t.eq(t.buffer "b.txt", "alpha\nbeta\nalpha", "the text went in at point")

t.keys "M-x pin.jump RET q"
t.expect_echo "No pin in slot q"
t.keys "<f9> SPC"
t.expect_echo "SPC lists the pins: store in another slot"

t.open(a)
t.lua [[ ned.window.current():set_selections({ 0 }) ]]
t.keys "M-x pin.set RET"
t.type "home"
t.keys "RET"
t.expect_echo "Pinned home"
t.keys "M-x pin.rename RET"
t.type "home"
t.keys "RET"
t.type "start"
t.keys "RET"
t.expect_echo "Renamed home to start"
t.open(b)
t.keys "M-x pin.jump RET SPC"
t.type "start"
t.keys "RET"
t.eq(buffer(), "a.txt", "the picker went to the renamed pin")
t.eq(point(), 0)
t.keys "M-x pin.delete RET"
t.type "start"
t.keys "RET"
t.expect_echo "Deleted pin start"

t.open(b)
t.keys "M-x pin.jump RET SPC"
t.type "zzz"
t.keys "C-."
t.expect_echo "No pin to act on"
t.keys "DEL DEL DEL"
t.type "a.txt"
t.keys "RET"
t.eq(buffer(), "a.txt", "RET went to the pin")

t.keys "M-x pin.jump RET SPC"
t.type "a.txt"
t.keys "C-."
t.ok(t.screen():find("Act on a.txt [a]: r rename   d delete   s slot", 1, true), "spaced: " .. t.screen())
t.keys "s z"
t.expect_echo "Pin a.txt [z]"
t.open(b)
t.keys "M-x pin.jump RET z"
t.eq(buffer(), "a.txt", "the moved slot jumps")
t.keys "M-x pin.jump RET a"
t.expect_echo "No pin in slot a"
t.keys "M-x pin.jump RET SPC"
t.type "alpha"
t.keys "C-. d"
t.expect_echo "Deleted pin “alpha” [t]"
t.keys "M-x pin.jump RET t"
t.expect_echo "No pin in slot t"

t.open(t.file("block.txt", "abcd\nefgh"))
t.keys "C-f C-x SPC C-n C-f C-f <f9> r"
t.settle()
t.keys "M-< M-x pin.jump RET r"
t.settle()
t.expect_text("block.txt", "bcabcd\nfgefgh")

t.open(t.file("empty.txt", "abcd\n"))
t.keys "C-f C-x SPC <f9> p"
t.open(b)
t.keys "M-x pin.jump RET p"
t.settle()
t.eq(buffer(), "empty.txt", "an empty rectangle pins a place")
t.eq(point(), 1)
