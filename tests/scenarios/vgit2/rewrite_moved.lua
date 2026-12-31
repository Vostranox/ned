-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A rewrite checks the same branch and tip all the way to the write, including the commit before autosquash.
-- ext: git, proc

local t = ned.test
local g = assert(loadfile(t.root() .. "/tests/data/git/prompt-at-point.lua"))("linear")
local repo = t.git.open(g.dir)
local head = g.git("rev-parse", "HEAD")
g.git("branch", "other")
t.file(g.dir .. "/staged", "staged\n")
g.git("add", "staged")
local index = g.git("write-tree")

local function shows(text)
  g.wait(function()
    return (t.screen() .. (t.buffer("Minibuf-1") or "")):find(text, 1, true)
  end, text)
end
local function ask(command, prompt)
  -- Each case starts after an external update-ref or switch. Refresh the displayed HEAD first.
  t.git.refresh(repo)
  t.ok(t.git.wait(20000))
  g.command("git.log_current")
  g.point("log: linear", "Update readme")
  g.command(command)
  shows(prompt)
  t.keys "RET"
  shows("rewriting 1 commit after it?")
end
local function stopped(why)
  g.wait(function() return tostring(t.echo()):find(why, 1, true) end, why)
  t.ok(t.git.wait(20000))
  t.eq(g.git("write-tree"), index, "nothing consumed the staged change")
  t.eq(g.git("rev-parse", "main"), head)
end

g.command("git.log_current")
g.point("log: linear", "Update readme")
g.command("git.commit_fixup")
shows("Target commit")
t.git.lock(g.dir)
t.keys "RET"
t.ok(t.git.busy(10000), "the commit waits for the index")
g.git("update-ref", "refs/heads/main", "HEAD^")
t.git.unlock(g.dir)
g.wait(function() return tostring(t.echo()):find("main changed meanwhile", 1, true) end, "the tip moved during the wait")
t.ok(t.git.wait(20000))
t.eq(g.git("write-tree"), index)
t.eq(g.git("rev-parse", "HEAD"), g.git("rev-parse", "other^"))
g.git("update-ref", "refs/heads/main", head)

ask("git.commit_instant_fixup", "Target commit")
g.git("switch", "-q", "other")
t.keys "y"
stopped("main is no longer checked out")
t.eq(g.git("rev-parse", "other"), head)
g.git("switch", "-q", "main")

ask("git.rebase_remove_commit", "Remove commit")
-- Move only the tip, leaving the branch, index and worktree alone.
g.git("update-ref", "refs/heads/main", "HEAD^")
t.keys "y"
g.wait(function() return tostring(t.echo()):find("main changed meanwhile", 1, true) end, "the tip moved")
t.ok(t.git.wait(20000))
t.eq(g.git("rev-parse", "main"), g.git("rev-parse", "other^"))
t.eq(g.git("write-tree"), index)
g.git("update-ref", "refs/heads/main", head)

t.proc.script(t.file(g.dir .. "/.git/hooks/post-commit", "#!/bin/sh\nunset GIT_INDEX_FILE\ngit switch -q other\n"))
ask("git.commit_instant_fixup", "Target commit")
t.keys "y"
g.wait(function() return tostring(t.echo()):find("main is no longer checked out", 1, true) end, "the hook switched")
t.ok(t.git.wait(20000))
t.eq(g.git("branch", "--show-current"), "other")
t.eq(g.git("rev-parse", "other"), head)
t.eq(g.git("log", "-1", "--format=%s", "main"), "fixup! Update readme [docs]")
