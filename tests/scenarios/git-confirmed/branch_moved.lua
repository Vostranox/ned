-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Branch deletion, replacement and reset recheck the tip and linked worktrees after confirmation.
-- ext: git, proc

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
local base = r.git("rev-parse", "HEAD")
local function branch(name, bytes)
  r.git("switch", "-q", "-c", name, base)
  local commit = r.commit("On " .. name, { ["a.txt"] = bytes })
  r.git("switch", "-q", "main")
  return commit
end
local topic = branch("topic", "topic\n")
local newer = branch("newer", "newer\n")
r.git("branch", "-q", "plain", base)
r.open()

local function at(name) return r.git("rev-parse", "refs/heads/" .. name) end

-- Git permits deletion against the upstream, but the warning is about the live checkout.
r.git("switch", "-qc", "integration", "topic")
r.git("branch", "--set-upstream-to=integration", "topic")
r.run "git.branch_delete"
r.shows "Delete branch"
r.git("switch", "-q", "main")
r.answer("Delete branch", "refs/heads/topic")
r.shows "Delete unmerged branch topic?"
r.git("switch", "-q", "newer")
t.keys "y"
r.echoes "main is no longer checked out"
r.idle()
t.eq(at "topic", topic)
r.git("branch", "--unset-upstream", "topic")
r.git("switch", "-q", "main")

r.run "git.branch_delete"
r.answer("Delete branch", "refs/heads/topic")
r.shows "Delete unmerged branch topic?"
r.git("branch", "-q", "-f", "topic", newer)
t.keys "y"
r.echoes "topic changed meanwhile"
r.idle()
t.eq(at "topic", newer, "the new history keeps its branch")
r.git("branch", "-q", "-f", "topic", topic)
r.run "git.branch_delete"
r.answer("Delete branch", "refs/heads/topic")
r.shows "Delete unmerged branch topic?"
t.keys "y"
r.eventually(function() return not r.has "refs/heads/topic" end, "an unchanged branch goes")
r.idle()
r.git("branch", "-q", "topic", topic)

r.git("switch", "-q", "topic")
local function decline_checkout()
  r.run "git.branch_delete"
  r.answer("Delete branch", "refs/heads/topic")
  r.shows "[c]heckout main"
  t.keys "c"
  r.shows "Delete unmerged branch topic?"
  t.keys "n"
  r.idle()
  t.eq(r.git("symbolic-ref", "HEAD"), "refs/heads/topic", "declining did not switch branches")
  t.eq(at "topic", topic)
  t.eq(r.read("a.txt"), "topic\n")
end
decline_checkout()

-- Pushing to the upstream does not merge topic into main.
r.git("init", "-q", "--bare", "../origin.git")
r.git("remote", "add", "origin", "../origin.git")
r.git("push", "-qu", "origin", "topic")
decline_checkout()

r.git("branch", "--set-upstream-to=main", "topic")
r.run "git.branch_delete"
r.answer("Delete branch", "refs/heads/topic")
r.shows "[d]etach HEAD"
t.keys "d"
r.shows "Delete unmerged branch topic?"
t.keys "n"
r.idle()
t.eq(r.git("branch", "--show-current"), "topic", "declining did not detach HEAD")
r.git("branch", "--unset-upstream", "topic")

r.run "git.branch_delete"
r.answer("Delete branch", "refs/heads/topic")
r.shows "Branch topic is checked out."
r.git("switch", "-q", "newer")
t.keys "d"
r.echoes "topic is no longer checked out"
r.idle()
t.eq(r.git("branch", "--show-current"), "newer", "the other branch stays checked out")
t.eq(at "topic", topic)
r.git("switch", "-q", "main")

r.run "git.branch_rename"
r.answer("Rename branch", "plain")
r.answer("Rename branch 'plain' to", "topic")
r.shows "Branch topic exists; replace it?"
r.git("branch", "-q", "-f", "topic", newer)
t.keys "y"
r.echoes "topic changed meanwhile"
r.idle()
t.eq(at "topic", newer)
t.eq(at "plain", base)
r.git("branch", "-q", "-f", "topic", topic)

r.run "git.branch_reset"
r.answer("Reset branch", "topic")
r.shows "Reset topic to"
r.git("branch", "-q", "-f", "topic", newer)
t.type "plain"
t.keys "RET"
r.echoes "topic changed meanwhile"
r.idle()
t.eq(at "topic", newer)
r.git("worktree", "add", "-q", "../linked", "topic")
r.run "git.branch_reset"
r.answer("Reset branch", "topic")
r.answer("Reset topic to", "plain")
r.echoes "topic is checked out in"
r.idle()
t.eq(at "topic", newer)
t.eq(r.git_in(r.top .. "/linked", "status", "--porcelain"), "", "the linked worktree is as it was")
r.git("worktree", "remove", "../linked")
r.run "git.branch_reset"
r.answer("Reset branch", "topic")
r.answer("Reset topic to", "plain")
r.eventually(function() return at "topic" == base end, "a free branch is reset")
t.eq(r.git("log", "-g", "-1", "--format=%gs", "topic"), "reset: moving to plain")
