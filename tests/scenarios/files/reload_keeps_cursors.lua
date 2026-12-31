-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: watch

-- Automatic reload preserves cursor positions and undoes as a single change.

local t = ned.test
t.area_keys()
local path = t.file("notes.txt", "one\ntwo\nthree\nfour\n")
t.open "notes.txt"
t.lua "ned.view.current():set_selections({ 1, 15 })"
t.ok(t.ext("watch", "wait_idle"), "the file is watched")
t.settle()

t.file("notes.txt", "one\nTWO\nthree\nfour\nfive\n")
t.ext("watch", "inject", path, "modified")
t.ok(t.ext("watch", "wait_idle"), "the hub passed the change on")
t.settle()
t.expect_text("notes.txt", "one\nTWO\nthree\nfour\nfive\n")
t.eq(t.lua "return ned.view.current():selections()[1].head", 1, "a cursor before the change stays")
t.eq(t.lua "return ned.view.current():selections()[2].head", 15, "a cursor after it stays on its text")
t.eq(t.lua "return ned.buffer.current().modified", false, "the buffer holds its file's text")
t.ok((t.lua "return ned.modeline.format()"):find("↻ external", 1, true), "the mode line names the change")

t.keys "C-/"
t.expect_text("notes.txt", "one\ntwo\nthree\nfour\n")
t.eq(t.lua "return ned.buffer.current().modified", true, "undone, the buffer differs from its file")
