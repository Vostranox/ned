-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- ext: git
-- Branch replacement needs confirmation. A spin-off moves unpushed commits to the new branch.

local t = ned.test
local h = dofile(t.root() .. "/tests/scenarios/git-menus/support/driver.lua")
local dir, git, press, answer, eventually = h.dir, h.git, h.press, h.answer, h.eventually

local function branch()
  return git("rev-parse", "--abbrev-ref", "HEAD")
end

h.status()

press "b"
press "c"
t.ok(t.screen():find("Create and checkout branch starting at (default main)", 1, true), t.screen())
answer ""
t.ok(t.screen():find("Name for new branch", 1, true), t.screen())
answer "topic"
eventually(function()
  return branch() == "topic"
end, "b c checked the new branch out")
t.eq(git("rev-parse", "topic"), git("rev-parse", "main"), "from main")

press "b"
press "b"
answer "main"
t.eq(branch(), "main", "b b checked main out")

git("branch", "-f", "feature/x", "main^")
press "b"
press "l"
answer "origin/feature/x"
t.eq(branch(), "main", "the unrelated local branch was not selected")
t.eq(git("rev-parse", "feature/x"), git("rev-parse", "main^"))
git("branch", "-D", "feature/x")
git("config", "branch.autoSetupMerge", "false")
press "b"
press "l"
answer "origin/feature/x"
t.eq(branch(), "feature/x", "b l on a remote branch checks out the local branch of its name")
t.eq(git("rev-parse", "--symbolic-full-name", "@{upstream}"), "refs/remotes/origin/feature/x")
press "b"
press "b"
answer "main"

press "b"
press "n"
answer "feature/x"
answer "other"
t.eq(git("rev-parse", "other"), git("rev-parse", "feature/x"), "b n created other from feature/x")
t.eq(branch(), "main", "b n stays on main")

press "b"
press "m"
answer "other"
answer "renamed"
t.eq(t.git.git(dir, "rev-parse", "--verify", "--quiet", "other").code, 1, "other is gone")
t.eq(git("rev-parse", "renamed"), git("rev-parse", "feature/x"), "b m renamed it")

press "b"
press "x"
answer "topic"
t.ok(t.screen():find("Reset topic to", 1, true), t.screen())
answer "feature/x"
t.eq(git("rev-parse", "topic"), git("rev-parse", "feature/x"), "b x moved topic")
t.eq(branch(), "main")

press "b"
press "k"
answer "renamed"
t.ok(t.screen():find("Delete unmerged branch renamed? (y or n)", 1, true), t.screen())
press "y"
t.eq(t.git.git(dir, "rev-parse", "--verify", "--quiet", "renamed").code, 1, "b k deleted renamed")

git("branch", "merged", "main")
press "b"
press "n"
answer "merged"
answer "-d"
t.eq(git("rev-parse", "merged"), git("rev-parse", "main"), "the new name cannot delete the start branch")
git("branch", "existing", "feature/x")
press "b"
press "m"
answer "merged"
answer "existing"
t.ok(t.screen():find("Branch existing exists; replace it?", 1, true), t.screen())
press "y"
t.eq(git("rev-parse", "existing"), git("rev-parse", "main"), "the replacement was confirmed")
press "b"
press "k"
answer "existing"
t.eq(t.git.git(dir, "show-ref", "--verify", "--quiet", "refs/heads/existing").code, 1, "merged branch deleted")

press "$"
local operations = t.buffer("process: demo") or ""
for _, command in ipairs {
  "branch --move -- other renamed",
  "branch --delete --force -- renamed",
  "branch --move --force -- merged existing",
  "branch --delete -- existing",
} do
  t.ok(operations:find(command, 1, true), operations)
end
press "q"

local head = git("rev-parse", "main")
local base = git("merge-base", "main", "origin/main")
git("tag", "main", "feature/x")
press "b"
press "s"
answer "spun"
eventually(function()
  return branch() == "spun" and git("rev-parse", "refs/heads/main") == base
end, "b s checked the spin-off out and reset main")
t.eq(git("rev-parse", "spun"), head, "with the unpushed commit")
t.eq(git("rev-parse", "refs/heads/main"), base, "main is back where its upstream is")
t.eq(git("rev-parse", "--symbolic-full-name", "spun@{upstream}"), "refs/heads/main")
