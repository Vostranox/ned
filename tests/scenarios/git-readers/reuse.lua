-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

-- A commit can reuse the picked commit's message even after both HEAD and the source branch move.
local t = ned.test
t.scheme "ned-adv360"
t.resize(200, 40)
local path = t.file("reuse/base.txt", "base\n")
local dir = path:match("^(.*)/base%.txt$")
local function git(...)
  local result = t.git.git(dir, ...)
  t.eq(result.code, 0, result.stderr)
  return (result.stdout:gsub("%s+$", ""))
end
local function press(keys)
  t.keys(keys)
  t.git.wait(20000)
  t.settle()
end
local function session(field)
  return t.lua(("local s = ned.picker.session() return s and s.%s"):format(field))
end
local function wait_for(check, why)
  for _ = 1, 150 do
    t.git.wait(200)
    t.settle()
    if check() then return end
  end
  t.ok(false, why .. "\n" .. t.screen())
end
local function args()
  return t.lua [[return table.concat(ned.menu.args(), "|")]]
end

git("init", "-q", "-b", "main")
git("add", ".")
git("commit", "-q", "-m", "fix: main build")
local base = git("rev-parse", "--short", "HEAD")
git("checkout", "-q", "-b", "topic")
t.file("reuse/change.txt", "new\n")
git("add", ".")
git("commit", "-q", "-m", "Picked subject", "-m", "Keep this body too.")
local picked = git("rev-parse", "--short", "HEAD")
git("checkout", "-q", "main")
git("commit", "-q", "--allow-empty", "-m", "Different parent")
t.git.open(dir)
t.open(path)
press "M-x git.status_dwim RET"
press "A"
press "a"
t.type "topic"
press "RET"
wait_for(function() return git("diff", "--cached", "--name-only") == "change.txt" end, "cherry applied")
git("branch", "-f", "topic", "HEAD")
press "g"
t.lua [[ ned.view.current():set_selections({ 0 }) ]]
press "c"
t.keys "- C"
t.eq(session("picker"), "git-recent-revisions")
t.eq(session("input"), "")
press "RET"
t.eq(args(), "--reuse-message=" .. picked)
press "c"
wait_for(function()
  return git("log", "-1", "--format=%B") == "Picked subject\n\nKeep this body too."
end, "the picked commit's whole message was reused")

t.inline_prompts()
press "l"
press "l"
wait_for(function()
  return (t.buffer("log: reuse") or ""):find("fix: main build", 1, true)
end, "log ready")
local log = t.buffer("log: reuse")
local at = assert(log:find(base .. " ", 1, true))
t.lua(("ned.view.current():set_selections({ %d })"):format(at - 1))
press "c"
press "- c"
wait_for(function() return session("current") == base .. " fix: main build" end, "point first")
t.ok(session("inline"):find(picked .. " Picked subject", 1, true), "the pick follows point")
t.type "main"
press "RET"
t.eq(args(), "--reedit-message=main", "an exact ref beats a match in the older subject")
press "- c"
press "- c"
t.type "fix:"
press "RET"
t.eq(args(), "--reedit-message=" .. base, "match the subject, return only the revision")
press "C-g"

press "y"
press "- c"
t.eq(session("picker"), "git-recent-revisions")
t.type "HEAD~1"
press "RET"
t.eq(args(), "--contains=HEAD~1", "expressions outside the list are kept")
press "C-g"
press "q"
t.lua [[ ned.view.current():set_selections({ 0 }) ]]
press "c"
press "- C"
local parent = git("rev-parse", "--short", "HEAD~1")
wait_for(function() return session("current") == parent .. " Different parent" end, "last prompt answer first")
press "TAB"
t.eq(session("input"), parent, "inserting a revision leaves its subject out")
press "C-g"
press "C-g"

git("branch", "feature")
press "M-x git.patch_create RET"
press "C-m d r"
t.type "main..feat"
wait_for(function() return session("current") == "feature Picked subject" end, "complete the right endpoint")
press "RET"
t.eq(args(), "--range-diff=main..feature")
press "C-g"
