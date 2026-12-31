-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git
-- Autosquash requires confirmation before flattening a merge and rechecks the current branch.

local t = ned.test
local g = assert(loadfile(t.root() .. "/tests/data/git/prompt-at-point.lua"))("merged")
g.git("branch", "start", "HEAD~2")
g.git("branch", "--set-upstream-to=start")
local head = g.git("rev-parse", "HEAD")

local function autosquash()
  g.command("git.rebase_autosquash")
  g.wait(function() return t.screen():find("Proceed despite merge in rebase range?", 1, true) end, "the merge warning")
end

autosquash()
t.keys "n"
t.ok(t.git.wait(20000))
t.eq(g.git("rev-parse", "HEAD"), head, "declining keeps the merge")

-- Keep the tip and upstream the same so only the branch changes.
autosquash()
g.git("switch", "-q", "-c", "other")
g.git("branch", "--set-upstream-to=start")
t.keys "y"
t.ok(t.git.wait(20000))
t.eq(g.git("rev-parse", "other"), head, "the new branch keeps the merge")
