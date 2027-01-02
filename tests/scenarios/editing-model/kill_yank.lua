-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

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

t.ext("clip", "slow", 0)
t.open(t.file("missed-mark.txt", "left middle right"))
t.lua [[
  ned.kill.new("stale")
  ned.view.current():set_selections({0, {head=11,mark=5}, {head=12,mark=17}}, {region="active"})
]]
t.keys "M-w"
t.eq(state().ring[1], "middle\nright", "an unmarked primary does not block copying other regions")
t.ext("clip", "wait_for", "middle\nright")

t.open(t.file("word-marks.txt", "one two three four"))
t.lua [[
  -- Use the editor commands instead of the clipboard fixture's simple word and line kills.
  ned.keymap.set("global", "<f11>", "edit.kill_word")
  ned.keymap.set("global", "<f12>", "edit.kill_visual_line")
  ned.view.current():set_selections({{head=0,mark=0},{head=8,mark=1}}, {region="active"})
]]
t.keys "C-u 0 <f11>"
t.ok(state().active, "an empty kill keeps the selection")
t.keys "<f11>"
t.expect_text("word-marks.txt", " two  four", "an unrelated mark inside the first word does not block its cut")
t.eq(state().ring[1], "one\nthree")
t.keys "C-/"
t.expect_text("word-marks.txt", "one two three four")
t.eq(t.lua("return ned.view.current():selections()[2].mark"), 1, "undo restores the original mark")

t.open(t.file("row-marks.txt", "one\ntwo\nthree"))
t.lua [[ ned.view.current():set_selections({{head=0,mark=0},{head=4,mark=1}}, {region="active"}) ]]
t.keys "<f12>"
t.expect_text("row-marks.txt", "\n\nthree", "visual rows use the same point targets")
t.eq(state().ring[1], "one\ntwo")
t.keys "C-y"
t.ext("clip", "wait")
t.expect_text("row-marks.txt", "one\ntwo\nthree")

t.open(t.file("guarded-marks.txt", "one two three four"))
t.lua [[
  ned.buffer.current():set_span(8,13,{read_only=true})
  ned.view.current():set_selections({{head=0,mark=0},{head=8,mark=1}}, {region="active"})
]]
t.keys "<f11>"
t.expect_text("guarded-marks.txt", " two three four", "the protected word stays in place")
t.eq(state().ring[1], "one")
t.keys "C-y"
t.ext("clip", "wait")
t.expect_text("guarded-marks.txt", "one two three four", "only the successful cut is restored")

t.open(t.file("guarded-blocks.txt", "abc\ndef\nghi\njkl"))
t.lua [[
  ned.buffer.current():set_span(0,15,{read_only=true})
  ned.view.current():set_selections({{head=1,mark=0},{head=9,mark=8}}, {region="active"})
]]
t.keys "C-x SPC <f11>"
t.expect_text("guarded-blocks.txt", "abc\ndef\nghi\njkl")
t.ok(state().active and state().rect, "all refused cuts keep the rectangles")
t.eq(state().ring[1], "one")
