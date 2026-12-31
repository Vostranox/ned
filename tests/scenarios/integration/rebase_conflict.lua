-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- The interactive switch opens the todo list before Git applies topic's commit.
-- Resolve the conflict in a.txt, then continue through ned-edit's commit message.
-- ext: api, git

local t = ned.test
t.lua [[ ned.opt.language.cc_program = "no-grammar-compiler" ]] -- Edit the todo list offline.
t.scheme "ned-adv360"
local server = t.api.start()
t.ok(server.edit, "the ned-edit helper exists (cargo build -p ned)")
local dir = t.git.fixture("demo")
t.git.git(dir, "stash", "push", "-q", "-u")
local lines = {}
for n = 1, 20 do
  lines[n] = "line " .. n
end
local function write(change)
  lines[2] = change
  t.file(dir .. "/a.txt", table.concat(lines, "\n") .. "\n")
end
write "line 2"
t.git.git(dir, "add", "a.txt")
t.git.git(dir, "commit", "-q", "-m", "Add a.txt")
t.git.git(dir, "checkout", "-q", "-b", "topic")
write "line 2 on topic"
t.git.git(dir, "commit", "-q", "-a", "-m", "Change line 2 on topic")
t.git.git(dir, "checkout", "-q", "main")
write "line 2 on main"
t.git.git(dir, "commit", "-q", "-a", "-m", "Change line 2 on main")
t.git.git(dir, "checkout", "-q", "topic")

local function current()
  return t.lua "return ned.buffer.current().name"
end
local function until_true(ready, what, steps)
  for _ = 1, steps or 200 do
    local settled = t.git.wait(100)
    t.settle()
    if ready(settled) then
      return
    end
  end
  error("timed out waiting for " .. what .. "\n" .. t.screen())
end

local function rebase_menu(item)
  t.keys "r"
  until_true(function(settled)
    return settled and (t.buffer("menu") or ""):find(item, 1, true)
  end, "the rebase menu entry " .. item, 100)
end

t.open(dir .. "/b.py")
t.keys "M-x git.status_dwim RET"
t.ok(t.git.wait(20000), "status finished loading")

rebase_menu "elsewhere"
t.keys "- i"
t.ok(t.lua [[ return table.concat(ned.menu.args(), " "):find("--interactive", 1, true) ~= nil ]],
  "interactive rebase is enabled")
t.keys "e"
until_true(function()
  return current() == "Minibuf-1"
    and (t.buffer("Minibuf-1") or ""):find("Rebase topic onto", 1, true)
    and t.screen():find("onto", 1, true)
end, "the branch prompt", 100)
local args = t.lua [[return table.concat(ned.menu.args("git.rebase"), " ")]]
t.ok(args:find("--interactive", 1, true), "the branch command received the interactive switch: " .. args)
t.type "main"
t.keys "RET"
until_true(function()
  return current() == "git-rebase-todo"
end, "the todo list")
t.ok(t.buffer("git-rebase-todo"):find("^pick %x+ [# ]*Change line 2 on topic"), t.buffer("git-rebase-todo"))
t.keys "C-c C-c"
until_true(function()
  return t.git.git(dir, "status", "--porcelain").stdout:find("UU a.txt", 1, true) ~= nil
end, "the rebase to stop on the conflict")

t.keys "M-x git.status_dwim RET"
t.git.wait(5000)
local abbrev = function(rev)
  return (t.git.git(dir, "rev-parse", "--short", rev).stdout:gsub("%s+$", ""))
end
local status = t.buffer(current())
t.ok(status:find("\njoin " .. abbrev "topic" .. " Change line 2 on topic\n", 1, true), status)
t.ok(status:find("\nonto " .. abbrev "main" .. " Change line 2 on main\n", 1, true), status)
t.ok(not status:find("done " .. abbrev "topic", 1, true), "the stopped commit is not done:\n" .. status)

t.open(dir .. "/a.txt")
t.settle()
t.lua [[
  local b = ned.buffer.current()
  local at = b:text(0, b:len()):find("line 2 on topic", 1, true)
  ned.view.current():set_selections({ at - 1 })
]]
t.keys "M-x"
t.type "conflict.keep_theirs"
t.keys "RET"
t.settle()
t.ok(t.buffer("a.txt"):find("\nline 2 on topic\nline 3\n", 1, true), t.buffer("a.txt"))
t.ok(not t.buffer("a.txt"):find("<<<<<<<", 1, true), "resolved:\n" .. t.buffer("a.txt"))
until_true(function()
  return t.screen():find("save and stage it?", 1, true) ~= nil
end, "the offer to save and stage", 100)
t.keys "y"
until_true(function()
  return (t.buffer("Messages") or ""):find("Staged a.txt", 1, true)
end, "the resolved file to be staged")
local staged = t.git.git(dir, "show", ":a.txt")
t.eq(staged.code, 0, staged.stderr)
t.eq(staged.stdout, t.buffer("a.txt"), "the index holds the resolution")

t.keys "M-x git.status_dwim RET"
t.keys "g"
t.ok(t.git.wait(5000), "the status buffer settles after staging")
rebase_menu "Continue"
t.keys "r"
until_true(function()
  return current() == "COMMIT_EDITMSG"
end, "the commit message in ned")
t.keys "C-c C-c"
until_true(function()
  return t.git.git(dir, "status", "--porcelain=v2", "--branch").stdout:find("# branch.head topic", 1, true) ~= nil
    and not t.git.git(dir, "status").stdout:find("rebase", 1, true)
end, "the rebase to end")
t.eq(t.git.git(dir, "log", "-2", "--format=%s").stdout, "Change line 2 on topic\nChange line 2 on main\n",
  "topic sits on main")
t.ok(t.git.git(dir, "show", "HEAD:a.txt").stdout:find("line 2 on topic\n", 1, true), "with the kept version")
