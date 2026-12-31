-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, term, proc, api

-- Slow Git reads hold early answers for the worktree prompts. Cancellation discards them.

local t = ned.test
t.scheme "ned-adv360"
t.lua [[
  ned.opt.git.gutter = false
  ned.opt.agents.program = "sleep 600"
]]
local file = t.file("demo/a.txt", "a\n")
local other = t.file("demo/b.txt", "b\n")
local dir = file:match "^(.*)/a%.txt$"
t.resize(#dir + 48, 24)

local function git(...)
  local out = t.proc.run("git", "-C", dir, "-c", "user.name=t", "-c", "user.email=t@localhost", ...)
  t.eq(out.code, 0, out.stderr)
  return (out.stdout:gsub("%s+$", ""))
end
git("init", "-q", "-b", "main")
git("add", "a.txt")
git("commit", "-q", "-m", "First")

-- A .hold file pauses Git, .fail forces failure and .rival creates the branch just before Git does.
local script = t.file("slow-git", ([[
case " $* " in
  *" --version "*) step=version ;;
  *" rev-parse --verify --quiet --end-of-options HEAD"*) step=head ;;
  *" rev-parse --verify --quiet --end-of-options gone"*) step=name ;;
  *" worktree add "*) step=make ;;
  *) exit 0 ;;
esac
if [ "$step" = make ] && [ -e "$0.rival" ]; then
  read -r rival < "$0.rival"
  git -C "%s" branch "$rival"
fi
if [ -e "$0.$step.hold" ]; then
  : > "$0.$step.entered"
  while [ -e "$0.$step.hold" ]; do sleep 0.05; done
fi
if [ -e "$0.$step.fail" ]; then echo "no answer" >&2; exit 128; fi
exit 0
]]):format(dir))

local function exists(path)
  local f = io.open(path)
  if f then f:close() end
  return f ~= nil
end
local function wait_for(what, check)
  for _ = 1, 200 do
    t.settle()
    if check() then return end
    t.proc.run("sleep", "0.05")
  end
  error(what .. "\n" .. t.screen() .. "\n" .. (t.buffer("Messages") or ""))
end
local function shows(text)
  wait_for("no " .. text, function() return t.screen():find(text, 1, true) end)
end
local function says(text)
  wait_for("no message " .. text, function() return (t.buffer("Messages") or ""):find(text, 1, true) end)
end
local function hold(step) t.file(("%s.%s.hold"):format(script, step), "") end
local function release(step) assert(os.remove(("%s.%s.hold"):format(script, step))) end
local function held(step)
  local entered = ("%s.%s.entered"):format(script, step)
  wait_for("not held at " .. step, function() return exists(entered) end)
  assert(os.remove(entered))
  t.advance(500)
end
local function current() return t.lua "return ned.buffer.current().name" end
local function agents() return t.lua "return #ned.agents.list()" end
local function has_branch(name) return git("branch", "--list", name) ~= "" end
local function ask(branch)
  t.keys "M-x agents.new_worktree RET"
  shows "Create branch"
  t.type(branch)
  t.keys "RET"
  shows "Create worktree"
  t.keys "RET"
  shows "Agent ("
end
local function open_file()
  t.open(file)
  t.lua [[ned.modal.enter("modeless")]]
end
local function untouched(why)
  t.eq(current(), "a.txt", why)
  t.eq(t.buffer("a.txt"), "a\n", why)
end

open_file()
t.keys "M-x agents.new_here RET"
shows "Agent ("
t.keys "RET"
wait_for("an agent", function() return agents() == 1 end)
open_file()

hold "version"
t.lua(("ned.opt.git.program = %q"):format(t.proc.script(script, "before_git")))
t.keys "M-x agents.git_status RET"
held "version"
t.keys "M-x"
release "version"
says "its Git status is in buffer demo"
t.ok(t.lua "return ned.picker.session() ~= nil", "the prompt stays")
t.keys "C-g"
untouched "after the status"
t.keys "M-x agents.git_status RET"
wait_for("the status", function() return current() == "demo" end)
t.ok(t.git.wait(20000))
open_file()

