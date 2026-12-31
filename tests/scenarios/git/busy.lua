-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Staging waits for an index lock and reports failure if the lock outlasts the retries.

local t = ned.test
t.scheme "ned-adv360"
local dir = t.git.fixture("demo")
t.open(dir .. "/a.txt")

local function current()
  return t.lua "return ned.buffer.current().name"
end

local function line()
  return t.lua [[
    local b, v = ned.buffer.current(), ned.view.current()
    return b:line(b:line_col(v:selections()[1].head).line)
  ]]
end

local function go(text)
  local s = "\n" .. t.buffer("demo")
  local found = s:find("\n" .. text .. "\n", 1, true)
  t.ok(found, "no line " .. text)
  t.lua(("ned.view.current():set_selections({%d})"):format(found - 1))
end

local function staged()
  return t.git.git(dir, "diff", "--cached", "--name-only").stdout
end

local function pending()
  return t.lua [[ return #ned.decor.namespace("git-pending"):get(ned.buffer.current()) ]]
end

local function mode_line()
  return t.screen():match("\n([^\n]*)\n[^\n]*\n?$") or ""
end

t.keys "M-x git.status_dwim RET"
t.ok(t.git.wait(20000))
t.keys "M-2"
t.ok(t.git.wait(20000))

t.git.lock(dir)
go "modified   a.txt"
t.keys "s"
t.ok(t.git.busy(10000), "the mode line says the write waits for index.lock")
t.ok(mode_line():find("waiting for index.lock", 1, true), mode_line())
t.eq(pending(), 1, "the file fades while the write waits")
t.eq(line(), "modified   b.py", "point is on the next file meanwhile")
t.git.unlock(dir)
t.ok(t.git.wait(20000), "the write runs once the lock goes")
t.eq(staged(), "a.txt\nb.py\n")
t.eq(pending(), 0, "the fade clears after staging")
t.eq(line(), "modified   b.py", "point stays on the next file")
t.ok(not mode_line():find("waiting", 1, true), "the mode line clears: " .. mode_line())

t.git.lock(dir)
go "modified   b.py"
t.keys "s"
t.ok(t.git.busy(10000))
t.ok(t.git.wait(30000), "the write gives up after its retries")
t.git.unlock(dir)
t.eq(staged(), "a.txt\nb.py\n", "nothing changed")
t.eq(line(), "modified   b.py", "point is back on the file")
t.ok(t.buffer("demo"):find("GitError! the repository is busy", 1, true), t.buffer("demo"))
t.ok(tostring(t.echo()):find("[Type $ for details]", 1, true), tostring(t.echo()))
t.keys "$"
t.ok(t.git.wait(20000))
t.eq(current(), "process: demo")
local log = t.buffer("process: demo")
t.ok(log:find("  0 git … add -u -- a.txt", 1, true), log)
t.ok(log:find("  ? git … add -u -- b.py", 1, true), log)
t.keys "q"
t.ok(t.git.wait(20000))
t.eq(current(), "demo")
t.keys "g"
t.ok(t.git.wait(20000))
t.ok(not t.buffer("demo"):find("GitError!", 1, true), "g takes the error header away")
