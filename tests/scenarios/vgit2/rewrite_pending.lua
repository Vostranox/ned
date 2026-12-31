-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A fixup must not commit a merge resolution, even when the merge started while the question was open.
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.git("switch", "-q", "-c", "topic")
local topic = r.commit("Theirs", { ["a.txt"] = "topic\n" })
r.git("switch", "-q", "main")
local head = r.commit("Ours", { ["a.txt"] = "main\n" })
r.open()
r.run "git.log_current"
r.shows "Ours"
r.shows "Base"
t.lua [[ ned.view.current():set_selections({ ned.buffer.current():text():find("Base", 1, true) - 1 }) ]]
r.run "git.commit_instant_fixup"
r.answer("Target commit", "")
r.shows "rewriting 1 commit after it?"
t.eq(t.git.git(r.dir, "merge", "topic").code, 1)
r.write("a.txt", "the resolution\n")
r.git("add", "a.txt")
local index = r.git("write-tree")
local function still_merging()
  r.idle()
  t.eq(r.git("rev-parse", "HEAD"), head)
  t.eq(r.git("rev-parse", "MERGE_HEAD"), topic)
  t.eq(r.git("write-tree"), index)
  t.eq(r.git("show", ":a.txt"), "the resolution")
end
t.keys "y"
r.echoes "nothing was committed"
still_merging()

r.run "git.commit_instant_squash"
r.echoes "A merge is in progress"
still_merging()
r.git("merge", "--abort")

t.eq(t.git.git(r.dir, "rebase", "topic").code, 1)
r.write("a.txt", "a new resolution\n")
r.git("add", "a.txt")
r.run "git.commit_instant_fixup"
r.echoes "Rebase already in progress"
r.idle()
t.eq(r.git("rev-parse", "REBASE_HEAD"), head)
t.eq(r.git("rev-parse", "HEAD"), topic)
t.eq(r.git("show", ":a.txt"), "a new resolution")
r.run "git.rebase_abort"
r.shows "Abort this rebase?"
r.write("a.txt", "a later resolution\n")
t.keys "y"
r.echoes "a.txt changed meanwhile: nothing was aborted"
r.idle()
t.eq(r.git("rev-parse", "REBASE_HEAD"), head)
t.eq(r.read("a.txt"), "a later resolution\n")
