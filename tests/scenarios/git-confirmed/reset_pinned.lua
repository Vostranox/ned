-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A reset uses the agreed commit and checks both staged and working copies before discarding changes.
-- ext: git, proc

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
local base = r.git("rev-parse", "HEAD")
r.git("switch", "-q", "-c", "ahead")
local agreed = r.commit("Ahead", { ["plain.txt"] = "ahead\n" })
local moved = r.commit("Further", { ["new.txt"] = "committed\n" })
r.git("switch", "-q", "main")
r.git("tag", "target", agreed)
r.write("new.txt", "mine\n")
r.wrap(([[
move() { if [ -f "$0.$1" ]; then rm "$0.$1"; git tag -f target %s; fi; }
case " $* " in
  *" --diff-filter=D "*) move scan ;;
  *" reset --hard "*) move git ;;
esac
]]):format(moved))
r.open()

local function ask(command)
  r.write("a.txt", "changed\n")
  r.run(command)
  if command == "git.branch_reset" then r.answer("Reset branch", "main") end
  r.answer("eset main to", "target")
  r.shows "discarding uncommitted changes in 1 file"
end
for _, command in ipairs { "git.reset_hard", "git.branch_reset" } do
  ask(command)
  t.file("wrapped-git.scan", "")
  t.keys "y"
  r.echoes "target changed meanwhile: nothing was reset"
  r.idle()
  t.eq(r.git("rev-parse", "main"), base)
  t.eq(r.read "a.txt", "changed\n")
  r.git("tag", "-f", "target", agreed)

  ask(command)
  t.file("wrapped-git.git", "")
  t.keys "y"
  r.eventually(function() return r.git("rev-parse", "main") ~= base end, "the reset runs")
  r.idle()
  t.eq(r.git("rev-parse", "target"), moved, "the name moved first")
  t.eq(r.git("rev-parse", "main"), agreed, command .. " goes to the commit that was named")
  t.eq(r.read "new.txt", "mine\n", "the untracked file is not overwritten")
  r.git("reset", "-q", "--hard", base)
  r.git("tag", "-f", "target", agreed)
end

-- Staging different bytes can leave both the status letters and the worktree unchanged.
local function stage(bytes)
  r.write("staged", bytes, r.top)
  local blob = r.git("hash-object", "-w", "../staged")
  r.git("update-index", "--cacheinfo", "100644," .. blob .. ",a.txt")
end
r.write("a.txt", "on disk\n")
stage "staged\n"
t.eq(r.git("status", "--porcelain", "a.txt"), "MM a.txt")
r.run "git.reset_hard"
r.answer("Hard reset main to", "target")
r.shows "discarding uncommitted changes in 1 file"
stage "staged later\n"
t.eq(r.git("status", "--porcelain", "a.txt"), "MM a.txt")
t.keys "y"
r.echoes "a.txt changed meanwhile: nothing was reset"
r.idle()
t.eq(r.git("show", ":a.txt"), "staged later", "the version staged meanwhile is still staged")
t.eq(r.read "a.txt", "on disk\n")
