-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A branch created from a stash uses the chosen entry even if the stash numbers change.
-- ext: git, proc

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.write("a.txt", "chosen\n")
r.git("stash", "push", "-q", "-m", "chosen")
r.open()
r.run "git.stash_list"
r.eventually(function()
  return (t.buffer("stashes: repo") or ""):find("stash@{0}", 1, true) ~= nil
end, "the stashes show")
local text = t.buffer "stashes: repo"
t.lua(("ned.view.current():set_selections({%d})"):format(text:find("stash@{0}", 1, true) - 1))

local function push(name)
  r.write("b.txt", name .. "\n")
  r.git("stash", "push", "-q", "-m", name)
end
local function subjects() return r.git("stash", "list", "--format=%gs") end

local chosen = r.git("rev-parse", "stash@{0}")
r.run "git.branch_create"
r.answer("Create branch starting at (default stash@{0})", "")
r.shows "Name for new branch"
push "newer"
t.type "at-stash"
t.keys "RET"
r.eventually(function() return r.has "refs/heads/at-stash" end, "the branch is made")
t.eq(r.git("rev-parse", "at-stash"), chosen, "at the stash chosen")
r.git("stash", "drop", "-q")
r.idle()

r.run "git.branch_and_checkout"
r.answer("Create and checkout branch starting at (default stash@{0})", "")
r.shows "Name for new branch"
push "newer"
t.type "from-stash"
t.keys "RET"
r.eventually(function() return subjects() == "On main: newer" end, "only the stash chosen goes")
r.idle()
t.eq(r.git("branch", "--show-current"), "from-stash")
t.eq(r.read "a.txt", "chosen\n", "its change is applied")
t.eq(r.read "b.txt", "b\n", "the newer stash's is not")
