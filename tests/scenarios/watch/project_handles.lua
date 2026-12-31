-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- ext: git, term, proc
-- Closing a project releases its watches and processes so it can be removed while ned still runs.
local t = ned.test
if not t.windows then return end
t.scheme "ned-adv360"

local function kill(name)
  t.lua(("ned.spawn(function() ned.buffer.get(%q):kill() end)"):format(name))
  t.settle()
  t.eq(t.lua(("return ned.buffer.get(%q) ~= nil"):format(name)), false, name)
end

t.file("parent/project/.project", "")
local file = t.file("parent/project/sub/plain.txt", "still open\n")
local parent = file:gsub("\\", "/"):match("^(.*)/project/sub/plain.txt$")
local before = t.ext("watch", "stats")
t.open(file)
t.ok(t.ext("watch", "wait_idle"), "the file watch is ready")
local watching = t.ext("watch", "stats")
t.ok(watching.subscriptions > before.subscriptions, "the file acquired a subscription")
-- Windows checks marker names in each directory up to the project root without watching those trees.
t.eq(watching.polled - before.polled, 2, "marker checks in sub/ and project/")
t.eq(watching.watched - before.watched, 1, "the file's directory acquired a native watch")
assert(os.rename(parent, parent .. "-moved"))
t.expect_text("plain.txt", "still open\n")
kill("plain.txt")

-- Use the normal status command. A Git harness handle would itself own the repository.
local dir = t.git.fixture("demo"):gsub("\\", "/")
t.open(dir .. "/a.txt")
local function marks()
  return t.lua [[ return #ned.decor.namespace("git-gutter"):get(ned.buffer.current()) ]]
end
for _ = 1, 500 do
  if marks() == 2 then break end
  t.git.wait(50)
end
t.eq(marks(), 2, "the gutter read both changed lines of a.txt")
t.advance(3000)
t.settle()
t.ok(t.proc.wait_idle(10000), "Git released the worktree while the file stayed open")
local git_parent = assert(dir:match("^(.*)/[^/]+$"))
assert(os.rename(git_parent, git_parent .. "-moved"))
assert(os.rename(git_parent .. "-moved", git_parent))
local listing = t.lua(("return ned.dir.open(%q).name"):format(dir))
t.keys "M-x git.status_dwim RET"
t.ok(t.git.wait(20000), "status finished")
t.eq(t.lua "return ned.buffer.current().mode", "git-status")
local status = t.lua "return ned.buffer.current().name"
t.eq(t.proc.run("mkdir", "-p", dir .. "/terminal-subdir").code, 0)
local term = t.lua(([[
  _G.project_term = ned.terminal.open {
    cwd = %q, cmd = {"cmd.exe", "/d", "/c", "cd terminal-subdir && echo ready>entered && ping -n 60 127.0.0.1"},
    name = "project shell"
  }
  return project_term:buffer().name
]]):format(dir))
local pid = t.term.pid(term)
local function entered()
  local f = io.open(dir .. "/terminal-subdir/entered", "rb")
  if f then f:close(); return true end
end
for _ = 1, 100 do
  if entered() then break end
  t.proc.run("sleep", "0.05")
end
t.ok(entered(), "the live shell changed into the project's subdirectory")
t.lua "project_term:kill()"
t.ok(t.term.wait_gone(pid, 10000), "the terminal and its children exited")
kill(status)
kill(listing)
kill("a.txt")
t.ok(t.ext("watch", "wait_idle"), "the watch hub handled the closes")
t.ok(t.proc.wait_idle(10000), "the final project jobs ended")
local rm = t.proc.run("rm", "-rf", dir)
t.eq(rm.code, 0, rm.stderr)
t.eq(t.proc.run("sh", "-c", 'test ! -e "$1"', "sh", dir).code, 0, "the project was removed while the editor was running")
