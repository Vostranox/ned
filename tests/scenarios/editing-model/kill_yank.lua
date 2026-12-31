-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- The kill ring preserves clipboard changes, kill direction and separate text for each cursor.

local t = ned.test
t.area_keys()
t.ext("clip", "install")

local function state()
  return t.ext("clip", "state")
end

t.type "one two three\nbb\ncc\ndd"
t.keys "M-< M-d M-d"
t.expect_text("scratch", " three\nbb\ncc\ndd")
t.eq(state().ring[1], "one two")
t.eq(t.ext("clip", "clipboard"), "one", "the run's first kill goes at once")
t.keys "C-n"
t.eq(t.ext("clip", "clipboard"), "one two", "the whole run once a command other than a kill ends it")
t.keys "C-k C-k C-k C-k"
t.expect_text("scratch", " three\ndd")
t.eq(state().ring[1], "bb\ncc\n", "kill-line over two lines")
t.eq(state().ring[2], "one two", "a kill after a motion starts an entry")

t.keys "M-> M-DEL M-DEL"
t.expect_text("scratch", " ")
t.eq(state().ring[1], "three\ndd", "a backward kill prepends")

t.lua [[ ned.kill.new("three\ndd") ]]
t.eq(#state().ring, 3)

t.ext("clip", "copy_elsewhere", "from the browser")
t.type "xyz"
t.keys "M-DEL"
t.eq(state().ring[1], "xyz")
t.eq(state().ring[2], "from the browser", "the foreign text is saved before the kill")

t.ext("clip", "copy_elsewhere", "pasted")
t.keys "C-y"
t.expect_text("scratch", " pasted")
local s = state()
t.eq(s.ring[1], "pasted", "a yanked foreign text becomes the newest kill")
t.eq(s.mark, 1)
t.eq(s.head, 7)
t.eq(s.active, false)

t.keys "M-y"
t.expect_text("scratch", " xyz")
t.keys "M-y"
t.expect_text("scratch", " from the browser")

t.keys "C-x C-x"
t.eq(state().active, true)
t.eq(state().head, 1)
t.keys "M-y"
t.expect_echo "Previous command was not a yank"

t.lua [[ for i = 1, 130 do ned.kill.new(tostring(i)) end ]]
t.eq(#state().ring, 120)
t.eq(state().ring[1], "130")
t.eq(state().ring[120], "11")

t.ext("clip", "slow", 0)
t.ext("clip", "copy_elsewhere", "cached")
t.ext("clip", "slow", 600)
t.keys "M-> C-y"
t.ext("clip", "wait")
t.expect_text("scratch", " from the browsercached")

t.keys "M-< C-SPC M-> <backspace>"
t.expect_text("scratch", "")
t.type "a1\nb2\nc3"
t.keys "M-< <f8> <f8>"
t.eq(state().count, 3)
t.keys "C-k"
t.expect_text("scratch", "\n\n")
t.eq(state().ring[1], "a1\nb2\nc3", "the parts, joined, as the clipboard has them")
t.keys "C-y"
t.ext("clip", "wait")
t.expect_text("scratch", "a1\nb2\nc3")
