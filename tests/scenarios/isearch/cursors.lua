-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Incremental search tracks each cursor separately and restores them all on cancellation.

local t = ned.test
t.scheme "ned-adv360"

local function set_text(text)
  t.lua(([[
    local b = ned.window.current().buffer
    b:delete(0, b:len())
    b:insert(0, %q)
  ]]):format(text))
end

local function set_cursors(...)
  t.lua(("ned.window.current():set_selections({%s})"):format(table.concat({ ... }, ", ")))
end

local function heads()
  return t.lua [[
    local out = {}
    for _, s in ipairs(ned.window.current():selections()) do
      out[#out + 1] = s.head
    end
    table.sort(out)
    return table.concat(out, ",")
  ]]
end

set_text("a x b x\nc x d x\ne x f x\n")
set_cursors(0, 8, 16)
t.keys "C-s"
t.type "x"
t.eq(heads(), "3,11,19", "each cursor at its own first x")
t.keys "C-s"
t.eq(heads(), "7,15,23", "C-s: each at its own next x")
t.expect_echo_match "%[3 of 3 cursors moved%]"
t.keys "C-s"
t.eq(heads(), "11,19,23", "the last cursor has no further x and stays")
t.expect_echo_match "%[2 of 3 cursors moved%]"
t.keys "C-r"
t.keys "C-r"
t.eq(heads(), "6,14,18", "C-r turns, then each goes to its previous x")
t.keys "RET"
t.eq(heads(), "6,14,18", "RET keeps the cursors at their matches")

set_cursors(0, 8, 16)
t.keys "C-s"
t.type "x"
t.keys "C-s"
t.eq(heads(), "7,15,23")
t.keys "C-g"
t.eq(heads(), "0,8,16", "C-g: every cursor back")

set_cursors(0, 8, 16)
t.keys "C-s"
t.type "[bdf] x"
t.eq(heads(), "0,8,16", "the literal string is nowhere: the cursors stay")
t.keys "M-r"
t.eq(heads(), "7,15,23", "changing to regexp searches from each cursor")
t.keys "C-s"
t.eq(heads(), "15,23", "repeat merges the two cursors at the final match")
t.expect_echo_match "%[2 of 3 cursors moved%]"

t.keys "M-s l"
t.expect_messages "does not expand"
t.keys "C-g"
t.eq(heads(), "0,8,16")
