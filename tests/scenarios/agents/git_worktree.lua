-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, term, proc

-- Cancelling an agent prompt creates no worktree. Git failures report leftover branches or worktrees.

local t = ned.test
t.scheme "ned-adv360"
t.lua [[
  ned.opt.agents.choose = false
  ned.opt.agents.program = "sleep 600"
]]
local dir = t.git.fixture("demo", "clean"):gsub("\\", "/")
t.resize(#dir + 48, 24)
local parent = dir:match("^(.*)/[^/]+$")
local file = dir .. "/a.txt"
t.open(file)

local function git(where, ...)
  local out = t.git.git(where, ...)
  t.eq(out.code, 0, out.stderr)
  return (out.stdout:gsub("%s+$", ""))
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

local function branches() return git(dir, "branch", "--format=%(refname:short)") end
local function exists(path)
  local f = io.open(path)
  if f then f:close() end
  return f ~= nil
end
local function current() return t.lua "return ned.buffer.current().name" end
local function agents() return t.lua "return #ned.agents.list()" end
local function quiet_start(branch, count)
  local name = "demo_" .. branch .. "/claude"
  wait_for(name, function() return t.lua(("return ned.agents.get(%q) ~= nil"):format(name)) end)
  t.eq(agents(), count)
  local messages = t.buffer("Messages") or ""
  t.ok(not messages:find(" on branch " .. branch, 1, true), messages)
  t.ok(not messages:find(name .. ": started in ", 1, true), messages)
end
-- Windows and Git spell the path differently.
local function same(path) return (path:gsub("\\", "/"):gsub("/+$", "")) end
local function visiting() return same(t.lua "return ned.buffer.current().path") end
local function kill_all()
  t.lua "for _, a in ipairs(ned.agents.list()) do ned.agents.get(a.name):kill() end"
  wait_for("no agents", function() return agents() == 0 end)
end
local before = branches()

local function ask(branch, keys)
  t.keys(keys or "SPC z t")
  shows "Create branch"
  t.type(branch)
  t.keys "RET"
end

local function untouched(why)
  t.eq(branches(), before, why)
  t.eq(agents(), 0, why)
  t.eq(current(), "a.txt", why)
end

t.keys "SPC z t"
shows "Create branch"
t.keys "C-g"
untouched "cancelled at the branch"
ask "one"
shows "Create worktree"
t.keys "C-g"
untouched "cancelled at the directory"
t.lua "ned.opt.agents.choose = true"
ask "one"
shows "Create worktree"
t.keys "RET"
shows "Agent ("
t.keys "C-g"
untouched "cancelled at the agent"
t.ok(not exists(parent .. "/demo_one/a.txt"), "no worktree")
t.lua "ned.opt.agents.choose = false"

ask "a b"
says "Not a valid branch name: a b"
ask "feature/x"
says "Branch feature/x already exists"
untouched "a refused name"

t.lua "ned.opt.agents.default = 'nobody'"
ask "one"
shows "Create worktree"
t.keys "RET"
says "No agent called nobody"
untouched "an unknown agent"
t.lua "ned.opt.agents.default = 'claude'"

-- Git makes the branch before it sees that the directory is taken.
git(dir, "init", "-q", parent .. "/demo_taken")
ask "taken"
shows "Create worktree"
t.keys "RET"
says "already exists  [Type"
says "Branch taken exists now"
git(dir, "branch", "-D", "taken")
untouched "a taken directory"

ask "one"
shows "Create worktree"
t.keys "RET"
quiet_start("one", 1)
local one = parent .. "/demo_one"
t.eq(git(one, "branch", "--show-current"), "one")
t.eq(git(one, "rev-parse", "HEAD"), git(dir, "rev-parse", "HEAD"))
wait_for("the agent shows", function() return current() == "demo_one/claude" end)
t.eq(same(t.lua "return ned.buffer.current().dir"), same(one))

git(one, "commit", "-q", "--allow-empty", "-m", "Ahead")
t.open(file)
t.keys "SPC z ."
wait_for("the list", function() return current() == "agents" end)
t.keys "m"
wait_for("the agent's status", function() return current() == "demo_one" end)
t.ok(t.git.wait(20000))
t.ok(t.buffer("demo_one"):find("Ahead", 1, true), t.buffer("demo_one"))
t.keys "M-x agents.list RET"
wait_for("the list", function() return current() == "agents" end)
t.keys "SPC z t"
shows "Create branch"
t.type "two"
t.keys "RET"
shows "Create worktree"
t.keys "RET"
wait_for("a second agent", function() return agents() == 2 end)
t.eq(git(parent .. "/demo_two", "rev-parse", "HEAD"), git(one, "rev-parse", "HEAD"), "from the agent's commit")

t.open(one .. "/a.txt")
t.keys "SPC z m"
wait_for("the status by its key", function() return current() == "demo_one" end)

kill_all()

local function hook(text)
  local path = dir .. "/.git/hooks/post-checkout"
  local f = assert(io.open(path, "wb"))
  f:write("#!/bin/sh\n" .. text)
  f:close()
  t.proc.run("chmod", "+x", path)
end
hook "echo no luck >&2\nexit 3\n"
t.open(file)
ask "hooked"
shows "Create worktree"
t.keys "RET"
says "The worktree is at "
t.eq(git(parent .. "/demo_hooked", "branch", "--show-current"), "hooked")
t.eq(agents(), 0)

hook "git -c user.name=t -c user.email=t@localhost commit -q --allow-empty -m Moved\n"
ask "moved"
shows "Create worktree"
t.keys "RET"
says " instead of "
t.eq(git(parent .. "/demo_moved", "log", "-1", "--format=%s"), "Moved")
t.eq(agents(), 0)
os.remove(dir .. "/.git/hooks/post-checkout")

t.lua(("ned.opt.project.trusted_dirs = { %q }"):format(parent))
local go, fail = parent .. "/go", parent .. "/fail"
local filter = t.file("slow-filter", ([[
touch "$0.ready"
while [ ! -e "%s" ]; do sleep 0.05; done
[ ! -e "%s" ] || exit 1
cat
]]):format(go, fail))
git(dir, "config", "filter.slow.smudge", 'sh "' .. filter .. '"')
git(dir, "config", "filter.slow.clean", "cat")
git(dir, "config", "filter.slow.required", "true")
local attributes = assert(io.open(dir .. "/.gitattributes", "w"))
attributes:write("*.slow filter=slow\n")
attributes:close()
local slow = assert(io.open(dir .. "/x.slow", "w"))
slow:write("x\n")
slow:close()
git(dir, "add", ".gitattributes", "x.slow")
git(dir, "commit", "-q", "-m", "Slow")
local function checking_out(branch, keys)
  os.remove(filter .. ".ready")
  ask(branch, keys)
  shows "Create worktree"
  t.keys "RET"
  wait_for("the checkout", function() return exists(filter .. ".ready") end)
  t.advance(300)
end

-- Git may leave the worktree registered if stopped before it can clean up.
checking_out "stopped"
shows "Creating worktree demo_stopped (C-g to cancel)"
t.keys "C-g"
says "worktree add stopped"
t.eq(git(dir, "rev-parse", "refs/heads/stopped"), git(dir, "rev-parse", "HEAD"))
local stopped = git(dir, "worktree", "list", "--porcelain"):match("worktree ([^\r\n]*/demo_stopped)\r?\n")
if stopped then
  t.eq(git(stopped, "branch", "--show-current"), "stopped")
  says("worktree add stopped. The worktree is at " .. stopped)
else
  says "worktree add stopped. Branch stopped exists now"
  t.ok(not exists(parent .. "/demo_stopped/a.txt"), "no worktree")
end
t.eq(agents(), 0)

local function touch(path) assert(io.open(path, "w")):close() end
local function let_go() touch(go) end

checking_out "failed"
touch(fail)
let_go()
says "smudge filter slow failed"
says "Branch failed exists now"
t.eq(agents(), 0)
os.remove(fail)

t.open(file)
os.remove(go)
checking_out "patient"
let_go()
wait_for("the agent shows", function() return current() == "demo_patient/claude" end)

os.remove(go)
checking_out("waiting", "M-x agents.new_worktree RET")
let_go()
wait_for("the agent shows", function() return current() == "demo_waiting/claude" end)

os.remove(go)
checking_out("typing", "M-x agents.new_worktree RET")
local typed = t.term.type("x")
if t.term.engine() == "ghostty" then t.eq(typed.bypassed, 1) end
let_go()
quiet_start("typing", 3)
t.eq(current(), "demo_waiting/claude")

t.open(file)
os.remove(go)
checking_out "later"
t.keys "M-x"
t.type "file"
let_go()
quiet_start("later", 4)
t.ok(t.lua "return ned.picker.session() ~= nil", "the prompt stays")
t.keys "C-g"
t.eq(visiting(), same(file))

os.remove(go)
checking_out "prefix"
t.keys "SPC"
let_go()
quiet_start("prefix", 5)
t.eq(visiting(), same(file))
t.keys "z ."
wait_for("the sequence goes on", function() return current() == "agents" end)
kill_all()

t.open(file)
t.lua "ned.opt.git.worktree_space = true"
ask "spaced"
shows "Create worktree"
t.keys "RET"
wait_for("the agent shows", function() return current() == "demo_spaced/claude" end)
t.eq(t.lua "return ned.space.current().name", "spaced")

t.lua [[ ned.space.switch "main" ]]
t.open(file)
os.remove(go)
checking_out "parked"
t.keys "M-x"
let_go()
quiet_start("parked", 2)
t.keys "C-g"
t.eq(t.lua "return ned.space.current().name", "main")
t.eq(visiting(), same(file))
t.lua [[ ned.space.switch "parked" ]]
t.eq(current(), "demo_parked/claude")
t.lua [[ ned.space.switch "main" ]]
t.eq(visiting(), same(file))
kill_all()

t.lua "ned.opt.git.worktree_space = false"
t.lua(("ned.opt.agents.program = %q"):format(t.command_line(t.script("exit 7", "exit 7"))))
t.open(file)
ask "short"
shows "Create worktree"
t.keys "RET"
says "demo_short/claude: exited with code 7"
t.ok(not t.buffer("Messages"):find(" on branch short", 1, true), t.buffer("Messages"))

t.lua "ned.opt.agents.program = 'no-such-agent'"
t.open(file)
ask "absent"
shows "Create worktree"
t.keys "RET"
wait_for("the worktree", function() return exists(parent .. "/demo_absent/a.txt") end)
says "demo_absent/claude: could not start"
says "demo_absent/ on branch absent"
t.expect_messages "The worktree is at .*demo_absent/ on branch absent"
t.eq(git(parent .. "/demo_absent", "branch", "--show-current"), "absent")
t.eq(agents(), 0)
