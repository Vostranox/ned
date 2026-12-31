-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- ext: git, watch
-- Git jobs show progress, accept cancellation and release their running indicators when done.
local t = ned.test
t.scheme "ned-adv360"
local dir = t.git.fixture("demo")

local function git(...)
  local out = t.git.git(dir, ...)
  t.eq(out.code, 0, out.stderr)
  return out.stdout
end
local function exists(path)
  local file = io.open(dir .. "/" .. path, "rb")
  if file then file:close() end
  return file ~= nil
end
local function row_at(line)
  return ("\n" .. t.buffer("demo")):find("\n" .. line .. "\n", 1, true)
end
local function go(line)
  local at = assert(row_at(line), line)
  t.lua(("ned.view.current():set_selections({%d})"):format(at - 1))
end

git("config", "alias.held", [[!f() {
  : > .git/started
  for attempt in $(seq 1 300); do
    test -f .git/release && return 0
    sleep 0.1
  done
  return 1
}; f]])
local repo = t.git.open(dir)
local function wait_for(check, why)
  for _ = 1, 100 do
    t.advance(50)
    if check() then return end
    t.git.wait_idle(repo, 50)
  end
  error(why .. "\n" .. t.screen())
end
local function ask_to_stop(args)
  local label = "git " .. args
  -- A concurrent refresh can put another job at point or open the job picker.
  wait_for(function()
    if t.lua("return ned.buffer.current().name") ~= "process: demo" then return end
    local at = t.buffer("process: demo"):find("run " .. label, 1, true)
    if not at then return end
    t.lua(("ned.view.current():set_selections({%d})"):format(at - 1))
    return true
  end, "running entry for " .. label)
  t.keys "X"
  wait_for(function()
    local question = t.lua("return ned.buffer.current():text()")
    return question:match("^Kill git %-C ") and question:find(" " .. args .. "? (y or n)", 1, true)
  end, "stop confirmation for " .. label)
end
t.open(dir .. "/src/lib.rs")
t.ok(t.git.wait(20000))
t.keys "SPC m f b"
wait_for(function() return t.lua("return ned.buffer.current().read_only") end, "blame opened")
t.ok(t.git.wait(20000))
t.open(dir .. "/a.txt")
t.keys "M-x git.status_dwim RET"
t.ok(t.git.wait(20000))
t.keys "M-2"
t.ok(t.git.wait(20000))
t.lua [[
  ned.keymap.set("git-status", "$", false)
  ned.keymap.set("git-status", "W", ned.cmd.git.process_buffer)
  ned.keymap.set("git-command-log", "k", false)
  ned.keymap.set("git-command-log", "X", ned.cmd.git.process_kill)
]]
local function start_alias(args)
  t.keys ":"
  t.settle()
  t.type("held" .. (args or ""))
  t.keys "RET"
  wait_for(function() return exists(".git/started") end, "alias started")
  t.advance(250)
end
start_alias()
local function mode_line()
  return t.screen():match("\n([^\n]*)\n[^\n]*\n?$") or ""
end
t.ok(mode_line():find("git held", 1, true), mode_line())
t.lua [[ ned.window.current():set_buffer(ned.buffer.get("lib.rs")) ]]
t.advance(0)
t.ok(mode_line():find("git held", 1, true), mode_line())
local path = dir .. "/src/lib.rs"
t.ok(t.ext("watch", "wait_idle"))
t.file(path, "fn reloaded() {}\n")
t.ext("watch", "inject", path, "modified")
t.ok(t.ext("watch", "wait_idle"))
wait_for(function() return t.buffer("lib.rs") == "fn reloaded() {}\n" end, "file reloaded during blame")
t.ok(mode_line():find("git held", 1, true), mode_line())
t.keys "q"
t.ok(not mode_line():find("git held", 1, true), "leaving blame restores the file's mode line")
t.ok(mode_line():find("↻", 1, true), mode_line())
t.lua [[ ned.window.current():set_buffer(ned.buffer.get("demo")) ]]
t.advance(0)

go("modified   a.txt")
t.keys "s"
t.eq(t.echo(), "git is busy: git held (W to watch, X there to stop)")
local staged = git("diff", "--cached", "--name-only")
t.eq(staged, "b.py\n")
local during = assert(io.open(dir .. "/during.txt", "w"))
during:write("changed during a slow command\n")
during:close()
t.keys "g"
wait_for(function() return row_at("during.txt") end, "refresh alongside a slow command")

