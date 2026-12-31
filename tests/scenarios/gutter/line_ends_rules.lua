-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc

-- If a new line-end rule hides the hunk at point, staging or reverting must leave the next hunk alone.

local t = ned.test
t.scheme "ned-adv360"
local h = dofile(t.root() .. "/tests/scenarios/gutter/support/line_ends.lua")

local dir, path = h.repository("gone", h.numbered("\n"))
local info = dir .. "/.git/info"
t.proc.run("mkdir", "-p", info)
local bytes = h.numbered("\n", { [3] = "line 3\r\n", [30] = "thirty" })
h.edit(path, bytes)
t.open(path)
h.expect_bars(dir, "3 30", "a line ending and an edit")
t.ok(t.git.wait(20000), "git is idle")
local index = h.index(dir)
h.go(3)
h.write(info .. "/attributes", "*.txt text\n")
t.keys "C-x v S"
h.says "The hunk changed meanwhile; try again"
h.expect_bars(dir, "30", "the bars under the new rule")
t.eq(h.index(dir), index, "nothing is staged")
h.write(info .. "/attributes", "*.txt -text\n")
t.lua [[ ned.window.current():set_buffer(ned.buffer.get("scratch")) ]]
t.settle()
t.lua [[ ned.window.current():set_buffer(ned.buffer.get("f.txt")) ]]
h.expect_bars(dir, "3 30", "the ending counts again")
t.ok(t.git.wait(20000), "git is idle")
h.go(3)
t.keys "C-x v *"
t.settle()
h.write(info .. "/attributes", "*.txt text\n")
t.keys "r"
h.says "The hunk changed meanwhile; try again"
h.expect_bars(dir, "30", "the bars after the revert")
h.same(h.read(path), bytes, "the file")
h.same(t.lua "return ned.buffer.current():text()", bytes, "the buffer")
