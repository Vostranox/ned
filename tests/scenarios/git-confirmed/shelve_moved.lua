-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Shelving and restoring a branch protect concurrent updates to its tip, reflog and configuration.
-- ext: git, proc

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
t.lua(("ned.opt.project.trusted_dirs = { %q }"):format(r.dir))
for _, name in ipairs { "topic", "other", "busy" } do r.git("branch", "-q", name) end
r.open()

local function shelved() return r.git("for-each-ref", "--format=%(refname)", "refs/shelved") end
local function after_create(seen, body)
  r.write(".git/armed", "")
  r.hook("reference-transaction", ([[
test "$1" = committed && grep -q ' %s$' && test -f .git/armed || exit 0
rm .git/armed
unset GIT_INDEX_FILE
%s
]]):format(seen, body))
end

local function commit_after(seen, ref)
  local new = r.git("commit-tree", "-p", ref, "-m", "Made meanwhile", ref .. "^{tree}")
  after_create(seen, ("git update-ref '%s' %s"):format(ref, new))
end

r.git("worktree", "add", "-q", "../linked", "busy")
r.run "git.branch_shelve"
r.answer("Shelve branch", "busy")
r.echoes "busy is checked out in"
r.idle()
t.eq(shelved(), "", "nothing was shelved")

local function reflog(ref) return r.git("reflog", "show", "--format=%gs", ref) end
r.git("config", "branch.topic.pushRemote", "origin")
r.git("config", "branch.topic.description", "For review\nDo not publish")
r.git("branch", "--set-upstream-to=main", "topic")
r.git("update-ref", "-m", "worked on it", "refs/heads/topic", r.commit("Work", { ["w.txt"] = "work\n" }))
local log = reflog "refs/heads/topic"
commit_after("refs/shelved/.*-topic", "refs/heads/topic")
r.run "git.branch_shelve"
r.answer("Shelve branch", "topic")
r.echoes "topic changed meanwhile: nothing was shelved"
r.idle()
t.eq(shelved(), "", "no shelved ref is left")
r.unhook "reference-transaction"
t.eq(r.git("log", "-1", "--format=%s", "refs/heads/topic"), "Made meanwhile", "the branch keeps the new commit")
t.ok(reflog("refs/heads/topic"):find(log, 1, true), "its reflog: " .. reflog "refs/heads/topic")
t.eq(r.git("config", "branch.topic.pushRemote"), "origin", "and its configuration")

r.run "git.branch_shelve"
r.answer("Shelve branch", "topic")
r.eventually(function() return not r.has "refs/heads/topic" end, "it can be shelved right away")
r.idle()
t.ok(reflog(shelved()):find(log, 1, true), "with its reflog")
t.eq(t.git.git(r.dir, "config", "branch.topic.pushRemote").code, 1, "its configuration is gone")
r.run "git.branch_unshelve"
r.answer("Unshelve branch", (shelved():gsub("^refs/shelved/", "")))
r.eventually(function() return shelved() == "" end, "the configured branch is restored")
r.idle()
t.eq(r.git("config", "branch.topic.pushRemote"), "origin")
t.eq(r.git("config", "branch.topic.description"), "For review\nDo not publish")
t.eq(r.git("rev-parse", "--abbrev-ref", "topic@{upstream}"), "main")

r.write(".git/armed", "")
r.hook("reference-transaction", [[
test "$1" = prepared && grep -q ' refs/heads/topic$' && test -f .git/armed || exit 0
rm .git/armed
exit 1
]])
r.run "git.branch_shelve"
r.answer("Shelve branch", "topic")
r.eventually(function() return not r.read(".git/armed") and shelved() == "" end, "the failed move rolls back")
r.idle()
r.unhook "reference-transaction"
t.ok(r.has "refs/heads/topic")
t.eq(r.git("config", "branch.topic.pushRemote"), "origin", "the settings stayed with the branch")

r.run "git.branch_shelve"
r.answer("Shelve branch", "other")
r.eventually(function() return not r.has "refs/heads/other" end, "the branch is shelved")
r.idle()
local ref = shelved()
commit_after("refs/heads/other", ref)
r.run "git.branch_unshelve"
r.answer("Unshelve branch", (ref:gsub("^refs/shelved/", "")))
r.echoes(ref .. " changed meanwhile: nothing was unshelved")
r.idle()
r.unhook "reference-transaction"
t.eq(shelved(), ref, "the shelved one stays")
t.eq(r.git("log", "-1", "--format=%s", ref), "Made meanwhile", "with the new commit")
t.ok(not r.has "refs/heads/other", "and no branch is left")
r.run "git.branch_unshelve"
r.answer("Unshelve branch", (ref:gsub("^refs/shelved/", "")))
r.eventually(function() return shelved() == "" end, "it can be brought back right away")
r.idle()
t.eq(r.git("log", "-1", "--format=%s", "refs/heads/other"), "Made meanwhile")

local date = r.git("log", "-1", "--format=%cs", "other")
local name = date .. "-other"
local dest = "refs/shelved/" .. name
local tip = r.git("rev-parse", "other")
-- Git appends to a surviving reflog even when creating a new ref.
local log_path = ".git/logs/" .. dest
r.write(log_path, "another log\n")
r.run "git.branch_shelve"
r.answer("Shelve branch", "other")
r.echoes "nothing was shelved"
r.idle()
t.eq(r.read(log_path), "another log\n")
t.eq(r.git("rev-parse", "other"), tip)
t.ok(not r.has(dest))
assert(os.remove(r.dir .. "/" .. log_path))

after_create(dest, "git update-ref -d " .. dest)
r.run "git.branch_shelve"
r.answer("Shelve branch", "other")
r.echoes "nothing was shelved"
r.idle()
r.unhook "reference-transaction"
t.eq(r.git("rev-parse", "other"), tip)
t.ok(not r.has(dest))

r.run "git.branch_shelve"
r.answer("Shelve branch", "other")
r.eventually(function() return not r.has "refs/heads/other" end, "shelved again")
r.idle()
local function unshelve(body, reason)
  after_create("refs/heads/other", body)
  r.run "git.branch_unshelve"
  r.answer("Unshelve branch", name)
  r.echoes(reason)
  r.idle()
  r.unhook "reference-transaction"
  t.ok(r.has(dest), "the source remains")
end
unshelve("git update-ref -d refs/heads/other", "nothing was unshelved")
t.eq(r.git("rev-parse", dest), tip)

unshelve(([[
git update-ref --create-reflog -m 'another client' refs/heads/other main
git update-ref refs/heads/other %s
]]):format(tip), "refs/heads/other stays")
t.ok(reflog("refs/heads/other"):find("another client", 1, true), "the new reflog survives")
r.git("branch", "-q", "-D", "other")

-- Rolling back the only copy of the old tip would lose it too.
unshelve("git update-ref " .. dest .. " main", "refs/heads/other stays")
t.eq(r.git("rev-parse", "other"), tip, "the replacement history lacks this commit")
r.git("update-ref", dest, tip)
r.git("branch", "-q", "-D", "other")

unshelve(([[
git worktree add -q ../adopted other
new=$(git commit-tree -p other -m 'Also made meanwhile' 'other^{tree}') && git update-ref %s "$new"
]]):format(dest), "other is checked out in")
t.eq(r.git_in(r.top .. "/adopted", "rev-parse", "HEAD"), tip)
t.eq(r.git("rev-parse", dest .. "^"), tip)
