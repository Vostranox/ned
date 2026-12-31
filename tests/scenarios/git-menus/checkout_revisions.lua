-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- ext: git, proc
-- Checkout must distinguish a missing revision from an ambiguous path or a failed lookup.

local t = ned.test
local h = dofile(t.root() .. "/tests/scenarios/git-menus/support/driver.lua")
local dir, git, press = h.dir, h.git, h.press
git("stash", "push", "-q", "-u")
h.status()

local function checkout_input(rev)
  press "b"
  press "b"
  t.type(rev)
  press "M-RET"
end

local main = git("rev-parse", "HEAD")
t.file(dir .. "/docs/guide", "local notes\n")
git("update-ref", "refs/remotes/origin/docs", "origin/main")
checkout_input("docs")
t.eq(t.git.git(dir, "show-ref", "--verify", "--quiet", "refs/heads/docs").code, 1, "no tracking branch")
t.eq(git("symbolic-ref", "HEAD"), "refs/heads/main")
t.eq(git("rev-parse", "HEAD"), main)
t.expect_messages("docs.*path")

git("branch", "--set-upstream-to=main", "feature/x")
checkout_input("feature/x")
checkout_input("feature/x@{upstream}")
t.eq(git("symbolic-ref", "HEAD"), "refs/heads/main", "a local upstream checks out attached")
checkout_input("main@{upstream}")
t.eq(git("branch", "--show-current"), "", "a remote upstream checks out detached")
t.eq(git("rev-parse", "HEAD"), git("rev-parse", "origin/main"))
checkout_input("main")
checkout_input("HEAD")
t.eq(git("symbolic-ref", "HEAD"), "refs/heads/main", "revisiting HEAD keeps the branch attached")
t.eq(git("rev-parse", "HEAD"), main)
for _, rev in ipairs { "stash@{0}", "HEAD@{1}" } do
  local commit = git("rev-parse", rev)
  checkout_input(rev)
  t.eq(git("branch", "--show-current"), "", rev .. " checks out detached")
  t.eq(git("rev-parse", "HEAD"), commit)
end
checkout_input("main...feature/x")
local base = git("merge-base", "main", "feature/x")
t.eq(git("branch", "--show-current"), "", "a merge base checks out detached")
t.eq(git("rev-parse", "HEAD"), base)
checkout_input("HEAD")
t.eq(git("branch", "--show-current"), "", "revisiting detached HEAD keeps it detached")
t.eq(git("rev-parse", "HEAD"), base)

local program = t.proc.script(t.file("git-probe", [[
case " $* " in
  *" rev-parse --verify "*" --end-of-options lookup-failed ")
    echo 'cannot read fixture references' >&2
    exit 1 ;;
esac
]]), "before_git")
t.lua(("ned.opt.git.program = %q"):format(program))
git("update-ref", "refs/remotes/origin/lookup-failed", main)
h.settle()
checkout_input("lookup-failed")
t.expect_messages("cannot read fixture references")
t.eq(t.git.git(dir, "show-ref", "--verify", "--quiet", "refs/heads/lookup-failed").code, 1)
t.eq(git("rev-parse", "HEAD"), base)

press "$"
local log = t.buffer("process: demo") or ""
for _, line in ipairs {
  "checkout feature/x@{upstream} --",
  "switch feature/x",
  "checkout HEAD --",
  "switch --detach stash@{0}",
  "switch --detach HEAD@{1}",
  "switch --detach main...feature/x",
} do
  t.ok(log:find(line, 1, true), "$ lists git " .. line .. ":\n" .. log)
end
t.ok(not log:find("checkout -b", 1, true), "branches are created with switch -c")
