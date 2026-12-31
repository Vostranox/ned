-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Harvest moves a commit off its source branch. A hard reset asks before discarding work.
-- ext: git

local t = ned.test
t.scheme "ned-adv360"
local dir = t.git.fixture("demo", "clean")
local function git(...)
  local r = t.git.git(dir, ...)
  t.eq(r.code, 0, table.concat({ ... }, " ") .. ": " .. tostring(r.stderr))
  return r.stdout:gsub("%s+$", "")
end
t.eq(git("status", "--porcelain"), "", "the branches start from a clean work tree")
local base = git("rev-parse", "HEAD")
t.git.fixture_step(dir, "checkout", "-q", "-b", "dev")
t.file(dir .. "/dev.txt", "dev\n")
t.git.fixture_step(dir, "add", "dev.txt")
t.git.fixture_step(dir, "commit", "-q", "-m", "D on dev")
local dev = git("rev-parse", "HEAD")
t.git.fixture_step(dir, "checkout", "-q", "-b", "feat", base)
t.file(dir .. "/feature.txt", "feature\n")
t.git.fixture_step(dir, "add", "feature.txt")
t.git.fixture_step(dir, "commit", "-q", "-m", "F on feat")
local f = git("rev-parse", "HEAD")
t.git.fixture_step(dir, "checkout", "-q", "main")

local function shows(text)
  for _ = 1, 100 do
    t.git.wait(100)
    t.settle()
    if (t.screen() .. (t.buffer("menu") or "") .. (t.buffer("Minibuf-1") or "")):find(text, 1, true) then
      return true
    end
  end
  return false
end
local function waits(done)
  for _ = 1, 100 do
    t.git.wait(200)
    t.settle()
    if done() then
      return true
    end
  end
  return false
end

t.open(dir .. "/b.py")
t.keys "M-x git.status_dwim RET"
t.git.wait(20000)
t.keys "A"
t.ok(shows("Harvest"), "the cherry-pick menu:\n" .. t.screen())
t.keys "h"
t.ok(shows("Harvest cherry"), "the commit is read:\n" .. t.screen())
t.type(f)
t.keys "RET"
t.ok(waits(function()
  return git("log", "-1", "--format=%s", "main") == "F on feat"
end), "`A h` picks the commit onto main: " .. tostring(t.echo()))
t.ok(waits(function()
  return git("rev-parse", "feat") == base
end), "and takes it off feat, whose tip it was")
t.eq(git("rev-parse", "dev"), dev, "dev, which lacks it, stays as it was")
t.eq(git("symbolic-ref", "--short", "HEAD"), "main", "main stays checked out")

t.keys "A"
t.ok(shows("Harvest"), "the menu again")
t.keys "h"
t.ok(shows("Harvest cherry"), "the commit is read again")
t.type "HEAD"
t.keys "RET"
t.ok(shows("Cannot harvest cherries that are reachable from HEAD"), "a commit main has is refused:\n" .. t.screen())

local head = git("rev-parse", "HEAD")
t.keys "V"
t.ok(shows("Revert commit"), "the revert menu:\n" .. t.screen())
t.keys "V"
t.ok(shows("Revert commit"), "the commit is read")
t.type "HEAD"
t.keys "RET"
t.ok(waits(function() return t.lua("return ned.buffer.current().name") == "COMMIT_EDITMSG" end))
t.eq(git("rev-parse", "HEAD"), head, "Git waits for the requested edit")
t.keys "C-c C-c"
t.ok(waits(function()
  return git("log", "-1", "--format=%s"):find("^Revert") ~= nil
end), "`V V` reverts the commit: " .. git("log", "-1", "--format=%s"))

t.keys "A"
t.ok(shows("Pick"), "the cherry-pick menu")
t.keys "A"
t.ok(shows("Cherry-pick"), "the commit is read")
t.type(dev)
t.keys "RET"
t.ok(waits(function()
  return git("log", "-1", "--format=%s") == "D on dev"
end), "`A A` picks dev's commit")

t.file(dir .. "/b.py", "changed\n")
t.keys "X"
t.ok(shows("hard"), "the reset menu:\n" .. t.screen())
t.keys "h"
t.ok(shows("Hard reset"), "the commit is read")
t.type(head)
t.keys "RET"
local question = ("Reset main hard to %s \"F on feat\", dropping 2 commits and discarding uncommitted "
  .. "changes in 1 file?"):format(git("rev-parse", "--short", head))
t.ok(shows(question), "a hard reset that loses commits and changes asks:\n" .. t.screen())
t.keys "y"
t.ok(waits(function()
  return git("rev-parse", "HEAD") == head
end), "`X h` resets to the commit")
t.eq(git("status", "--porcelain", "--untracked-files=no"), "", "and the work tree with it")
