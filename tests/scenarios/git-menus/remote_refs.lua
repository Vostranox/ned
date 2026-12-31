-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- ext: git
-- Remote operations distinguish branch and tag names from refspecs and options.

local t = ned.test
local h = dofile(t.root() .. "/tests/scenarios/git-menus/support/driver.lua")
local dir, git, press, answer, eventually = h.dir, h.git, h.press, h.answer, h.eventually

git("branch", "topic", "feature/x")
git("switch", "-c", "spun", "main")
git("branch", "--force", "main", git("merge-base", "main", "origin/main"))
git("branch", "--set-upstream-to=main", "spun")
h.status()

local origin = "../origin.git"
local function remote_has(ref)
  return t.git.git(dir, "-C", origin, "show-ref", "--verify", "--quiet", ref).code == 0
end
git("tag", "feature/x", "main")
press "P"
press "T"
answer "feature/x"
answer "origin"
eventually(function()
  return remote_has("refs/tags/feature/x")
end, "pushed the tag beside the branch")

press "b"
press "k"
answer "origin/feature/x"
t.ok(t.screen():find("Delete branch feature/x on origin?", 1, true), t.screen())
press "n"
t.ok(remote_has("refs/heads/feature/x"), "declining kept the remote branch")
press "b"
press "k"
answer "origin/feature/x"
press "y"
eventually(function()
  return not remote_has("refs/heads/feature/x")
end, "the confirmed branch was deleted")
t.ok(remote_has("refs/tags/feature/x"), "the tag survived")

git("-C", origin, "branch", "feature/x", "refs/heads/main")
local tag = git("rev-parse", "refs/tags/feature/x")
git("tag", "--delete", "feature/x")
press "t"
press "p"
answer "origin"
eventually(function()
  return (t.lua "return ned.buffer.current():text()"):find("Delete the 1 local tags", 1, true)
end, "local tag pruning asks first")
press "y"
eventually(function()
  return (t.lua "return ned.buffer.current():text()"):find("Delete the 1 tags on origin", 1, true)
end, "remote tag pruning asks separately")
press "y"
eventually(function()
  return not remote_has("refs/tags/feature/x")
end, "the confirmed tag was pruned")
t.ok(remote_has("refs/heads/feature/x"), "the branch survived tag pruning")
t.eq(t.git.git(dir, "show-ref", "--verify", "--quiet", "refs/tags/v1.0").code, 1)
press "$"
local operations = t.buffer("process: demo") or ""
for _, command in ipairs {
  "push -v --progress origin refs/tags/feature/x",
  "--delete origin refs/heads/feature/x",
  "update-ref --stdin",
  "push -v --progress --force-with-lease=refs/tags/feature/x:" .. tag .. " --delete origin refs/tags/feature/x",
} do
  t.ok(operations:find(command, 1, true), operations)
end

press "q"

-- Both branch names are legal. A leading plus in a refspec would force-push the other branch.
git("switch", "-c", "+topic", "main")
git("config", "branch.+topic.remote", "origin")
git("config", "branch.+topic.merge", "refs/heads/+topic")
local plus = git("rev-parse", "refs/heads/+topic")
t.ok(plus ~= git("rev-parse", "refs/heads/topic"), "the two sources have different commits")
press "g"
press "P"
press "u"
eventually(function()
  return t.git.git(dir, "-C", origin, "rev-parse", "--verify", "refs/heads/+topic").stdout == plus .. "\n"
end, "normal push created the remote branch with the selected commit")

git("-C", origin, "branch", "--force", "+topic", "main")
local advanced = git("-C", origin, "rev-parse", "refs/heads/+topic")
t.ok(advanced ~= plus, "the remote advanced")
press "P"
press "u"
press "$"
operations = t.buffer("process: demo") or ""
t.ok(operations:find("refs/heads/+topic:refs/heads/+topic", 1, true), operations)
t.ok(operations:find("[rejected]", 1, true), operations)
t.eq(git("-C", origin, "rev-parse", "refs/heads/+topic"), advanced, "a normal push cannot rewind the remote")

press "q"
press "P"
press "o"
t.type("+topic^0")
press "M-RET"
t.type("origin/selected-revision")
press "M-RET"
eventually(function()
  return t.git.git(dir, "-C", origin, "rev-parse", "--verify", "refs/heads/selected-revision").stdout == plus .. "\n"
end, "Push Other treats a revision beginning with plus as a revision")

-- The second remote's name would force an update on the default remote if parsed as an option.
git("init", "-q", "--bare", "../second.git")
git("remote", "add", "--", "-f", "../second.git")
git("config", "remote.pushDefault", "origin")
git("-C", origin, "tag", "release", "main")
git("tag", "release", "main")
local published = git("-C", origin, "rev-parse", "refs/tags/release")
local selected = git("rev-parse", "refs/tags/release")
t.ok(published ~= selected, "origin already has a different release")
press "P"
press "t"
answer "-f"
t.eq(git("-C", origin, "rev-parse", "refs/tags/release"), published, "Push All Tags left origin alone")
t.eq(git("-C", "../second.git", "rev-parse", "refs/tags/release"), selected, "the selected remote got the tag")

git("branch", "v1", "topic")
git("tag", "v1", "main")
git("config", "remote.origin.push", "refs/tags/*:refs/tags/releases/*")
press "P"
press "T"
answer "v1"
answer "origin"
eventually(function()
  return remote_has("refs/tags/releases/v1")
end, "the configured tag destination exists")
t.eq(git("-C", origin, "rev-parse", "refs/tags/releases/v1"), git("rev-parse", "refs/tags/v1"))
t.ok(not remote_has("refs/tags/v1"), "the unmapped tag was not published")
t.ok(not remote_has("refs/heads/v1"), "the same-named branch was not published")

git("restore", "--source=HEAD", "--staged", "--worktree", "--", "a.txt", "b.py")
git("-C", origin, "branch", "--force", "topic", plus)
git("fetch", "-q", "origin")
git("config", "branch.+topic.pushRemote", "origin")
press "g"
press "F"
press "p"
eventually(function() return git("rev-parse", "HEAD") == advanced end, "pull from the push remote got +topic")
git("switch", "-q", "-c", "elsewhere", plus)
press "g"
press "F"
press "e"
answer "origin/+topic"
eventually(function() return git("rev-parse", "HEAD") == advanced end, "pull elsewhere got +topic")
