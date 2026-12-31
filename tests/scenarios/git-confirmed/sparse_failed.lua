-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A failed sparse checkout removes its worktree and branch only if no one has added work.
-- ext: git, proc

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
t.lua(("ned.opt.project.trusted_dirs = { %q }"):format(r.top))
r.write("src/lib.txt", "lib\n")
r.commit("Source", { [".gitignore"] = "*.log\n" })
r.open()

local function add(name, body)
  r.hook("post-checkout", body)
  r.run "git.worktree_add_sparse"
  r.answer("Sparse worktree of branch or revision", name)
  r.answer("Create worktree", "")
  r.answer("Check out directories", "src")
end
local function made(name)
  local path = r.top .. "/repo-" .. name
  return path, r.git("worktree", "list", "--porcelain"):find("repo-" .. name, 1, true) ~= nil
end

add("clean", "echo refused >&2; exit 1\n")
r.echoes "refused"
r.idle()
local path, listed = made "clean"
t.ok(not listed and not r.read("a.txt", path), "the half-made worktree is gone")
t.ok(not r.has "refs/heads/clean", "with its branch")

-- Keep the size unchanged so Git checks the content through the clean filter.
r.write(".git/info/attributes", "a.txt filter=fold\n")
r.git("config", "filter.fold.clean", "sed 's/A/a/g'")
add("filtered", "printf 'A\\n' >a.txt; echo refused >&2; exit 1\n")
r.echoes "a.txt is not from Git: nothing was removed"
r.idle()
path, listed = made "filtered"
t.ok(listed, "the worktree with a filtered edit is kept")
t.eq(r.read("a.txt", path), "A\n")
t.eq(r.git_in(path, "status", "--porcelain"), "", "the clean filter hid the edit")
r.git("config", "filter.fold.smudge", "sed 's/a/A/g'")
add("converted", "echo refused >&2; exit 1\n")
r.echoes "refused"
r.idle()
path, listed = made "converted"
t.ok(not listed and not r.read("a.txt", path), "Git's own conversion does not block clean-up")
r.write(".git/info/attributes", "")

for name, file in pairs { theirs = "theirs.txt", quiet = "theirs.log", edited = "a.txt" } do
  add(name, ("printf 'theirs\\n' >%s; echo refused >&2; exit 1\n"):format(file))
  r.echoes "The worktree is at"
  r.idle()
  path, listed = made(name)
  t.ok(tostring(t.echo()):find("repo-" .. name, 1, true), tostring(t.echo()))
  t.ok(tostring(t.echo()):find("refused", 1, true), tostring(t.echo()))
  t.ok(tostring(t.echo()):find(file .. " is not from Git: nothing was removed", 1, true), tostring(t.echo()))
  t.ok(listed, "the worktree is kept")
  t.eq(r.read(file, path), "theirs\n", "with the file someone made there")
  t.ok(r.has("refs/heads/" .. name), "and its branch")
end

add("commits", [[
if test ! -f .git/committed; then git commit -q --allow-empty -m 'Theirs'; fi
echo refused >&2; exit 1
]])
r.echoes "refused"
r.idle()
t.eq(r.git("log", "-1", "--format=%s", "commits"), "Theirs", "the branch keeps the commit")

for name, body in pairs {
  added = "printf 'theirs\\n' >added.txt; git add --sparse added.txt; rm added.txt\n",
  staged = "printf 'theirs\\n' >a.txt; git add a.txt; printf 'a\\n' >a.txt\n",
} do
  add(name, body .. "echo refused >&2; exit 1\n")
  r.echoes((name == "added" and "added.txt" or "a.txt") .. " is staged: nothing was removed")
  r.idle()
  path, listed = made(name)
  t.ok(listed, "the worktree is kept")
  t.eq(r.git_in(path, "show", ":" .. (name == "added" and "added.txt" or "a.txt")), "theirs", "with what was staged")
end
