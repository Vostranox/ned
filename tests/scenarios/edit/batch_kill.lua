-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

local t = ned.test
t.scheme "emacs"
t.open(t.file("first.txt", "first"))
t.open(t.file("keep.txt", "keep"))
t.open(t.file("shown.txt", "shown"))
t.open(t.file("late.txt", "clean"))
t.open(t.file("draft.txt", "notes"))
t.type "new "
t.open(t.file("last.txt", "last"))
t.open(t.file("current.txt", "current"))
t.lua [[ other = ned.window.current():split("right") ]]
t.keys "M-x buffer.kill_others RET C-g"
t.expect_text("first.txt", "first")
t.keys "M-x buffer.kill_others RET"
t.lua [[
  ned.buffer.get("late.txt"):insert(0, "was ")
  ned.buffer.get("keep.txt").keep = true
  other:set_buffer(ned.buffer.get("shown.txt"))
]]
t.keys "n"
t.eq(t.buffer("first.txt"), nil)
t.eq(t.buffer("last.txt"), nil)
t.expect_text("keep.txt", "keep")
t.expect_text("shown.txt", "shown")
t.expect_text("late.txt", "was clean")
t.expect_text("draft.txt", "new notes")
t.expect_echo_match "draft%.txt"

t.lua [[ ned.buffer.get("keep.txt").keep = false ]]
t.keys "M-x buffer.kill_matching RET Files RET"
t.type [[keep.txt\|draft.txt]]
t.keys "RET"
t.lua [[ ned.buffer.get("keep.txt").keep = true ]]
t.keys "n"
t.expect_text("keep.txt", "keep")
t.expect_echo_match "keep%.txt"