hold "head"
t.file(script .. ".head.fail", "")
t.keys "M-x agents.new_worktree RET"
held "head"
t.type "unsure"
t.keys "RET"
t.advance(500)
untouched "during the reads"
release "head"
says "no answer"
t.ok(not t.screen():find("Create branch", 1, true), t.screen())
untouched "after a failed read"
assert(os.remove(script .. ".head.fail"))

t.file(script .. ".name.fail", "")
t.keys "M-x git.worktree_add_sparse RET"
shows "Sparse worktree of"
t.type "gone"
t.keys "RET"
shows "no answer"
t.ok(not t.screen():find("Create worktree", 1, true), t.screen())
assert(os.remove(script .. ".name.fail"))

hold "head"
t.keys "M-x agents.new_worktree RET"
held "head"
t.type "early"
t.keys "RET RET RET"
t.advance(500)
untouched "before the first question"
release "head"
wait_for("the agent in demo_early", function() return current() == "demo_early/claude" end)
t.ok(has_branch "early")
t.eq(t.buffer("a.txt"), "a\n")
open_file()

local program = t.file("agent-codex", "#!/bin/sh\n")
t.lua(([[ned.opt.agents.executables = { claude = %q, codex = %q }]]):format(
  t.proc.script(t.file("agent-claude", "#!/bin/sh\n")), t.proc.script(program)))
t.keys "M-x agents.new_worktree RET"
shows "Create branch"
hold "head"
assert(os.remove(program))
t.type "ahead"
t.keys "RET"
shows "Create worktree"
t.keys "RET"
shows "Agent ("
t.type "cod"
t.keys "TAB"
shows "codex"
t.keys "C-g"
release "head"
t.ok(not has_branch "ahead")
t.lua "ned.opt.agents.executables = {}"

local before = agents()
hold "head"
t.keys "M-x agents.new_worktree RET"
held "head"
t.keys "C-g"
t.ok(t.git.wait(5000), "the read ends while Git is held")
release "head"
t.settle()
t.ok(not t.screen():find("Create branch", 1, true), t.screen())
ask "halted"
hold "make"
t.keys "RET"
held "make"
t.keys "C-g"
t.ok(t.git.wait(5000), "Git ends while it is held")
release "make"
t.settle()
t.ok(not has_branch "halted")
t.eq(agents(), before)
untouched "after the stop"

-- The whole quit binding shown during the read stops it, even after a partial answer.
t.lua [[
  ned.keys.set("global", "C-g", false)
  ned.keys.set("global", "C-t", false)
  ned.keys.set("global", "C-x q", "keyboard.quit_dwim")
]]
hold "head"
t.keys "M-x agents.new_worktree RET"
held "head"
says "New worktree — reading the repository (C-x q to cancel)"
t.keys "a b C-x q"
t.ok(t.git.wait(5000), "the quit sequence stops the read")
release "head"
t.settle()
untouched "after the quit sequence"
t.lua [[
  ned.keys.set("global", "C-g", "keyboard.quit_dwim")
  ned.keys.set("global", "C-t", "keyboard.quit_dwim")
  ned.keys.set("global", "C-x q", false)
]]

-- Opening a file via the client runs no editor command.
t.api.start()
local user = t.api.client()
ask "replaced"
hold "make"
t.keys "RET"
held "make"
t.api.call(user, "file.open", { path = other })
t.eq(current(), "b.txt")
release "make"
wait_for("the background agent", function()
  return t.lua [[return ned.agents.get("demo_replaced/claude") ~= nil]]
end)
t.ok(not t.buffer("Messages"):find("demo_replaced/claude: started", 1, true), t.buffer("Messages"))
t.eq(current(), "b.txt")
before = agents()
open_file()

ask "rival"
t.file(script .. ".rival", "rival\n")
t.keys "RET"
says "'rival' already exists"
t.ok(t.git.wait(20000))
t.ok(has_branch "rival", "the other branch stays")

ask "claimed"
t.file(script .. ".rival", "claimed\n")
hold "make"
t.keys "RET"
held "make"
t.keys "C-g"
says "Branch claimed exists now"
t.ok(t.git.wait(20000))
t.ok(has_branch "claimed", "the other branch stays")
release "make"
assert(os.remove(script .. ".rival"))
t.eq(agents(), before)
