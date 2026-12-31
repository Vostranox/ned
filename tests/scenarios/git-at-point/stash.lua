-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- ext: git
-- Applying from the stash list defaults to the entry at point.

local t = ned.test
local g = dofile(t.root() .. "/tests/data/git/prompt-at-point.lua")
g.git("stash", "push", "-u", "-m", "newer stash")
g.command("git.status_dwim")
g.point("demo", "Stashes (2)")
t.keys "<end> k"
g.wait(function() return t.screen():find("Drop all stashes?", 1, true) end, "Discard on the heading")
t.keys "n"
t.keys "M-4"
g.point("demo", "\nUnmerged into")
t.keys "k"
t.ok(t.git.wait(20000))
t.eq(t.lua("return ned.buffer.current().name"), "demo", "The separator does not offer to clear stashes")
g.point("demo", "newer stash")
t.keys "h k"
g.wait(function() return t.screen():find("Drop stash", 1, true) end, "Discard on a stash")
t.keys "C-g"
g.command("git.stash_list")
g.point("stashes: demo", "Stashes (2)")
t.keys "k"
g.wait(function() return t.screen():find("Drop all stashes?", 1, true) end, "Discard on the list heading")
t.keys "n"
t.keys "<end> z k"
g.wait(function() return t.screen():find("Drop all stashes?", 1, true) end, "Drop on the list heading")
t.keys "n"
g.point("stashes: demo", "WIP stash")
t.keys "z a"
g.selected("stash@{1}")
t.keys "RET"
g.wait(function() return g.git("diff", "--", "README.md"):find("+stash me", 1, true) end, "Applied older stash")
t.eq(g.git("diff", "--", "a.txt"), "", "Newer stash was not applied")
