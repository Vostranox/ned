-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- Region undo and redo follow the selected changes, including through the undo tree.

local t = ned.test
t.scheme "ned-adv360"

local function text()
  return t.buffer("scratch")
end

local function edit(from, to, new)
  -- Each call is its own command, so each makes its own change in the history.
  t.lua(([[ned.window.current().buffer:replace(%d, %d, %q)]]):format(from, to, new))
end

local function at(pos)
  t.lua(("ned.window.current():set_selections({ %d })"):format(pos))
end

local function changes()
  t.lua [[ned.window.current().buffer:insert(0, "alpha beta gamma delta\n")]]
  edit(0, 5, "ALPHA")
  edit(11, 16, "GAMMA")
  edit(6, 10, "BETA")
end

changes()
t.eq(text(), "ALPHA BETA GAMMA delta\n")
at(0)
t.keys "n c c b"
t.eq(text(), "ALPHA beta GAMMA delta\n", "the newest change inside the region")
t.expect_echo_match "Undo in region"
t.keys "b"
t.eq(text(), "alpha beta GAMMA delta\n", "the repeat goes on in the region")
t.keys "b"
t.expect_echo_match "No further undo information for region"

t.keys "B"
t.eq(text(), "ALPHA beta GAMMA delta\n", "the region undo redone")

t.lua "ned.window.current().buffer:delete(0, ned.window.current().buffer:len())"
changes()
t.lua "ned.window.current():set_selections({ { head = 5, mark = 0 } }, { region = 'inactive' })"
t.keys "C-/ b"
t.eq(text(), "alpha BETA GAMMA delta\n", "only the region's change")

t.lua "ned.window.current().buffer:delete(0, ned.window.current().buffer:len())"
changes()
at(0)
t.keys "C-/ 3 b"
t.eq(text(), "alpha beta gamma delta\n", "three changes undone")

t.lua "ned.window.current().buffer:delete(0, ned.window.current().buffer:len())"
changes()
t.keys "C-x u"
t.ok(t.screen():find("●", 1, true), "the current state marked: " .. t.screen())
t.keys "h"
t.eq(text(), "ALPHA beta GAMMA delta\n", "one state back, at once")
t.keys "h"
t.eq(text(), "ALPHA beta gamma delta\n")
t.keys "i"
t.eq(text(), "ALPHA beta GAMMA delta\n", "forward again")
t.keys "C-t"
t.eq(text(), "ALPHA BETA GAMMA delta\n", "quitting goes back to the state it opened in")
t.ok(not t.screen():find("●", 1, true), "the view closed")

t.keys "C-x u h h RET"
t.eq(text(), "ALPHA beta gamma delta\n", "RET keeps the state")
t.ok(not t.screen():find("●", 1, true), "the view closed")

t.lua "ned.window.current().buffer:delete(0, ned.window.current().buffer:len())"
changes()
t.keys "C-x u"
t.lua [[ned.buffer.get("scratch"):replace(17, 22, "DELTA")]]
t.keys "h"
t.eq(text(), "ALPHA BETA GAMMA delta\n", "one state back from the change made elsewhere")
t.expect_echo_match "Refresh"
t.keys "C-t"
t.eq(text(), "ALPHA BETA GAMMA DELTA\n", "quitting keeps the change made elsewhere")

-- An edit keeping its own selection still undoes as one command.
t.scheme "emacs"
local original = "one\ntwo\nthree\nfour\nfive\n"
for i, case in ipairs {
  { "{mark=4,head=14}", "move_lines_down" },
  { "{mark=4,head=14}", "move_lines_down", "move_lines_down", "move_lines_up" },
  { "{mark=4,head=14}", "swap_lines_down" },
  { "{mark=4,head=7},{mark=8,head=13}", "toggle_line_comment" },
  { "{mark=0,head=14}", "sort_lines", "toggle_line_comment" },
} do
  local name = ("kept%d.py"):format(i)
  t.open(t.file(name, original))
  t.settle()
  t.lua(('ned.view.current():set_selections({%s}, {region="active"})'):format(case[1]))
  for j = 2, #case do
    t.keys("M-x edit." .. case[j] .. " RET")
    t.settle()
  end
  t.ok(t.buffer(name) ~= original, case[2])
  for _ = 2, #case do t.keys "C-/" end
  t.eq(t.buffer(name), original, case[2])
end

local names = "alpha\nbeta\ngamma\n"
t.open(t.file("names.txt", names))
t.keys "C-x h C-S-c C-S-c M-@ M-m e s ("
t.settle()
t.eq(t.buffer("names.txt"), "(alpha)\n(beta)\n(gamma)\n")
t.keys "C-/"
t.eq(t.buffer("names.txt"), names, "undo all three surrounds together")

t.open(t.file("edge.txt", "aa\nbb\n"))
t.lua [[ ned.view.current():set_selections({{mark=3,head=5}}, {region="active"}) ]]
for _ = 1, 2 do
  t.keys "M-x edit.move_lines_up RET"
  t.settle()
  t.expect_text("edge.txt", "bb\naa\n")
end
t.keys "C-/"
t.expect_text("edge.txt", "aa\nbb\n")

t.open(t.file("unmark.txt", "one two"))
t.lua [[ ned.view.current():set_selections({{mark=0,head=3},{mark=4,head=7}}, {region="active"}) ]]
t.keys "M-m e s ("
t.expect_text("unmark.txt", "(one) (two)")
t.keys "M-x cursors.unmark_next RET"
t.eq(t.lua("return #ned.view.current():selections()"), 1)
t.keys "C-/"
t.expect_echo_match "Undo in region"
t.expect_text("unmark.txt", "one (two)")

-- A failed or clamped primary cursor must not make undo reach outside the selection.
t.config [[ ned.keymap.set("global", "<f6>", "select.match_inside") ]]
for i, case in ipairs {
  { "{0,4}", "<f6> ( C-/", "x (word) TAIL", 3 },
  { "{{head=0,mark=0},{head=3,mark=7}}", "C-/", "x (word) TAIL", 3 },
  { "{{head=3,mark=7},{head=9,mark=13}}", "C-/", "x (WORD) tail", 9, 2 },
} do
  local name = ("selected%d.txt"):format(i)
  t.open(t.file(name, "x (word) tail"))
  edit(3, 7, "WORD")
  edit(9, 13, "TAIL")
  t.lua(('ned.view.current():set_selections(%s, {region="active",primary=%d})'):format(case[1], case[5] or 1))
  t.keys(case[2])
  t.expect_echo "Undo in region"
  t.expect_text(name, case[3])
  local s = t.lua "return ned.view.current():selections()[1]"
  t.eq(s.head, case[4], "point follows the region used for undo")
  t.eq(s.mark, case[4], "the region's mark follows the replacement")
  t.keys "C-?"
  t.expect_text(name, "x (WORD) TAIL")
end

t.open(t.file("untouched.txt", "x (word) tail"))
edit(9, 13, "TAIL")
t.lua [[ ned.view.current():set_selections({0,{head=3,mark=7}}, {region="active"}) ]]
t.keys "C-/"
t.expect_echo_match "No further undo information"
t.expect_text("untouched.txt", "x (word) TAIL")
t.ok(t.lua "return ned.view.current():selections()[1].primary", "a refused undo keeps the primary cursor")
