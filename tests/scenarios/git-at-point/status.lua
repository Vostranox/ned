-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- ext: git
-- Git prompts use the file or revision under point in the status buffer.

local t = ned.test
local g = dofile(t.root() .. "/tests/data/git/prompt-at-point.lua")
g.command("git.status_dwim")
g.point("demo", "Unstaged changes (2)")
t.keys "TAB"
g.point("demo", "modified   a.txt")
t.keys "X f"
g.selected("a.txt")
t.keys "C-g"
g.point("demo", "modified   b.py")
t.keys "TAB"
g.point("demo", "+    return 20")
t.keys "X f"
g.selected("b.py")
t.keys "C-g"
g.point("demo", "+    return 20")
g.command("git.log_line")
g.wait(function()
  return t.screen():find("Commits of b.py:6 ", 1, true) and t.screen():find("Initial commit", 1, true)
end, "Line history used the new side of the unstaged hunk")
t.keys "C-g"
g.point("demo", "main Add helper")
t.keys "b b"
g.selected("main")
t.keys "C-g"
g.point("demo", "origin/main Upstream change")
g.command("git.show_commit")
g.selected("origin/main")
t.keys "RET"
g.point("revision: demo", "Upstream change")
