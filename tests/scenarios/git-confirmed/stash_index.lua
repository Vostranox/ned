-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Stashing the index covers only the state checked before the message prompt.
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.write("a.txt", "staged\n")
r.git("add", "a.txt")
r.open()
local function during_prompt(change)
  r.run "git.stash_index"
  r.shows "Stash message"
  change()
  local index, file, head = r.git("ls-files", "-s"), r.read("a.txt"), r.git("rev-parse", "HEAD")
  t.keys "RET"
  r.echoes "nothing was stashed"
  r.idle()
  t.eq(r.git("stash", "list"), "")
  t.eq(r.git("ls-files", "-s"), index)
  t.eq(r.read("a.txt"), file)
  t.eq(r.git("rev-parse", "HEAD"), head)
end

during_prompt(function() r.write("a.txt", "edited\n") end)
r.write("a.txt", "staged\n")
during_prompt(function()
  r.write("b.txt", "staged later\n")
  r.git("add", "b.txt")
end)
during_prompt(function()
  local newer = r.git("commit-tree", "HEAD^{tree}", "-p", "HEAD", "-m", "New HEAD")
  r.git("update-ref", "HEAD", newer)
end)

-- Unstaged changes to paths outside the reverse patch remain independent.
r.run "git.stash_index"
r.shows "Stash message"
r.write("README", "later edit\n")
t.keys "RET"
r.eventually(function()
  return r.has("refs/stash") and r.git("diff", "--cached") == ""
end, "the staged changes were saved")
r.idle()
t.eq(r.git("show", "stash@{0}:a.txt"), "staged")
t.eq(r.git("show", "stash@{0}:b.txt"), "staged later")
t.eq(r.read("README"), "later edit\n")
