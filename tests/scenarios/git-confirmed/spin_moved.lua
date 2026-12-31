-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A checkout or commit during the name prompt stops a spin-off or spin-out.
-- ext: git, proc

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.git("clone", "-q", "--bare", ".", "../origin.git")
r.git("remote", "add", "origin", "../origin.git")
r.git("fetch", "-q", "origin")
r.git("branch", "-q", "--set-upstream-to=origin/main", "main")
r.git("branch", "-q", "side")
local tip = r.commit("Unpushed", { ["a.txt"] = "changed\n" })
r.open()

r.run "git.branch_spinout"
r.answer("Spin out branch", "--show-current")
r.echoes "--show-current"
r.idle()
t.eq(r.git("rev-parse", "main"), tip, "an option cannot stand for the new branch")
t.ok(not r.has "refs/heads/--show-current")

for command, prompt in pairs { ["git.branch_spinoff"] = "Spin off branch", ["git.branch_spinout"] = "Spin out branch" } do
  r.run(command)
  r.shows(prompt)
  r.git("switch", "-q", "side")
  t.type "spun"
  t.keys "RET"
  r.echoes "main is no longer checked out"
  r.idle()
  t.ok(not r.has("refs/heads/spun"), "no branch was made")
  t.eq(r.git("rev-parse", "main"), tip)
  t.eq(r.git("branch", "--show-current"), "side")
  r.git("switch", "-q", "main")

  r.run(command)
  r.shows(prompt)
  local newer = r.commit("Made meanwhile", { ["b.txt"] = command .. "\n" })
  t.type "spun"
  t.keys "RET"
  r.echoes "main changed meanwhile"
  r.idle()
  t.ok(not r.has("refs/heads/spun"), "no branch was made")
  t.eq(r.git("rev-parse", "main"), newer)
  tip = newer

  r.hook("reference-transaction", [[
test "$1" = committed && grep -q ' refs/heads/spun$' || exit 0
test -f .git/redirect || exit 0
rm .git/redirect
git update-ref refs/heads/spun refs/heads/side
]])
  r.write(".git/redirect", "")
  r.run(command)
  r.answer(prompt, "spun")
  r.echoes "spun changed meanwhile"
  r.idle()
  r.unhook "reference-transaction"
  t.eq(r.git("rev-parse", "main"), tip, "the original still holds the commits")
  t.eq(r.git("rev-parse", "spun"), r.git("rev-parse", "side"))
  r.git("switch", "-q", "main")
  r.git("branch", "-q", "-D", "spun")
end

r.hook("reference-transaction", [[
test "$1" = committed && grep -q ' refs/heads/spun$' || exit 0
unset GIT_INDEX_FILE
blob=$(printf 'only staged\n' | git hash-object -w --stdin) && git update-index --cacheinfo "100644,$blob,README"
]])
r.run "git.branch_spinout"
r.answer("Spin out branch", "spun")
r.echoes "main was not moved"
r.idle()
r.unhook "reference-transaction"
t.eq(r.git("rev-parse", "main"), tip)
t.eq(r.git("show", ":README"), "only staged")
t.eq(r.read "README", "readme\n")
r.git("restore", "--staged", "README")
r.git("branch", "-q", "-D", "spun")

r.hook("post-checkout", "test -d ../linked || git worktree add -q ../linked main\n")
r.run "git.branch_spinoff"
r.answer("Spin off branch", "spun")
r.echoes "main is checked out in"
r.idle()
t.ok(tostring(t.echo()):find("main was not moved", 1, true), tostring(t.echo()))
t.eq(r.git("rev-parse", "main"), tip, "main keeps its commit")
t.eq(r.git("rev-parse", "spun"), tip, "and the new branch has it too")
t.eq(r.git_in(r.top .. "/linked", "status", "--porcelain"), "", "the other worktree is as it was")
r.unhook "post-checkout"
