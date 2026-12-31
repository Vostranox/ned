-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A refused buffer kill also keeps its window open.

local t = ned.test
t.area_keys()
t.config [[
  refuse = true
  ned.on("buffer.kill_query", function() return not refuse end)
]]
t.lua [[ scratch = ned.buffer.current() ]]
t.file("work.txt", "saved line\n")
t.open "work.txt"
t.keys "C-x 2"
t.type "UNSAVED "

t.keys "C-x 4 0"
t.ok(t.buffer "work.txt", "the subscriber refused the kill")
t.eq(t.lua "return #ned.window.list()", 2, "the window stays with its buffer")

t.lua [[ refuse = false ]]
t.keys "C-x 4 0"
t.ok(t.screen():find("Buffer work.txt modified; kill anyway? (y, n, s)", 1, true), "a modified buffer asks")
t.keys "n"
t.ok(t.buffer "work.txt", "no keeps the buffer")
t.eq(t.lua "return #ned.window.list()", 2, "and its window")

t.keys "C-x 4 0 y"
t.eq(t.buffer "work.txt", nil, "killed")
t.eq(t.lua "return #ned.window.list()", 1, "with its window")

t.lua [[ ned.window.current():set_buffer(scratch) ]]
t.keys "C-x 4 0"
t.eq(t.buffer "scratch", nil, "the scratch buffer went")
t.eq(t.lua "return #ned.window.list()", 1, "the sole window stays")
t.eq(t.lua "return ned.window.current().buffer.name", "Messages", "showing the buffer left")

t.keys "C-x 4 0"
t.expect_echo "Messages keeps the editor's messages"
t.ok(t.buffer "Messages", "the log stays")
