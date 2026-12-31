-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Apply can merge a patch into an edit already staged in the same file.
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
local common = ("middle\n"):rep(8)
local function contents(top, bottom)
  return top .. "\n" .. common .. bottom .. "\n"
end
r.commit("Shared", { ["b.txt"] = contents("start", "old") })
r.git("switch", "-q", "-c", "topic")
local first = r.commit("First", { first = "first\n" })
r.commit("Middle", { ["a.txt"] = "topic\n", ["b.txt"] = contents("start", "new") })
local last = r.commit("Last", { last = "last\n" })
local later = r.commit("Later", { ["a.txt"] = "later\n" })
r.git("switch", "-q", "main")
local main = r.commit("Main", { ["a.txt"] = "main\n" })
r.open()

for _, pick in ipairs { true, false } do
  local head = pick and main or later
  local old, new = pick and "old" or "new", pick and "new" or "old"
  r.git("switch", "-q", "-C", "work", head)
  local function apply()
    r.run(pick and "git.cherry_apply" or "git.revert_no_commit")
    r.answer(pick and "Apply changes" or "Revert changes", first .. "^.." .. last)
    r.idle()
    t.eq(r.git("diff", "--name-only", "--diff-filter=U"), "a.txt")
    t.eq(r.read("first"), "first\n")
    t.eq(r.read("last"), nil)
  end

  -- The earlier successful step belongs to the operation.
  apply()
  r.run "git.sequencer_abort"
  r.idle()
  t.eq(r.read(".git/sequencer/todo"), nil)
  t.eq(r.git("rev-parse", "HEAD"), head)
  t.eq(r.git("status", "--porcelain"), "")
  t.eq(r.read("a.txt"), pick and "main\n" or "later\n")
  t.eq(r.read("b.txt"), contents("start", old))
  t.eq(r.read("first") ~= nil, not pick)
  t.eq(r.read("last") ~= nil, not pick)

  -- Skip keeps the earlier step and runs the later one. The middle
  -- step also made a clean change to b.txt which must be undone.
  apply()
  r.run "git.sequencer_skip"
  r.idle()
  t.eq(r.read(".git/sequencer/todo"), nil)
  t.eq(r.git("rev-parse", "HEAD"), head)
  t.eq(r.git("diff", "--name-only"), "")
  t.eq(r.git("diff", "--cached", "--name-only"), "first\nlast")
  t.eq(r.read("first") ~= nil, pick)
  t.eq(r.read("last") ~= nil, pick)
  t.eq(r.read("a.txt"), pick and "main\n" or "later\n")
  t.eq(r.read("b.txt"), contents("start", old))
  r.git("restore", "--source", "HEAD", "--staged", "--worktree", ".")

  r.write("b.txt", contents("mine", old))
  r.git("add", "b.txt")
  apply()
  local merged = contents("mine", new)
  local stages, conflict = r.git("ls-files", "--stage"), r.read("a.txt")
  for _, action in ipairs { "skip", "abort" } do
    r.run("git.sequencer_" .. action)
    r.echoes 'would discard changes in "b.txt"'
    r.idle()
    t.eq(r.git("ls-files", "--stage"), stages)
    t.eq(r.git("show", ":b.txt") .. "\n", merged)
    t.eq(r.read("b.txt"), merged)
    t.eq(r.read("a.txt"), conflict)
    t.ok(r.read(".git/sequencer/todo"))
  end
  r.write("a.txt", "resolved\n")
  r.git("add", "a.txt")
  r.run "git.sequencer_continue"
  r.idle()
  t.eq(r.git("rev-parse", "HEAD"), head)
  t.eq(r.git("show", ":b.txt") .. "\n", merged)
  t.eq(r.read("b.txt"), merged)
  t.eq(r.read(".git/sequencer/todo"), nil)
  r.git("restore", "--source", "HEAD", "--staged", "--worktree", ".")
end

-- Taking our side at the first stop leaves only automatic changes staged.
r.git("switch", "-q", "-C", "work", main)
local start = r.commit("Clash again", { last = "local\n" })
r.run "git.cherry_apply"
r.answer("Apply changes", first .. "^.." .. last)
r.idle()
t.eq(r.git("diff", "--name-only", "--diff-filter=U"), "a.txt")
r.git("restore", "--source", "HEAD", "--staged", "--worktree", "a.txt")
r.run "git.sequencer_continue"
r.idle()
t.eq(r.git("diff", "--name-only", "--diff-filter=U"), "last")
t.eq(r.git("show", ":first"), "first")
r.run "git.sequencer_abort"
r.idle()
t.eq(r.read(".git/sequencer/todo"), nil)
t.eq(r.git("rev-parse", "HEAD"), start)
t.eq(r.git("status", "--porcelain"), "")
t.eq(r.read("b.txt"), contents("start", "old"))
t.eq(r.read("last"), "local\n")

-- A previous pick can already have merged into the file that conflicts.
-- Neither HEAD nor the picked commit holds the version we need to restore.
r.git("switch", "-q", "-c", "overlap", main)
local top = r.commit("Top", { ["b.txt"] = contents("picked", "old") })
r.commit("Bottom", { ["b.txt"] = contents("picked", "topic") })
local tip = r.commit("Extra", { extra = "later\n" })
r.git("switch", "-q", "-C", "work", main)
local base = r.commit("Bottom on main", { ["b.txt"] = contents("start", "mine") })
r.run "git.cherry_apply"
r.answer("Apply changes", top .. "^.." .. tip)
r.idle()
t.eq(r.git("show", ":2:b.txt") .. "\n", contents("picked", "mine"))
r.write("a.txt", "unrelated\n")
r.run "git.sequencer_skip"
r.idle()
t.eq(r.read(".git/sequencer/todo"), nil)
t.eq(r.git("rev-parse", "HEAD"), base)
t.eq(r.git("show", ":b.txt") .. "\n", contents("picked", "mine"))
t.eq(r.read("b.txt"), contents("picked", "mine"))
t.eq(r.git("show", ":extra"), "later")
t.eq(r.read("a.txt"), "unrelated\n")
