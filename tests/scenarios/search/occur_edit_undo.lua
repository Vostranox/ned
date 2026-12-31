-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Changes typed separately in a results list form one undo step in the source.

local t = ned.test
t.scheme "ned-adv360"
t.file("notes.txt", "alpha foo\nbeta\nfoo gamma foo\n")
t.open "notes.txt"

local function select_window_of(name)
  t.lua(([[
    for _, w in ipairs(ned.window.list()) do
      if w.buffer.name == %q then w:select() end
    end
  ]]):format(name))
end

t.keys "M-x"
t.type "search.lines"
t.keys "RET"
t.type "foo"
t.keys "RET"
t.settle()
local list = "Results"
t.eq(t.lua "return ned.buffer.current().name", list, "the popup rule selects the occur buffer")
t.eq(t.lua "return ned.buffer.current().mode", "results", "the list of matching lines")
t.ok(t.lua [[ return ned.mode.derived_p("results", "compile-output") ]], "results inherits from compile-output")
t.ok(t.buffer(list):find('^lines "foo" in notes%.txt'), t.buffer(list))

t.keys "M-a"
t.expect_echo "Editing the list: C-c C-c commits, M-a aborts"
t.lua(([[
  local text = ned.buffer.get(%q):text()
  ned.view.current():set_selections({ text:find("alpha", 1, true) - 1 })
]]):format(list))
t.keys "t"
for c in ("abc"):gmatch(".") do
  t.type(c)
  t.settle()
end
t.expect_text("notes.txt", "abcalpha foo\nbeta\nfoo gamma foo\n")

t.keys "C-x C-s"
t.settle()
t.expect_messages "Applied 1 edits"
t.eq(t.lua "return ned.buffer.get('notes.txt').modified", false, "the source was saved")

select_window_of "notes.txt"
t.keys "b"
t.expect_text("notes.txt", "alpha foo\nbeta\nfoo gamma foo\n")
t.keys "B"
t.expect_text("notes.txt", "abcalpha foo\nbeta\nfoo gamma foo\n")
