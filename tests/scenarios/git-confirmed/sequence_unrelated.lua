-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.git("switch", "-q", "-c", "topic")
r.commit("Topic", { ["a.txt"] = "topic\n" })
r.git("switch", "-q", "main")
local head = r.commit("Main", { ["a.txt"] = "main\n" })
t.eq(t.git.git(r.dir, "cherry-pick", "topic").code, 1)
r.write("a.txt", "resolution\n")
r.write("b.txt", "unrelated\n")
r.git("add", "-u")
local index = r.git("write-tree")
r.open()
for _, action in ipairs { "skip", "abort" } do
  r.run("git.sequencer_" .. action)
  r.echoes 'would discard changes in "b.txt"'
  r.idle()
  t.eq(r.git("rev-parse", "HEAD"), head)
  t.eq(r.git("write-tree"), index)
  t.eq(r.read("a.txt"), "resolution\n")
  t.eq(r.read("b.txt"), "unrelated\n")
end

-- A plain working edit survives even if it changes while the question is open.
r.git("restore", "--staged", "b.txt")
r.run "git.sequencer_skip"
r.shows '"a.txt" — Skip and discard changes?'
t.ok(not (t.buffer("Minibuf-1") or ""):find("b.txt", 1, true))
t.keys "n"
r.idle()
r.run "git.sequencer_abort"
r.shows '"a.txt" — Abort this cherry-pick?'
r.write("b.txt", "later\n")
t.keys "y"
r.idle()
t.ok(not r.has("CHERRY_PICK_HEAD"))
t.eq(r.read("b.txt"), "later\n")

-- Apply starts with that edit staged. A stopped pick may have only a todo.
r.git("add", "b.txt")
r.run "git.cherry_apply"
r.answer("Apply changes", "topic")
r.idle()
t.eq(r.git("diff", "--name-only", "--diff-filter=U"), "a.txt")
for _, action in ipairs { "skip", "abort" } do
  r.run("git.sequencer_" .. action)
  r.echoes 'would discard changes in "b.txt"'
  r.idle()
  t.eq(r.git("show", ":b.txt"), "later")
end
r.write("a.txt", "resolved\n")
r.git("add", "a.txt")
r.run "git.sequencer_continue"
r.idle()
t.eq(r.git("rev-parse", "HEAD"), head)
t.eq(r.git("show", ":a.txt"), "resolved")
t.eq(r.git("show", ":b.txt"), "later")
t.eq(r.read(".git/sequencer/todo"), nil)
