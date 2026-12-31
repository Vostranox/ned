-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A merge conflict can be resolved from the file and completed from the merge menu.
-- ext: git, pointer, api

local t = ned.test
t.scheme "ned-adv360"
t.resize(200, 40)
local dir = t.git.fixture("demo", "clean")
local function git(...)
  local out = t.git.git(dir, ...)
  t.eq(out.code, 0, table.concat({ ... }, " ") .. ": " .. out.stderr)
  return out.stdout
end

t.git.fixture_step(dir, "checkout", "-q", "-b", "topic")
local lines = {}
for n = 1, 40 do
  lines[n] = "line " .. n
end
lines[2] = "line 2 on topic"
t.file(dir .. "/a.txt", table.concat(lines, "\n") .. "\n")
t.git.fixture_step(dir, "commit", "-q", "-a", "-m", "Change line 2 on topic")
t.git.fixture_step(dir, "checkout", "-q", "main")
lines[2] = "line 2 on main"
t.file(dir .. "/a.txt", table.concat(lines, "\n") .. "\n")
t.git.fixture_step(dir, "commit", "-q", "-a", "-m", "Change line 2 on main")
t.eq(t.git.git(dir, "merge", "topic").code, 1, "the merge stops on a conflict")
t.eq(git("status", "--porcelain"), "UU a.txt\n", "only a.txt is unmerged")

local function prompts(prompt)
  for _ = 1, 100 do
    t.git.wait(100)
    t.settle()
    if t.screen():find(prompt, 1, true) then
      return true
    end
  end
  return false
end
local stages = git("ls-files", "-u")
local function decline(keys)
  t.keys(keys)
  t.ok(prompts("a.txt still has conflict markers"), t.screen())
  t.keys "n"
  t.ok(t.git.wait(20000))
  t.eq(git("ls-files", "-u"), stages, "declining keeps all three sides of the conflict")
end

t.open(dir .. "/b.py")
t.keys "M-x git.status_dwim RET"
t.ok(t.git.wait(20000), "the status is ready")
t.keys "M-2"
t.ok(t.git.wait(20000))
decline "S"
local at = assert(t.buffer("demo"):find("unmerged   a.txt", 1, true))
t.lua(("ned.view.current():set_selections({%d})"):format(at - 1))
decline "s"
decline "c - a c"
t.keys "m"
t.ok(t.git.wait(20000), "the merge menu has read the sequence state")
t.ok(t.screen():find("Commit merge", 1, true), "while merging, the merge menu commits or aborts:\n" .. t.screen())
t.ok(not t.screen():find("Absorb", 1, true) and not t.screen():find("Preview incoming changes", 1, true),
  "and shows nothing else:\n" .. t.screen())
t.keys "m"
t.settle()
t.ok(t.screen():find("Commit merge", 1, true), "unmerged paths keep Commit merge inactive")
t.keys "C-g"

t.keys "E"
t.ok(t.git.wait(20000), "the compare menu has read the mergetool settings")
t.ok(t.screen():find("Show unstaged", 1, true), "the compare menu shows:\n" .. t.screen())
t.ok(not t.screen():find("Resolve rest", 1, true), "with no three-way view:\n" .. t.screen())
t.keys "C-g"
local status = t.lua "return ned.buffer.current().name"

t.open(dir .. "/a.txt")
t.settle()
decline "M-x git.file_stage RET"
t.lua [[
  local b = ned.buffer.current()
  local at = b:text(0, b:len()):find("line 2 on main", 1, true)
  ned.view.current():set_selections({ at - 1 })
]]
t.keys "M-x"
t.type "conflict.keep_ours"
t.keys "RET"
t.settle()
local file = t.buffer("a.txt")
t.ok(file:find("\nline 2 on main\nline 3\n", 1, true) and not file:find("<<<<<<<", 1, true),
  "the upper version:\n" .. file)
t.ok(prompts("No conflicts left in a.txt: save and stage it?"), "the last conflict gone, staging is offered")
t.keys "y"
-- The conflict command runs git add outside the status buffer's repository actor.
t.ok(t.api.wait_screen("Staged a.txt", 20000), t.screen())
t.expect_messages("^Staged a%.txt$")
t.eq(git("status", "--porcelain"), "", "keeping ours leaves no changes or conflicts")
t.eq(git("show", ":a.txt"), file, "the index holds the resolution")
local f = assert(io.open(dir .. "/a.txt", "rb"))
local saved = f:read("a")
f:close()
t.eq(saved, file, "the file is saved exactly as resolved")
t.lua(("ned.window.current():set_buffer(ned.buffer.get(%q))"):format(status))
t.settle()
t.lua [[ ned.window.current():set_buffer(ned.buffer.get("demo")) ]]
t.keys "y"
t.ok(t.screen():find("Show refs", 1, true), "the show-refs menu shows")
t.keys "y"
for _ = 1, 50 do
  t.git.wait(200)
  t.settle()
  local refs = t.buffer("refs: demo")
  if refs and refs:find("Tags", 1, true) then
    break
  end
end
local refs = t.buffer("refs: demo") or ""
t.ok(refs:find("Refs compared with HEAD", 1, true), "the refs buffer:\n" .. refs)
t.ok(refs:find("Branches", 1, true) and refs:find("topic", 1, true), "the local branches")
t.ok(refs:find("Remote origin", 1, true) and refs:find("origin/main", 1, true), "the remote branches")
t.ok(refs:find("v1.0", 1, true), "the tags")

t.keys "y r"
t.ok(prompts("Show commit counts for"), "the refs count prompt")
local counts = t.lua "return ned.picker.session().inline"
t.ok(counts and counts:find("all") and counts:find("branch") and counts:find("nil"), t.screen())
t.type "all"
t.keys "RET"
for _ = 1, 50 do
  t.git.wait(200)
  t.settle()
  refs = t.buffer("refs: demo") or ""
  if refs:match("topic +1 +%x+") then
    break
  end
end
t.ok(refs:match("topic +1 +%x+") and refs:match("main +0 +%x+"), "ref counts against HEAD:\n" .. refs)

t.keys "t"
t.ok(t.screen():find("release", 1, true), "the tag menu shows")
t.keys "t"
t.ok(prompts("Create tag"), "the tag's name is read")
t.type "v2.0"
t.keys "RET"
t.ok(prompts("Place tag on"), "the commit is read")
t.type "topic"
t.keys "RET"
t.ok(t.git.wait(20000), "the tag is written")
t.eq(git("rev-parse", "v2.0^{commit}"), git("rev-parse", "topic"), "`t t` places the tag")

dir = t.git.fixture("merge-view")
local resolved = "Changes\n=======\nboth sides\n"
t.file(dir .. "/a.txt", resolved)
t.open(dir .. "/a.txt")
t.keys "M-x git.file_stage RET"
t.ok(t.git.wait(20000))
t.eq(git("ls-files", "-u"), "", "a heading underline needs no confirmation")
t.eq(git("show", ":a.txt"), resolved)
