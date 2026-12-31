-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Matching lines stay linked to their sources for navigation, live edits and rollback.

local t = ned.test
t.area_keys()
t.config [[ned.keymap.set("search", "M-a", "isearch.export")]]

local function point()
  return t.lua "return ned.view.current():selections()[1].head"
end

local function select_window_of(name)
  t.lua(([[
    for _, w in ipairs(ned.window.list()) do
      if w.buffer.name == %q then w:select() end
    end
  ]]):format(name))
end

local function move_to_text(name, needle)
  t.lua(([[
    local text = ned.buffer.get(%q):text()
    ned.view.current():set_selections({ text:find(%q, 1, true) - 1 })
  ]]):format(name, needle))
end

t.file("notes.txt", "alpha foo\nbeta\nfoo gamma foo\n")
t.open "notes.txt"

t.keys "C-s f o o M-a"
t.settle()
local list = "lines: foo"
t.expect_text(list, 'lines "foo" in notes.txt   3 matches in 2 lines\n      1:alpha foo\n      3:foo gamma foo\n')
t.expect_messages 'Searched 1 buffer; 3 matches for "foo"'
t.eq(t.lua(("return ned.list.items(ned.buffer.get(%q)):count()"):format(list)), 2, "an item per line")
t.eq(t.lua "return ned.buffer.current().name", list, "the popup rule for occur buffers selects them")
t.expect_screen "occur_popup"
t.eq(point(), #'lines "foo" in notes.txt   3 matches in 2 lines\n', "on the first row")
t.keys "RET"
t.eq(t.lua "return ned.buffer.current().name", "notes.txt")
t.eq(point(), 6)

t.keys "M-g n"
t.eq(point(), 15)

select_window_of(list)
t.keys "C-c C-o"
t.settle()
t.ok(t.screen():find("\n  2  beta", 1, true), "a context line:\n" .. t.screen())
t.keys "C-c C-o"
t.settle()
t.ok(not t.screen():find("\n  2  beta", 1, true), "hidden again:\n" .. t.screen())

select_window_of(list)
t.keys "M-a"
t.expect_echo "Editing the list: C-c C-c commits, C-c C-k aborts"
move_to_text(list, "alpha")
t.type "X"
t.settle()
t.expect_text("notes.txt", "Xalpha foo\nbeta\nfoo gamma foo\n")
t.lua [[
  local b = ned.buffer.current()
  local _, last = b:text():find("Xalpha foo", 1, true)
  b:insert(last, "!")
]]
t.settle()
t.expect_text("notes.txt", "Xalpha foo!\nbeta\nfoo gamma foo\n")

t.keys "M-a"
t.settle()
t.expect_echo "Edits abandoned"
t.expect_text("notes.txt", "alpha foo\nbeta\nfoo gamma foo\n")
t.expect_text(list, 'lines "foo" in notes.txt   3 matches in 2 lines\n      1:alpha foo\n      3:foo gamma foo\n')

move_to_text(list, "alpha")
t.keys "RET"
t.eq(point(), 6, "aborting changes at both ends restores the match column")
select_window_of(list)

t.keys "M-a"
move_to_text(list, "alpha")
t.type "Y"
t.settle()
t.expect_text("notes.txt", "Yalpha foo\nbeta\nfoo gamma foo\n")
t.lua [[ned.buffer.get("notes.txt"):insert(1, "Z")]]
t.keys "M-a"
t.settle()
t.expect_echo_match "Line 1 of notes.txt was changed outside the list of lines"
t.expect_text("notes.txt", "YZalpha foo\nbeta\nfoo gamma foo\n")

t.keys "C-x C-s"
t.settle()
t.expect_messages "Applied 1 edits, 1 not saved"
t.eq(t.lua "return ned.buffer.get('notes.txt').modified", true, "Z was typed outside the list")

t.keys "g"
t.settle()
t.expect_text(list, 'lines "foo" in notes.txt   3 matches in 2 lines\n      1:YZalpha foo\n      3:foo gamma foo\n')

select_window_of("notes.txt")
t.keys "C-s q q q M-a"
t.settle()
t.expect_messages 'Searched 1 buffer; no matches for "qqq"'
t.eq(t.lua "return ned.buffer.get('lines: qqq') == nil", true)

select_window_of(list)
t.keys "r"
t.eq(t.lua "return ned.buffer.current().name", "Results: notes.txt")

select_window_of("notes.txt")
move_to_text("notes.txt", "YZalpha")
t.keys "C-M-s f o o C-j M-a"
t.settle()
local lines = t.buffer "lines: foo^J" or ""
t.ok(lines:find("      1:YZalpha foo\n       :beta\n      3:foo gamma foo\n       :\n", 1, true), lines)
t.expect_messages 'Searched 1 buffer; 2 matches for "foo^J"'

t.lua [[
  local text = ("the quick brown fox jumps over the lazy dog each time\n"):rep(4096)
  local b = ned.buffer.create { name = "prose", text = text }
  ned.window.current():set_buffer(b)
  ned.window.current():set_selections({ 0 })
]]
local stalls = t.lua "return ned.perf.report().core.stall_count"
t.keys "C-s e M-a"
t.settle()
t.expect_messages 'Searched 1 buffer; 20480 matches for "e"'
t.eq(t.lua "return ned.perf.report().core.stall_count", stalls, "no update of the stream stalled")

local both = t.file("both.txt", "aa needle bb\n")
t.open(both)
t.keys "C-s n e e d l e M-a"
t.settle()
t.keys "M-a"
t.lua [[
  local b = ned.buffer.current()
  local first, last = b:text():find("aa needle bb", 1, true)
  b:replace(first - 1, last, "Xaa needle bbY")
]]
t.keys "C-c C-c"
t.settle()
t.expect_text("both.txt", "Xaa needle bbY\n")
move_to_text("lines: needle", "Xaa")
t.keys "RET"
t.eq(point(), 4, "one field update can change both sides of a match")
