-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- Find the first bad commit by hand and with a script, then end the bisect.
-- ext: git

local t = ned.test
t.scheme "ned-adv360"
t.lua [[ ned.opt.prompt.inline_reveal = "always" ]]
local top = t.file("bisect/README", "fixture\n"):match("^(.*)/README$")
local dir = top .. "/repo"
t.lua(string.format([[ ned.env.set("SHELL", "/bin/sh") ]]))

local function git(...)
  local out = t.git.git(dir, ...)
  t.eq(out.code, 0, table.concat({ ... }, " ") .. ": " .. out.stderr)
  return (out.stdout:gsub("\n$", ""))
end

local function settle()
  t.ok(t.git.wait(20000), "the repository and the git buffers settle")
end

local function press(keys)
  t.keys(keys)
  settle()
end

local function eventually(check, what)
  for _ = 1, 100 do
    if check() then
      return
    end
    t.ok(t.git.wait(20000), "the repository settles")
    t.settle()
  end
  t.ok(check(), what)
end

local function answer(text)
  if text ~= "" then
    t.type(text)
    settle()
  end
  press "RET"
end

local function read(name)
  local file = io.open(dir .. "/" .. name, "rb")
  if not file then
    return nil
  end
  local text = file:read("a")
  file:close()
  return text
end

t.git.git(top, "init", "-q", "-b", "main", "repo")
local commits = {}
for i = 1, 8 do
  t.file("bisect/repo/f.txt", (i >= 6 and "bug " or "fine ") .. i .. "\n")
  git("add", "f.txt")
  git("commit", "-q", "-m", "C" .. i)
  commits[i] = git("rev-parse", "HEAD")
end
local script = t.file("bisect/test.sh", "! git grep -q bug -- '*.txt'\n")

local repo = t.git.open(dir)
t.open(dir .. "/f.txt")
press "M-x git.status_dwim RET"

press "B"
t.ok(t.screen():find("Start script", 1, true), "the bisect menu offers to start: " .. t.screen())
t.ok(not t.screen():find("Good", 1, true), "and not the steps of a bisect")
press "C-g"

t.file("bisect/repo/f.txt", "changed\n")
press "B"
press "B"
answer "HEAD"
answer(commits[1])
t.ok(t.screen():find("Cannot bisect with uncommitted changes", 1, true), t.screen())
git("checkout", "--", "f.txt")

press "B"
press "B"
answer "HEAD"
answer(commits[1])
eventually(function()
  return read(".git/BISECT_LOG") ~= nil and read(".git/BISECT_CMD_OUTPUT") ~= nil
end, "B B started the bisect")
t.ok(read(".git/BISECT_CMD_OUTPUT"):find("^Bisecting:"), read(".git/BISECT_CMD_OUTPUT"))

-- Some Git versions quote 'bad' in the result.
local found = commits[6] .. " is the first "
for _ = 1, 6 do
  if (read(".git/BISECT_CMD_OUTPUT") or ""):find(found, 1, true) then
    break
  end
  local before = read(".git/BISECT_CMD_OUTPUT")
  press "B"
  t.ok(t.screen():find("Good", 1, true) and t.screen():find("Reset", 1, true), "the steps show: " .. t.screen())
  t.ok(not t.screen():find("Start script", 1, true), "not the start")
  press(read("f.txt"):find("bug", 1, true) and "B" or "g")
  eventually(function()
    return read(".git/BISECT_CMD_OUTPUT") ~= before
  end, "the step's output is kept")
end
local output = read(".git/BISECT_CMD_OUTPUT")
t.ok(output:find("^" .. found), "the output heads the sixth commit as the first bad one: " .. output)
press "$"
t.ok(t.buffer("process: repo"):find("bisect good", 1, true), "each step ran in the process buffer")
press "q"

press "B"
press "r"
t.ok(t.screen():find("Reset bisect? (y or n)", 1, true), t.screen())
press "y"
eventually(function()
  return read(".git/BISECT_LOG") == nil
end, "B r ended the bisect")
t.eq(read(".git/BISECT_CMD_OUTPUT"), nil, "and dropped its output")
t.eq(git("rev-parse", "HEAD"), commits[8], "back where it started")

t.lua [[ require("ned.git.menus")["git.bisect"].detail = 7 ]]
git("bisect", "start", "--no-checkout", "HEAD", commits[1])
local candidate = git("rev-parse", "BISECT_HEAD")
t.ok(candidate ~= commits[8])
-- The external start refreshes status, then opening the menu loads the bisect sections.
t.git.refresh(repo)
settle()
press "B"
press "m"
t.ok(t.screen():find("BISECT_HEAD (" .. candidate:sub(1, 7) .. ")", 1, true), t.screen())
git("bisect", "skip")
t.ok(git("rev-parse", "BISECT_HEAD") ~= candidate)
press "o"
t.ok(git("bisect", "log"):find("git bisect good " .. candidate, 1, true), "mark the commit shown before Skip")
press "B"
press "r"
press "y"

press "B"
press "s"
answer "HEAD"
answer(commits[1])
answer("sh " .. script)
eventually(function()
  return (read(".git/BISECT_CMD_OUTPUT") or ""):find(found, 1, true) ~= nil
end, "B s found the sixth commit")
t.ok(git("bisect", "log"):find(" commit: [" .. commits[6] .. "]", 1, true), "git's log agrees")
press "B"
press "r"
press "y"
eventually(function()
  return read(".git/BISECT_LOG") == nil
end, "the scripted bisect ended")

local function within(seconds, check, what)
  for _ = 1, seconds * 10 do
    t.settle()
    if check() then
      return
    end
    t.proc.run("sleep", "0.1")
  end
  t.ok(check(), what)
end

local started = top .. "/started"
local hang = t.file("bisect/hang.sh", ("touch %s\nexec sleep 120\n"):format(started))
press "B"
press "s"
answer "HEAD"
answer(commits[1])
t.type("sh " .. hang)
t.keys "RET"
within(30, function()
  return io.open(started, "rb") ~= nil
end, "the script runs")
t.proc.run("sleep", "1")
t.keys "$"
within(10, function()
  return t.lua("return ned.buffer.current().name") == "process: repo"
end, "the process buffer shows")
t.keys "k"
within(10, function()
  return t.screen():find("Kill git bisect run", 1, true) ~= nil
end, "k asks: " .. t.screen())
t.keys "y"
t.ok(t.git.wait(15000), "k stopped git bisect run, and the repository's writes go on")
press "q"
press "B"
press "r"
press "y"
eventually(function()
  return read(".git/BISECT_LOG") == nil
end, "the interrupted bisect ended")
