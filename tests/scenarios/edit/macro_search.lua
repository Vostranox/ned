-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: clip

local t = ned.test
t.scheme "emacs"
t.config [[ ned.keymap.set("global", "<f7>", "search.next_match") ]]

local function replay(keys)
  t.lua(([[ned.macro.define("findstop", %q, {key = "<f8>"})]]):format(keys))
  t.keys "<f8>"
  t.settle()
end

for _, accept in ipairs { "RET ", "" } do
  t.lua [[
    local b = ned.buffer.current()
    b:replace(0, b:len(), "todo one\ntodo two\ntest")
    ned.view.current():set_selections({ 0 })
  ]]
  t.keys("<f3> C-s t o d o " .. accept .. "C-k <f4>")
  t.keys "C-u 0 <f4>"
  t.settle()
  t.expect_text("scratch", "todo\ntodo\ntest")
  t.eq(t.lua "return ned.view.current():selections()[1].head", 9)

  t.lua [[
    local b = ned.buffer.current()
    b:replace(0, b:len(), "todo one\ntest keep")
    ned.view.current():set_selections({0, 9}, {primary = 1})
  ]]
  replay("C-s t o d o " .. accept .. "C-k")
  t.expect_text("scratch", "todo one\ntest keep")
  local restored = t.lua "return ned.view.current():selections()"
  t.eq(#restored, 2)
  t.eq(restored[1].head, 0)
  t.eq(restored[2].head, 9)

  t.lua [[
    local b = ned.buffer.current()
    b:replace(0, b:len(), "b keep")
    ned.view.current():set_selections({0})
  ]]
  replay("C-M-s b [ " .. accept .. "C-k")
  t.expect_text("scratch", "b keep")
  t.eq(t.lua "return ned.view.current():selections()[1].head", 0)
  replay("C-M-s a ? b " .. accept .. "C-k")
  t.expect_text("scratch", "b")
end

-- A repeat can miss even though the previous hit is still highlighted.
t.open(t.file("repeat.txt", "x x one\nx keep"))
t.lua [[ ned.view.current():set_selections({0, 8}, {primary = 1}) ]]
replay("C-s x C-s RET C-k")
t.expect_text("repeat.txt", "x x one\nx keep")
t.keys "C-s x RET"
replay("<f7> C-k")
t.expect_text("repeat.txt", "x x one\nx keep")
local hits = t.lua "return ned.view.current():selections()"
t.eq(hits[1].head, 1)
t.eq(hits[2].head, 9)

-- Only the first cursor can advance past its match. The second is at EOF.
t.open(t.file("end.txt", "aa\nb"))
t.lua [[ ned.view.current():set_selections({0, 4}, {primary = 1}) ]]
replay("C-M-s a ? C-s RET !")
t.expect_text("end.txt", "aa\nb")
t.eq(t.lua "return ned.view.current():selections()[1].head", 0)

t.open(t.file("regexp.txt", "bx one\nbx two"))
t.lua [[ ned.view.current():set_selections({0, 7}, {primary = 1}) ]]
replay("C-M-s b [ x ] RET C-k")
t.expect_text("regexp.txt", "bx\nbx")

local seed = ("A"):rep(65537)
t.open(t.file("seed.txt", seed .. " KEEP\n" .. seed))
t.lua [[ ned.view.current():set_selections({{mark = 0, head = 65537}}, {region = "active"}) ]]
replay("C-s RET C-k")
local state = t.ext("clip", "state")
t.eq(state.text, seed .. " KEEP\n" .. seed)
t.ok(state.active and state.head == #seed and state.mark == 0)

-- Both the primary and secondary scans can outlast the key's 4 MiB budget.
local far = ("xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\n"):rep(140000)
t.open(t.file("far.txt", "z keep\n" .. far .. "y keep"))
t.settle()
t.lua [[ ned.view.current():set_selections({0, 7}, {primary = 1}) ]]
replay("C-s z C-k")
t.eq(t.lua "return ned.buffer.current().modified", false)
t.eq(t.lua "return ned.view.current():selections()[2].head", 7)
t.lua [[
  ned.opt.search.select_match = true
  ned.view.current():set_selections({7})
]]
replay("C-s z RET C-k")
t.eq(t.lua "return ned.buffer.current().modified", false)
t.eq(t.lua "return ned.view.current():selections()[1].head", 7)
t.lua [[ ned.opt.search.select_match = false ]]
replay("C-s y C-k")
t.eq(t.lua "return ned.buffer.current():len()", 7 + #far + 1)
