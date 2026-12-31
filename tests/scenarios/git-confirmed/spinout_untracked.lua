-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A spin-out must warn before restoring commits over untracked or ignored files.
-- ext: git, proc

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.commit("Notes", { ["notes.txt"] = "committed\n" })
r.git("clone", "-q", "--bare", ".", "../origin.git")
r.git("remote", "add", "origin", "../origin.git")
r.git("fetch", "-q", "origin")
r.git("branch", "-q", "--set-upstream-to=origin/main", "main")
r.git("rm", "-q", "notes.txt")
local tip = r.commit("Drop the notes", { ["a.txt"] = "changed\n" })
r.open()

for _, ignored in ipairs { false, true } do
  r.write("notes.txt", "mine\n")
  r.write(".git/info/exclude", ignored and "notes.txt\n" or "")
  r.run "git.branch_spinout"
  r.answer("Spin out branch", "spun")
  r.echoes "notes.txt"
  r.idle()
  t.eq(r.read("notes.txt"), "mine\n", "the file is still there")
  t.eq(r.git("rev-parse", "main"), tip, "main keeps its commit")
  t.ok(not r.has("refs/heads/spun"), "no branch was made")
end

assert(os.remove(r.dir .. "/notes.txt"))
r.hook("reference-transaction", [[
  test "$1" = committed && grep -q ' refs/heads/spun$' || exit 0
  printf 'later\n' >notes.txt
]])
r.run "git.branch_spinout"
r.answer("Spin out branch", "spun")
r.echoes "notes.txt"
r.idle()
r.unhook "reference-transaction"
t.eq(r.git("rev-parse", "main"), tip)
t.eq(r.git("rev-parse", "spun"), tip)
t.eq(r.read "notes.txt", "later\n", "the ignored file appeared after the first check")
r.git("branch", "-q", "-D", "spun")
assert(os.remove(r.dir .. "/notes.txt"))

r.git("tag", "main", "HEAD^")
r.run "git.branch_spinout"
r.answer("Spin out branch", "spun")
r.eventually(function()
  return r.git("rev-parse", "refs/heads/main") == r.git("rev-parse", "origin/main")
end, "main went back to its upstream")
r.idle()
t.eq(r.git("rev-parse", "spun"), tip, "the new branch has the commit")
t.eq(r.git("rev-parse", "--symbolic-full-name", "spun@{upstream}"), "refs/heads/main")
t.eq(r.read("notes.txt"), "committed\n")
t.eq(r.git("status", "--porcelain"), "")
