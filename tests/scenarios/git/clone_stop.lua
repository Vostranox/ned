-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox
-- ext: git, proc
-- Stopping a clone reports any module lock left in its partial checkout.

local t = ned.test
t.scheme "ned-adv360"
local file = t.file("outside/readme", "outside\n")
local ssh = t.file("held-ssh", [[
echo waiting-for-clone >&2
touch "$0.ready"
exec sleep 60
]])
t.lua(('ned.env.set("GIT_SSH_COMMAND", %q); ned.env.set("GIT_SSH_VARIANT", "simple")'):format('sh "' .. ssh .. '"'))
t.lua [[
  ned.keymap.set("git-command-log", "k", false)
  ned.keymap.set("git-command-log", "X", ned.cmd.git.process_kill)
]]
local function wait_for(check)
  for _ = 1, 150 do
    t.settle()
    if check() then return end
    t.proc.run("sleep", "0.05")
  end
  error(t.screen())
end
local function command(name)
  t.keys "M-x"
  t.type(name)
  t.keys "RET"
  t.settle()
end
local function start(source, dest, marker)
  t.open(file)
  command("git.clone_regular")
  t.keys "u"
  t.settle()
  t.type(source)
  t.keys "RET"
  t.settle()
  t.type(dest)
  t.keys "RET"
  wait_for(function() return t.screen():find("pushDefault", 1, true) end)
  t.keys "n"
  wait_for(function()
    local f = io.open(marker .. ".ready")
    if f then f:close(); return true end
  end)
  t.advance(300)
  command("git.process_buffer")
end
local function stop()
  t.keys "X"
  wait_for(function() return t.screen():find("Kill git clone", 1, true) end)
  t.keys "y"
end
start("ssh://slow.invalid/repo", "checkout", ssh)
local function log() return t.buffer("process: clone") or "" end
wait_for(function() return log():find("waiting-for-clone", 1, true) end)
t.advance(31000)
wait_for(function() return log():find("X stops it", 1, true) end)
stop()
wait_for(function() return log():find("clone stopped", 1, true) end)

local wrapper = t.file("partial-clone", [[
case " $* " in
  *" clone "*)
    for dest do :; done
    git init -q "$dest" || exit 1
    mkdir -p "$dest/.git/modules/library"
    touch "$dest/.git/modules/library/index.lock" "$0.ready"
    echo "destination-ready $*" >&2
    sleep 60
    exit 1 ;;
esac
]])
t.lua(("ned.opt.git.program = %q"):format(t.proc.script(wrapper, "before_git")))
start("gl:team/editor.git", "partial", wrapper)
local function current_log() return t.buffer(t.lua("return ned.buffer.current().name")) or "" end
wait_for(function() return current_log():find("destination-ready", 1, true) end)
t.ok(current_log():find("git@gitlab.com:team/editor.git ", 1, true), "expand the host and keep one .git suffix")
stop()
wait_for(function()
  return current_log():gsub("\\", "/"):find("partial/.git/modules/library/index.lock", 1, true)
end)
