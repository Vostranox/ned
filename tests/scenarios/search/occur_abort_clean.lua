-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Aborting edits in a results list restores each source's modified state without losing other edits.

local t = ned.test
t.area_keys()
t.file("a.txt", "alpha\n")
t.file("b.txt", "beta\nend\n")
t.file("c.txt", "gamma\n")
t.open "a.txt"
t.open "c.txt"
t.open "b.txt"

t.lua [[ ned.buffer.get("b.txt"):insert(5, "X") ]]
t.eq(t.lua "return ned.buffer.get('b.txt').modified", true, "b.txt is modified before the session")

t.lua [[
  local buf = ned.list.create {
    name = "sources", mode = "results", text = "      1:alpha\n      1:beta\n      1:gamma\n",
  }
  ned.list.items(buf):set {
    { from = 0, to = 13, target = { buffer = ned.buffer.get("a.txt"), line = 1 } },
    { from = 14, to = 26, target = { buffer = ned.buffer.get("b.txt"), line = 1 } },
    { from = 27, to = 40, target = { buffer = ned.buffer.get("c.txt"), line = 1 } },
  }
  ned.list.show(buf, "here")
]]

local function type_before(needle, text)
  t.lua(([[
    local list = ned.buffer.get("sources")
    ned.view.current():set_selections({ list:text():find(%q, 1, true) - 1 })
  ]]):format(needle))
  t.type(text)
  t.settle()
end

t.keys "M-a"
t.expect_echo "Editing the list: C-c C-c commits, C-c C-k aborts"
type_before("alpha", "Q")
type_before("beta", "R")
type_before("gamma", "S")
t.expect_text("a.txt", "Qalpha\n")
t.expect_text("b.txt", "Rbeta\nXend\n")
t.expect_text("c.txt", "Sgamma\n")

t.lua [[ ned.spawn(function() ned.buffer.get("c.txt"):save() end) ]]
t.settle()
t.eq(t.lua "return ned.buffer.get('c.txt').modified", false, "c.txt was saved")

t.keys "M-a"
t.settle()
t.expect_echo "Edits abandoned"
t.expect_text("a.txt", "alpha\n")
t.expect_text("b.txt", "beta\nXend\n")
t.expect_text("c.txt", "gamma\n")
t.eq(t.lua "return ned.buffer.get('a.txt').modified", false, "a.txt was clean before its first edit")
t.eq(t.lua "return ned.buffer.get('b.txt').modified", true, "b.txt was modified before the session")
t.eq(t.lua "return ned.buffer.get('c.txt').modified", true, "c.txt's file holds the abandoned edit")

t.keys "M-a"
type_before("alpha", "Q")
t.lua [[ ned.buffer.get("a.txt"):insert(7, "new\n") ]]
t.keys "M-a"
t.settle()
t.expect_text("a.txt", "alpha\nnew\n")
t.eq(t.lua "return ned.buffer.get('a.txt').modified", true)
