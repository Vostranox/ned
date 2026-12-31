-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Commands on remote files use the host's shell and path names.
-- ext: proc

local t = ned.test
t.area_keys()
if not t.ssh_runs("/ssh:testhost:/srv/notes.txt") then
  return
end

local name = "a'; touch ran #"
local dir = t.file("host/srv/" .. name, "one\ntwo\n"):match("^(.*)/[^/]*$")
t.file("host/" .. name, "different file\n")
local state = t.file("ssh/state/.keep", ""):match("^(.*)/%.keep$")
local ssh = t.file("bin/ssh", [==[#!/bin/sh
while [ $# -gt 0 ]; do
  case $1 in
    -o|-J|-p|-l) shift 2 ;;
    -O) exit 0 ;;
    --) shift; break ;;
    *) shift ;;
  esac
done
exec /bin/sh -c "$2"
]==])
t.eq(t.proc.run("chmod", "+x", ssh).code, 0)
t.lua(([[
  ned.env.set("PATH", %q .. ":/usr/bin:/bin")
  ned.env.set("HOME", %q)
  ned.opt.shell.program = "/usr/bin/fish"
]]):format(ssh:match("^(.*)/ssh$"), state))

local function shown()
  return t.lua [[ local b = ned.view.current().buffer return b:text(0, b:len()) ]]
end

local function wait_for(ready, what)
  for _ = 1, 500 do
    t.settle()
    if ready() then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  error("timed out waiting for " .. what .. "\n" .. t.screen())
end

local function ran()
  return t.proc.run("test", "-e", dir .. "/ran").code == 0
    or t.proc.run("test", "-e", dir .. "/../ran").code == 0
end

t.lua(([[ ned.dir.open(%q) ]]):format("/ssh:testhost:" .. dir))
local function to_the_file()
  wait_for(function() return shown():find(name, 1, true) end, "the host's listing")
  t.lua(("ned.view.current():set_selections({ %d })"):format(shown():find(name, 1, true)))
end

to_the_file()
t.keys "M-x"
t.type "dir.shell_command"
t.keys "RET"
t.type "wc -l"
t.keys "RET"
wait_for(function()
  return (t.buffer("Shell Command Output") or ""):find("2 " .. name, 1, true)
end, "the lines of the file")
t.ok(not ran(), "dir.shell_command ran a part of the name")

t.lua(([[ ned.dir.open(%q) ]]):format("/ssh:testhost:" .. dir))
to_the_file()
t.keys "M-x"
t.type "act.shell_command"
t.keys "RET"
t.type "cd .. && grep -qx two"
t.keys "RET"
wait_for(function() return (t.echo() or ""):find("#': done", 1, true) end, "the command's end")
t.ok(not ran(), "act.shell_command ran a part of the name")
