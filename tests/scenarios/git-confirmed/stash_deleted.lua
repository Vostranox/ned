-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A staged new file deleted before stashing survives only in the stash's index.
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.open()

local function change()
  r.write("new.txt", "staged only\n")
  r.write("a.txt", "staged\n")
  r.git("add", "new.txt", "a.txt")
  assert(os.remove(r.dir .. "/new.txt"))
  r.write("b.txt", "unstaged\n")
end
local function check(what)
  t.eq(r.git("ls-tree", "-r", "--name-only", "stash@{0}"), "README\na.txt\nb.txt", what .. ": the work tree")
  t.eq(r.git("ls-tree", "-r", "--name-only", "stash@{0}^2"), "README\na.txt\nb.txt\nnew.txt", what .. ": the index")
  t.eq(r.git("show", "stash@{0}:a.txt"), "staged")
  t.eq(r.git("show", "stash@{0}:b.txt"), "unstaged")
end

change()
r.run "git.snapshot_both"
r.eventually(function() return r.git("stash", "list") ~= "" end, "the snapshot is saved")
check "a snapshot"
t.eq(r.git("status", "--porcelain"), "M  a.txt\n M b.txt\nAD new.txt", "it leaves everything in place")
r.git("stash", "drop", "-q")
r.idle()

r.run "git.stash_both"
r.answer("Stash message", "both")
r.eventually(function() return r.git("status", "--porcelain") == "" end, "a stash cleans up")
r.idle()
check "a stash"
t.ok(not tostring(t.echo()):find("Kept stash", 1, true), tostring(t.echo()))

-- The stash records the deletion, but has no copy of the replacement.
r.git("rm", "-q", "a.txt")
r.write("a.txt", "untracked draft\n")
r.run "git.stash_both"
r.answer("Stash message", "deletion")
r.echoes "Clean-up stopped: a.txt"
t.ok(not t.echo():find("stash_finish_cleanup", 1, true), t.echo())
t.ok(not t.echo():find("manually", 1, true), t.echo())
r.idle()
t.ok(not r.has "stash@{0}:a.txt")
r.run "git.stash_finish_cleanup"
r.echoes "Left files in place: a.txt"
t.ok(not t.echo():find("manually", 1, true), t.echo())
t.eq(r.read("a.txt"), "untracked draft\n")
t.eq(r.git("ls-files", "--", "a.txt"), "")
