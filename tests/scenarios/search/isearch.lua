-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Incremental search tracks match counts, direction and query history through edits and cancellation.

local t = ned.test
t.area_keys()
t.config [[
  for keys, command in pairs {
    ["C-a"] = "isearch.history_next",
    ["C-e"] = "isearch.history_previous",
    ["C-u"] = "isearch.yank",
    ["C-t"] = "isearch.abort",
  } do
    ned.keymap.set("search", keys, command)
  end
]]

local function point()
  return t.lua "return ned.view.current():selections()[1].head"
end

local function move_to(pos)
  t.lua(("ned.view.current():set_selections({%d})"):format(pos))
end

t.lua [[ned.buffer.current():insert(0, "foo bar\nFoo baz\nthe foo_x_bar end\nfoo\n")]]
move_to(0)

t.keys "C-s f o"
t.expect_echo "fo  Search  1/4"
t.eq(point(), 2)
t.type "o"
t.expect_echo "foo  Search  1/4"
t.eq(point(), 3, "point at the end of the first match")

t.keys "C-s"
t.expect_echo "foo  Search  2/4"
t.eq(point(), 11, "the second match: Foo, case folded")
t.keys "C-s C-s"
t.expect_echo "foo  Search  4/4"
t.eq(point(), 37)
t.keys "C-s"
t.expect_echo "foo  Failing search  4/4"
t.eq(point(), 37, "a failing search stays at the last match")
t.keys "C-s"
t.expect_echo "foo  Overwrapped search  1/4"
t.eq(point(), 3, "past where the search started: overwrapped")

t.keys "DEL"
t.expect_echo "foo  Failing search  4/4"
t.keys "DEL"
t.expect_echo "foo  Search  4/4"
t.eq(point(), 37)

t.keys "RET"
t.expect_echo "Mark saved where search started"
t.eq(point(), 37)
t.eq(t.lua "return ned.view.current():selections()[1].mark", 0)

t.keys "C-s C-r"
t.expect_echo "Search backward"
t.keys "C-r"
t.expect_echo "foo  Search backward  4/4"
t.eq(point(), 34, "backward, point at the start of the match")
t.keys "C-r"
t.expect_echo "foo  Search backward  3/4"
t.eq(point(), 20)

t.keys "C-g"
t.expect_echo "Cancelled"
t.eq(point(), 37)

move_to(0)
t.keys "C-s f o o x y"
t.expect_echo "fooxy  Failing search  0/0"
t.keys "C-t"
t.expect_echo "foo  Search  1/4"
t.keys "C-t"
t.expect_echo "Cancelled"
t.eq(point(), 0)

t.keys "C-s F o o"
t.expect_echo "Foo  Search  1/1"
t.eq(point(), 11)
t.keys "M-c"
t.expect_echo "Foo [case insensitive]  Search  2/4"
t.eq(point(), 11)
t.keys "M-c"
t.expect_echo "Foo [case sensitive]  Search  1/1"
t.keys "RET"

move_to(0)
t.keys "C-s f o o SPC e n d"
t.expect_echo "foo end  Search  1/1"
t.eq(point(), 33)
t.keys "RET"

move_to(0)
t.keys "C-s t h C-w"
t.expect_echo "the  Search  1/1"
t.keys "C-g"
t.lua [[ned.kill.new("bar")]]
move_to(0)
t.keys "C-s C-u"
t.expect_echo "bar  Search  1/2"
t.eq(point(), 7)
t.keys "C-g"

move_to(0)
t.keys "C-s f o o M-c"
t.expect_echo "foo [case sensitive]  Search  1/3"
t.keys "C-s"
t.expect_echo "foo  Search  2/3"
t.eq(point(), 23, "Foo is passed over")
t.keys "C-g"
move_to(0)
t.keys "C-s b a ."
t.expect_echo "ba.  Failing search  0/0"
t.keys "M-r"
t.expect_echo "ba.  Regexp search  1/3"
t.keys "C-s"
t.expect_echo "ba.  Regexp search  2/3"
t.eq(point(), 15, "the next match after point")
t.keys "RET"

move_to(0)
t.keys "C-s C-e"
t.expect_echo "foo end  Search  1/1"
t.eq(point(), 33)
t.keys "C-e"
t.expect_echo "Foo  Failing case-sensitive search  1/1"
t.keys "M-<"
t.expect_echo "Foo  Overwrapped search  1/1"
t.eq(point(), 11, "from the top after a failure: wrapped, as Emacs says")
t.keys "C-a"
t.expect_echo "foo end  Overwrapped search  1/1"
t.eq(point(), 33, "the search stays wrapped")
t.keys "C-g"

move_to(20)
t.keys "C-s f o o M->"
t.expect_echo "foo  Search  4/4"
t.eq(point(), 37)
t.keys "M-<"
t.expect_echo "foo  Search  1/4"
t.eq(point(), 3)
t.keys "C-g"

t.lua [[ned.view.current():set_selections({{head = 7, mark = 4}}, {region = "active"})]]
t.keys "C-s"
t.expect_echo "bar  Search  2/2"
t.eq(point(), 29, "the next occurrence after the region")
t.eq(t.lua "return ned.view.current():selections()[1].mark", 4, "the region's mark stays, inactive")
t.keys "RET"

t.lua [[ned.view.current():set_selections({{head = 4, mark = 7}}, {region = "active"})]]
t.keys "C-r"
t.expect_echo "bar  Search backward  1/2"
t.eq(point(), 4, "the region's own text")
t.keys "C-g"
move_to(24)
t.keys "C-r f o o C-w"
t.expect_echo "foo_x  Search backward  1/1"
t.eq(point(), 20)
t.keys "C-g"

move_to(0)
t.keys "C-u C-s b a ."
t.expect_echo "ba.  Regexp search  1/3"
t.keys "C-g"

move_to(0)
t.keys "C-s f o o SPC M-s SPC"
t.expect_echo "foo  [match spaces literally]  Search  1/2"
t.keys "e"
t.expect_echo "foo e  Failing search  0/0"
t.keys "C-g C-g"
move_to(0)
t.keys "C-s b a r C-q C-j"
t.expect_echo "bar^J  Search  1/1"
t.eq(point(), 8, "past the line break after the first bar")
t.keys "C-g"

t.lua [[local b = ned.buffer.current(); b:delete(0, b:len()); b:insert(0, "ññññññfoo bar foo")]]
move_to(0)
t.keys "C-s f o o C-s"
t.expect_echo "foo  Search  2/2"
t.eq(point(), 23)
t.lua [[ned.buffer.current():delete(0, 12)]]
t.keys "DEL"
t.expect_echo "foo  Search  1/2"
t.eq(point(), 3, "the first match, where the edit moved it")
t.keys "RET"
t.type "x"
t.eq(t.lua "return ned.buffer.current():text()", "foox bar foo")

t.lua [[
  ned.opt.search.select_match = true
  local b = ned.buffer.current()
  b:replace(0, b:len(), "FOO foo FOO foo")
  ned.view.current():set_selections({0, 8})
]]
t.keys "C-s f o o M-c RET"
t.type "x"
t.eq(t.lua "return ned.buffer.current():text()", "FOO x FOO x", "case changed at both cursors")

t.lua [[
  local b = ned.buffer.current()
  b:replace(0, b:len(), "FOO FOO FOO")
  ned.view.current():set_selections({4, 8})
]]
t.keys "C-s f o o M-c M-c RET"
t.type "x"
t.eq(t.lua "return ned.buffer.current():text()", "FOO x x", "a failed toggle keeps both retry positions")
