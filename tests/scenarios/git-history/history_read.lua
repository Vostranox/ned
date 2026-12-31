-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc

-- A slow first read leaves the calling window intact until the log has rows.
local t = ned.test
local script = t.file("held-log", [[
case " $* " in
  *" log -z "*" refs/heads/main "*|*" log -z "*" --all "*)
    : > "$0.entered"
    while test -f "$0.hold"; do sleep .02; done ;;
esac
]])
t.lua(("ned.opt.git.program = %q"):format(t.proc.script(script, "before_git")))
local g = dofile(t.root() .. "/tests/data/git/prompt-at-point.lua")
t.scheme "emacs"
local function hold(keys)
  os.remove(script .. ".entered")
  t.file(script .. ".hold", "")
  t.keys(keys)
  g.wait(function()
    local f = io.open(script .. ".entered")
    if f then f:close(); return true end
  end, "Git is waiting before the first batch")
  t.advance(1000)
end

local before = t.buffer("a.txt")
t.record_screens()
hold("C-x v L")
t.keys "RET"
t.settle()
t.eq(t.lua "return ned.buffer.current().name", "a.txt", "the caller stays visible")
t.eq(t.buffer("a.txt"), before, "the queued visit cannot insert a newline")
assert(os.remove(script .. ".hold"))
g.point("revision: demo", "Add helper")
for _, frame in ipairs(t.screens()) do
  if frame:find("Commits in main", 1, true) then t.ok(frame:find("Add helper", 1, true), frame) end
end

t.open(g.dir .. "/README.md")
before = t.buffer("README.md")
hold("C-x v l")
t.keys "RET C-g"
t.settle()
assert(os.remove(script .. ".hold"))
t.git.wait(20000)
t.eq(t.lua "return ned.buffer.current().name", "README.md", "quit abandons the visit")
t.eq(t.buffer("README.md"), before, "quit discards the queued visit")

t.lua [[ ned.macro.define("history", "C-x v l RET", { key = "<f8>" }) ]]
hold("<f8>")
t.eq(t.buffer("README.md"), before, "a macro also waits for the log")
assert(os.remove(script .. ".hold"))
g.point("revision: demo", "Update readme")
t.eq(t.buffer("README.md"), before)

-- A same-window replacement can be locked before its first batch arrives.
local function current()
  return t.lua "return ned.buffer.current().name"
end
local function lock_during(keys, shown)
  t.ok(t.git.wait(20000))
  hold(keys)
  t.keys "L b"
  g.wait(function() return current() ~= "log: demo" end, "locking while Git waits")
  t.eq(current(), "log(Commits in " .. shown .. "): demo")
end
g.command("git.log_all")
g.point("log: demo", "Add feature file")
lock_during("l l", "--all")
assert(os.remove(script .. ".hold"))
g.point("log(Commits in main): demo", "Add helper")
t.keys "L b"
g.point("log: demo", "Add helper")
lock_during("l a", "main")
t.keys "C-g"
t.settle()
t.ok(t.git.wait(5000), "the replacement stopped")
assert(os.remove(script .. ".hold"))
t.eq(current(), "log(Commits in main): demo")
t.keys "l a"
g.point("log: demo", "Add feature file")
t.keys "L b"
t.ok(t.git.wait(20000))
t.ok(t.buffer(current()):find("Add feature file", 1, true), "the cancelled query did not claim this lock")

-- Reusing the same file log keeps the old rows interactive until the replacement arrives.
t.open(g.dir .. "/a.txt")
g.command("git.log_buffer_file")
g.point("log(main -- a.txt): demo", "Initial commit")
t.ok(t.git.wait(20000))
g.command("git.log_buffer_file")
g.wait(function() return t.screen():find("Log file", 1, true) end, "the file picker")
t.type "b.py"
g.selected("b.py")
hold("RET")
t.keys "C-RET"
g.wait(function() return t.lua "return ned.buffer.current().name" == "a.txt" end, "visit the displayed file")
assert(os.remove(script .. ".hold"))
