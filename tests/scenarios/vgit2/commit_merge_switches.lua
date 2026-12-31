-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Merge commits must ignore the previous commit's --all and --no-verify switches.
-- ext: git, proc

local t = ned.test
local g = assert(loadfile(t.root() .. "/tests/data/git/prompt-at-point.lua"))("linear")

local function current()
  return t.lua "return ned.buffer.current().name"
end

local function message(text)
  g.wait(function() return current() == "COMMIT_EDITMSG" end, "the message opens")
  if text then
    t.lua(("ned.buffer.current():insert(0, %q)"):format(text))
  end
  t.keys "C-c C-c"
  g.wait(function() return current() ~= "COMMIT_EDITMSG" end, "the message closes")
  t.ok(t.git.wait(20000))
end

local function pending_merge(branch)
  t.git.fixture_step(g.dir, "checkout", "-q", "-b", branch)
  t.file(g.dir .. "/a.txt", branch .. "\n")
  t.git.fixture_step(g.dir, "commit", "-qm", "Theirs in " .. branch, "a.txt")
  t.git.fixture_step(g.dir, "checkout", "-q", "main")
  t.file(g.dir .. "/a.txt", "ours before " .. branch .. "\n")
  t.git.fixture_step(g.dir, "commit", "-qm", "Ours before " .. branch, "a.txt")
  t.eq(t.git.git(g.dir, "merge", branch).code, 1, "the merge stops on a conflict")
  t.file(g.dir .. "/a.txt", "both\n")
  t.git.fixture_step(g.dir, "add", "a.txt")
end

local function commit_merge(branch)
  local ours, theirs = g.git("rev-parse", "HEAD"), g.git("rev-parse", branch)
  t.keys "C-x g"
  t.ok(t.git.wait(20000))
  t.keys "m"
  g.wait(function() return t.screen():find("Commit merge", 1, true) end, "the merge menu")
  t.keys "m"
  message()
  t.eq(g.git("log", "-1", "--format=%P"), ours .. " " .. theirs, "the merge is committed")
end

t.file(g.dir .. "/b.py", "one\n")
t.keys "C-x g"
t.ok(t.git.wait(20000))
t.keys "c"
t.ok(t.git.wait(20000))
t.keys "- a - h"
t.ok(t.git.wait(20000))
t.eq(t.lua "return table.concat(ned.menu.args(), ' ')", "--all --no-verify", t.screen())
t.keys "c"
message("Commit everything")
t.eq(g.git("log", "-1", "--format=%s"), "Commit everything")
pending_merge("second")
t.file(g.dir .. "/b.py", "unrelated\n")
t.proc.script(t.file(g.dir .. "/.git/hooks/pre-commit", "#!/bin/sh\necho ran > \"$(git rev-parse --git-dir)/hook-ran\"\n"))
commit_merge("second")
t.eq(g.git("diff", "--name-only"), "b.py", "the unrelated change stays out of the merge")
t.eq(g.git("show", "HEAD:b.py"), "one")
local ran = io.open(g.dir .. "/.git/hook-ran", "rb")
t.ok(ran, "the pre-commit hook ran")
if ran then
  ran:close()
end
