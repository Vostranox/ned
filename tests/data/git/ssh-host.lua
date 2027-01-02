-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- A repository on a host reached by ssh: a stub ssh runs the host's commands here, so only ned sees the connection's
-- prefix. The stub notes the commands that name this machine's `ned-edit`. Returns nil where a remote name cannot be used.

local t = ned.test
t.scheme "ned-adv360"
t.lua [[ ned.opt.prompt.layout = "list" ]]
if not t.ssh_runs("/ssh:testhost:/repo") then return nil end
local dir = t.file("repo/README", "base\n"):match("^(.*)/README$")

local function git(...)
  local out = t.git.git(dir, ...)
  t.eq(out.code, 0, out.stderr)
  return (out.stdout:gsub("%s+$", ""))
end
git("init", "-q", "-b", "main")
git("add", ".")
git("commit", "-qm", "Base")
t.file("repo/README", "second\n")
git("commit", "-qam", "Second")

local ssh = t.file("bin/ssh", [[#!/bin/sh
while [ $# -gt 0 ]; do
  case $1 in
    -O) exit 0 ;;
    --) shift; break ;;
    *) shift ;;
  esac
done
test "$1" = testhost || exit 1
# Match the helper, including at end of command, but allow a checkout named ned-editor.
case "$2 " in *ned-edit[![:alnum:]_-]*) echo "$2" >> "${0%/*}/helper" ;; esac
exec /bin/sh -c "$2"
]])
t.proc.script(ssh)
local bin = ssh:match("^(.*)/ssh$")
t.lua(("ned.env.set('PATH', %q .. ':/usr/bin:/bin')"):format(bin))

local function wait(check, why)
  for _ = 1, 400 do
    t.settle()
    if check() then return end
    t.proc.run("sleep", "0.02")
  end
  error(why .. "\n" .. t.screen() .. "\n" .. (t.buffer("Messages") or ""))
end

local function command(name)
  t.keys "M-x"
  t.type(name)
  t.keys "RET"
end

local host = "/ssh:testhost:" .. dir

-- Git's edit session starts after the file loads. Its rebase todo stays read-only.
local function visits(path)
  wait(function()
    if t.lua("return ned.buffer.current().path") ~= host .. "/" .. path then return false end
    if not path:match("^%.git/") then return not t.lua("return ned.buffer.current().read_only") end
    return t.lua [[
      for _, mode in ipairs(ned.buffer.current().minors) do
        if mode == "opened-by-program" then return true end
      end
      return false
    ]]
  end, "visits " .. path)
end

local function status()
  t.keys "C-x g"
  wait(function() return t.lua "return ned.buffer.current().mode" == "git-status" end, "remote status")
  t.ok(t.git.wait(20000))
end

local function answer(prompt, text)
  wait(function() return t.screen():find(prompt, 1, true) end, prompt)
  t.type(text)
  t.keys "RET"
end

-- The commands the host ran that named this machine's helper.
local function helper()
  local f = io.open(bin .. "/helper", "rb")
  local text = f and f:read("a") or ""
  if f then
    f:close()
  end
  return text
end

return {
  dir = dir, host = host, git = git, wait = wait, command = command, visits = visits, helper = helper,
  status = status, answer = answer,
}
