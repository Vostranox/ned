-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- A rejected commit reports the hook's output and preserves any finished message.
-- ext: api, git

local t = ned.test
t.scheme "ned-adv360"
local server = t.api.start()
t.ok(server.edit, "the ned-edit helper exists (cargo build -p ned)")
local dir = t.git.fixture("demo")
t.open(dir .. "/a.txt")
t.keys "M-x git.status_dwim RET"
t.git.wait(20000)

local function current()
  return t.lua "return ned.buffer.current().name"
end

local function message_opens()
  for _ = 1, 200 do
    t.settle()
    if current() == "COMMIT_EDITMSG" then
      return true
    end
    t.git.wait(100)
  end
  return false
end

local function echoed(what)
  local echo
  for _ = 1, 200 do
    t.git.wait(100)
    echo = tostring(t.echo())
    if echo:find(what, 1, true) then
      -- Git reports the error before the status view finishes rendering it.
      t.ok(t.git.wait(20000), "the status view settled after " .. what)
      break
    end
  end
  return echo
end

local function process_log()
  t.keys "$"
  t.git.wait(20000)
  t.eq(current(), "process: demo")
  local log = t.buffer("process: demo")
  for _ = 1, 100 do
    if not log:find("run git", 1, true) then
      break
    end
    t.git.wait(100)
    log = t.buffer("process: demo")
  end
  t.keys "q"
  t.git.wait(20000)
  return log
end

local function failing_hook(name)
  local path = dir .. "/.git/hooks/" .. name
  local file = assert(io.open(path, "wb"))
  file:write "#!/bin/sh\necho 'lint: checking a.txt'\necho 'lint: 2 problems' >&2\nexit 1\n"
  file:close()
  t.eq(t.api.wait_process(t.api.spawn { "chmod", "+x", path }, 20000).code, 0, "the hook runs")
  return path
end

local function count(text, part)
  local n, at = 0, 1
  while true do
    local found = text:find(part, at, true)
    if not found then
      return n
    end
    n, at = n + 1, found + #part
  end
end

local function hook_refused(n)
  local echo = echoed "lint"
  t.eq(echo, "Git error: lint: 2 problems  [Type $ for details]", "the hook's last line, as magit says it")
  t.ok(not echo:find("editor", 1, true), echo)
  t.ok(t.buffer("demo"):find("GitError! lint: 2 problems", 1, true), t.buffer("demo"))
  t.eq(#t.api.sessions(), 0, "no edit session is left")
  t.eq(current(), "demo", "the status shows, no message buffer")
  local log = process_log()
  local logged = "  1 git … commit\nlint: checking a.txt\nlint: 2 problems\n"
  t.eq(count(log, logged), n, "the hook's whole output under git's exit code:\n" .. log)
  for _, left_out in ipairs { "NED-EDITOR", "editor", "Canceled by user", "Please supply" } do
    t.ok(not log:find(left_out, 1, true), left_out .. ":\n" .. log)
  end
end

local head = t.git.git(dir, "rev-parse", "HEAD").stdout
local pre_commit = failing_hook "pre-commit"
t.keys "c c"
hook_refused(1)
t.eq(t.git.git(dir, "rev-parse", "HEAD").stdout, head, "nothing was committed")
os.remove(pre_commit)

local commit_msg = failing_hook "commit-msg"
t.keys "c c"
t.ok(message_opens(), "the message opens")
t.lua [[ ned.buffer.current():insert(0, "Fix the frobnicator") ]]
t.keys "C-c C-c"
hook_refused(2)
t.eq(t.git.git(dir, "rev-parse", "HEAD").stdout, head, "nothing was committed")
os.remove(commit_msg)
t.keys "c c"
t.ok(message_opens(), "a second message opens")
t.keys "M-p"
t.settle()
t.ok(t.buffer("COMMIT_EDITMSG"):find("^Fix the frobnicator"), "M-p brings the refused message back")
t.keys "C-c C-k"
t.eq(echoed "Canceled", "Canceled by user")

t.git.git(dir, "reset", "-q", "--hard")
t.git.git(dir, "clean", "-qfd")
t.keys "g"
t.git.wait(20000)
t.keys "c"
t.settle()
t.keys "- a"
t.settle()
t.keys "c"
local echo = echoed "nothing to commit"
t.eq(echo, "Git error: nothing to commit, working tree clean  [Type $ for details]", echo)
t.ok(t.buffer("demo"):find("GitError! nothing to commit, working tree clean", 1, true), t.buffer("demo"))
t.eq(#t.api.sessions(), 0, "no edit session is left")
local log = process_log()
t.ok(log:find("\nnothing to commit, working tree clean\n", 1, true), log)