go("new.txt")
t.keys "RET"
wait_for(function() return t.lua("return ned.buffer.current().name") == "new.txt" end, "visited working file")
t.keys "M-x"
t.type "git.run_git"
t.keys "RET"
wait_for(function() return t.screen():find("Git subcommand", 1, true) end, "command prompt")
t.type "config test.queued yes"
t.keys "RET"
t.advance(300)
wait_for(function()
  return (t.buffer("Messages") or ""):find("Queued git config", 1, true)
end, "queue notice")
t.keys "M-x git.status_dwim RET"
wait_for(function() return t.lua("return ned.buffer.current().name") == "demo" end, "returned to status")
t.keys "W"
wait_for(function() return t.lua("return ned.buffer.current().name") == "process: demo" end, "process buffer")
wait_for(function()
  return (t.buffer("process: demo") or ""):match("queued git [^\n]*config test%.queued yes")
end, "queued command")
t.keys "X"
wait_for(function() return t.screen():find("Kill git config test.queued yes", 1, true) end, "stop queued write")
t.keys "y"
wait_for(function() return (t.buffer("process: demo") or ""):find("config stopped", 1, true) end, "queue cancelled")
local stopped = assert(t.buffer("process: demo"):find("config stopped", 1, true))
t.lua(("ned.view.current():set_selections({%d})"):format(stopped - 1))
t.keys "C-w"
t.ok(t.lua [[return ned.kill.get():find("config stopped", 1, true) ~= nil]], "copy the visible job")
t.keys "X"
wait_for(function() return t.echo() == "That command ended" end, "stopping this job leaves the live alias alone")
t.keys "q"
wait_for(function() return t.lua("return ned.buffer.current().name") == "demo" end, "returned after cancel")
go("new.txt")
t.keys "k"
t.ok(t.screen():find('Delete "new.txt"?', 1, true), t.screen())
t.keys "n"
t.ok(exists("new.txt"), "declining kept the file")
t.keys "k"
t.keys "y"
wait_for(function() return not exists("new.txt") and not row_at("new.txt") end, "file removed during git")
go("tmpdir/")
t.keys "k"
wait_for(function() return t.screen():find("Delete 2 files?", 1, true) end, "directory confirmation")
t.keys "y"
wait_for(function() return not exists("tmpdir/one") and not row_at("tmpdir/") end, "directory removed during git")
t.ok(not exists("tmpdir/two"))
t.ok(mode_line():find("git held", 1, true), mode_line())

t.keys "W"
wait_for(function() return (t.buffer("process: demo") or ""):match("run git [^\n]*held") end, "running entry")
t.advance(31000)
wait_for(function()
  return (t.buffer("process: demo") or ""):find("git may be waiting for input: held (X stops it)", 1, true)
end, "a silent command names the remapped stop key")
ask_to_stop("held")
t.keys "n"
t.settle()
assert(io.open(dir .. "/.git/release", "w")):close()
t.ok(t.git.wait(20000), "alias and status settled")
t.ok((t.buffer("process: demo") or ""):match("  0 git [^\n]*held"), "alias exited successfully")
t.keys "q"
t.ok(t.git.wait(20000))
t.ok(not mode_line():find("git held", 1, true), mode_line())
t.eq(git("diff", "--cached", "--name-only"), staged, "the refused stage was never queued")
t.eq(t.git.git(dir, "config", "--get", "test.queued").code, 1, "the queued command never ran")
go("modified   a.txt")
t.keys "s"
t.ok(t.git.wait(20000))
t.eq(git("diff", "--cached", "--name-only"), "a.txt\nb.py\n")

assert(os.remove(dir .. "/.git/started"))
assert(os.remove(dir .. "/.git/release"))
local args = "held https://host/repo \\[git.status]"
local label = "git " .. args
start_alias([[ https://user:password@host/repo '\[git.status]']])
t.ok(mode_line():find(label, 1, true), mode_line())
local messages = t.buffer("Messages") or ""
t.ok(messages:find("Running " .. label, 1, true), messages)
t.ok(not messages:find("password", 1, true), messages)
t.keys "S"
t.eq(t.echo(), "git is busy: " .. label .. " (W to watch, X there to stop)")
t.keys "W"
ask_to_stop(args)
t.keys "y"
t.ok(t.git.wait(10000), "stop ended the alias before its deadline")
t.ok(not (t.buffer("process: demo") or ""):match("run git [^\n]*held"), "no running process entry")
t.ok(not t.buffer("process: demo"):find("password", 1, true), "no credentials in the completed heading")
t.keys "q"
t.ok(t.git.wait(20000))
t.ok(not mode_line():find("git held", 1, true), mode_line())

local changed = assert(io.open(dir .. "/changed.txt", "w"))
changed:write("keep this file\n")
changed:close()
t.keys "g"
t.ok(t.git.wait(20000))
go("changed.txt")
t.keys "k"
wait_for(function() return t.screen():find('Delete "changed.txt"?', 1, true) end, "delete confirmation")
git("add", "changed.txt")
t.keys "y"
wait_for(function() return (t.echo() or ""):find("changed.txt is now tracked", 1, true) end, "changed index reported")
t.ok(exists("changed.txt"), "the newly tracked file survived")
t.ok(git("diff", "--cached", "--name-only"):find("changed.txt", 1, true))

t.keys "M-x"
t.type "git.request_pull"
t.keys "RET"
t.ok(t.git.wait(20000))
for _, answer in ipairs({ "origin", "v1.0", "HEAD" }) do
  t.type(answer)
  t.keys "RET"
  t.ok(t.git.wait(20000))
end
t.eq(t.lua("return ned.buffer.current().name"), "request-pull: demo")
t.keys "C-x o"
t.settle()
assert(os.remove(dir .. "/.git/started"))
start_alias()
t.keys "C-x o"
t.settle()
t.ok(mode_line():find("git held", 1, true), mode_line())
local request = dir:gsub("\\", "/"):gsub("demo$", "request.txt")
t.keys "C-x C-w C-a C-k"
t.type(request)
t.keys "RET"
wait_for(function() return exists("../request.txt") and t.buffer("request.txt") end, "saved outside the worktree")
t.ok(mode_line():find("git held", 1, true), t.screen())
assert(io.open(dir .. "/.git/release", "w")):close()
t.ok(t.git.wait(20000))
t.eq(t.lua("return ned.buffer.current().name"), "request.txt")
t.ok(not mode_line():find("git held", 1, true), mode_line())
t.ok(not mode_line():find("\226[\160-\163]."), mode_line())
