-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- A single-commit rebase must target the chosen commit even when a merge puts another one first.
-- ext: git

local t = ned.test
t.scheme "ned-adv360"
local dir = t.git.fixture("merged")
local function git(...)
  local r = t.git.git(dir, ...)
  t.eq(r.code, 0, table.concat({ ... }, " ") .. ": " .. tostring(r.stderr))
  return r
end

t.eq(git("log", "--reverse", "--topo-order", "--no-merges", "--format=%s", "side^..HEAD").stdout,
  "X on main\nZ on side\n", "the chosen commit is second in replay order")
t.eq(git("diff", "--name-only", "HEAD^1", "HEAD").stdout, "side.txt\n", "the merge brings in side.txt")
t.eq(git("diff", "--name-only", "HEAD^2", "HEAD").stdout, "main.txt\n", "only main added main.txt")

local function rebasing()
  local f = io.open(dir .. "/.git/rebase-merge/interactive", "rb")
  if f then
    f:close()
  end
  return f ~= nil
end

local function shows(text, buffer_pattern)
  for _ = 1, 100 do
    t.git.wait(100)
    t.settle()
    if buffer_pattern == "menu" then
      if t.lua [[ local key = ned.keymap.lookup("C-q"); return key and key.cmd == "menu.quit_all" ]]
        and (t.buffer("menu") or ""):find(text, 1, true) then return true end
    elseif buffer_pattern then
      local name = t.lua("return ned.buffer.current().name")
      if name:find(buffer_pattern) and (t.buffer(name) or ""):find(text, 1, true) then return true end
    elseif (t.screen() .. (t.buffer("Minibuf-1") or "")):find(text, 1, true) then
      return true
    end
  end
  return false
end

local function pick(rev)
  local short = git("rev-parse", "--short", rev).stdout:gsub("%s+$", "")
  -- The status buffer may already show HEAD while the picker is opening.
  t.ok(shows(short, "^git%-log%-select"), "the commits are listed in log-select:\n" .. t.screen())
  t.lua(([[
    local b = ned.buffer.current()
    local at = b:text(0, b:len()):find(%q, 1, true) - 1
    ned.view.current():set_selections({ at })
  ]]):format(short))
  t.keys "."
  return short
end

t.open(dir .. "/b.py")
t.keys "M-x git.status_dwim RET"
t.ok(t.git.wait(20000), "the status settles")
t.keys "M-<"
t.keys "r"
t.ok(shows("to remove a commit", "menu"), "the rebase menu:\n" .. t.screen())
t.keys "k"
local side = pick("side")
local question = ("Rebase to remove %s \"Z on side\", rewriting 2 commits after it? (y or n)"):format(side)
t.ok(shows(question), "the safety net asks first:\n" .. t.screen() .. (t.buffer("Minibuf-1") or ""))
t.keys "y"
t.ok(shows("Proceed despite merge in rebase range?"), "a merge in the range is confirmed:\n" .. t.screen())
t.keys "y"
t.ok(t.git.wait(20000), "the status refreshes after removing the commit")
local log = git("log", "--format=%s").stdout
t.ok(not log:find("Z on side", 1, true), "`r k` removes the chosen commit:\n" .. log)
t.ok(log:find("X on main", 1, true), "and keeps the commit the todo list starts with:\n" .. log)
t.eq(git("ls-tree", "--name-only", "HEAD", "--", "main.txt", "side.txt").stdout, "main.txt\n",
  "only the first parent's file remains")
t.ok(not rebasing(), "the rebase is done")

t.keys "M-<"
t.keys "r"
t.ok(shows("to modify a commit", "menu"), "the rebase menu again")
t.keys "m"
pick("HEAD")
for _ = 1, 100 do
  t.git.wait(200)
  t.settle()
  if rebasing() then
    break
  end
end
t.ok(rebasing(), "`r m` stops at the commit")
t.ok(t.git.wait(20000), "the status shows the rebase in progress")
t.ok(not (t.echo() or ""):find("rebase finished", 1, true), "editing a commit pauses the rebase")
t.keys "r"
t.ok(shows("Continue", "menu"), "while rebasing the menu continues:\n" .. t.screen())
local screen = t.screen()
t.ok(not screen:find("interactively", 1, true) and not screen:find("to modify a commit", 1, true),
  "and shows nothing else:\n" .. screen)
t.keys "a"
t.ok(t.git.wait(20000), "aborting an untouched edit needs no confirmation")
for _ = 1, 100 do
  t.git.wait(200)
  t.settle()
  if not rebasing() then
    break
  end
end
t.ok(not rebasing(), "the rebase is aborted")

-- Interactive single-commit actions prepare the requested change for review.
t.lua [[ ned.opt.language.cc_program = "no-grammar-compiler" ]]
local tip = git("rev-parse", "HEAD").stdout
t.keys "M-< r - i m"
local chosen = pick("HEAD")
t.ok(shows("git-rebase-todo"), t.screen())
t.ok(t.buffer("git-rebase-todo"):find("edit " .. chosen, 1, true), t.screen())
t.keys "C-c C-k"
t.ok(t.git.wait(20000))
t.eq(git("rev-parse", "HEAD").stdout, tip)
t.ok(not rebasing())
