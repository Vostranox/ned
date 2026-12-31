-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git
-- Dropping the last stash removes both the loose tip and the packed value it hid.

local t = ned.test
local g = dofile(t.root() .. "/tests/data/git/prompt-at-point.lua")
local first = g.git("rev-parse", "refs/stash")
g.git("stash", "push", "-m", "second")
g.git("pack-refs", "--all")
g.command("git.stash_pop")
g.selected("stash@{0}")
t.keys "RET"
g.wait(function() return g.git("stash", "list", "--format=%H") == first end, "pop left the first stash")
t.eq(g.git("diff", "--cached", "--name-only"), "b.py")
t.eq(g.git("rev-parse", "refs/stash"), first)

g.command("git.stash_drop")
g.selected("stash@{0}")
t.keys "RET"
g.wait(function() return g.git("stash", "list") == "" end, "last stash dropped")
t.ok(t.git.git(g.dir, "rev-parse", "--verify", "refs/stash").code ~= 0)
