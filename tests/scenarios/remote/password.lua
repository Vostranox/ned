-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Cancelling an SSH password prompt stops the connection and suppresses follow-up prompts until retry.
-- ext: api, proc

local t = ned.test
t.area_keys()
if not t.ssh_runs("/ssh:testhost:/srv/notes.txt") then
  return
end

local dir = t.file("host/srv/notes.txt", "notes\n"):match("^(.*)/notes%.txt$")
local state = t.file("ssh/state/.keep", ""):match("^(.*)/%.keep$")
local log = state .. "/../runs.log"
local ssh = t.file("bin/ssh", [==[#!/bin/sh
batch=no; ctl=; user=
while [ $# -gt 0 ]; do
  case $1 in
    -o) [ "$2" = BatchMode=yes ] && batch=yes; shift 2 ;;
    -O) ctl=$2; shift 2 ;;
    -l) user=$2; shift 2 ;;
    -J|-p) shift 2 ;;
    --) shift; break ;;
    *) shift ;;
  esac
done
host=$1; shift
user=${user:-$(id -un)}
master=${FAKE_SSH_STATE:?}/${host:?}
if [ -n "$ctl" ]; then rm -f -- "$master"; exit 0; fi
if [ -e "$master" ]; then :
elif [ $batch = yes ]; then echo "Permission denied (publickey,password)." >&2; exit 255
else
  n=0; ok=
  while [ $n -lt 3 ]; do
    n=$((n+1)); echo "ask $host" >> "$FAKE_SSH_LOG"
    pw=$("$SSH_ASKPASS" "$user@$host's password: " </dev/null) || pw=
    if [ "$pw" = "$FAKE_SSH_PASSWORD" ]; then ok=1; break; fi
    echo "Permission denied, please try again." >&2
  done
  [ -n "$ok" ] || { echo "$user@$host: Permission denied (publickey,password)." >&2; exit 255; }
  echo "open $host" >> "$FAKE_SSH_LOG"; : > "$master"
fi
exec /bin/sh -c "$1"
]==])
t.eq(t.proc.run("chmod", "+x", ssh).code, 0)
local bin = ssh:match("^(.*)/ssh$")
t.lua(([[
  ned.env.set("PATH", %q .. ":/usr/bin:/bin")
  ned.env.set("FAKE_SSH_LOG", %q)
  ned.env.set("FAKE_SSH_STATE", %q)
  ned.env.set("FAKE_SSH_PASSWORD", "hunter2")
]]):format(bin, log, state))
t.api.start()
t.resize(160, 24)

local me = t.proc.run("id", "-un").stdout:gsub("%s+$", "")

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

local function messages()
  return t.buffer "Messages" or ""
end

local function asked()
  local out = t.proc.run("cat", log).stdout
  return select(2, out:gsub("ask testhost\n", ""))
end

local function shown()
  return t.lua [[ local b = ned.view.current().buffer return b:text(0, b:len()) ]]
end

local host = "/ssh:testhost:" .. dir
t.lua(([[ ned.dir.open(%q) ]]):format(host))
local prompt = me .. "@testhost's password"
t.settle()
t.ok(t.api.wait_screen(prompt, 20000), "the prompt names the user and the host\n" .. t.screen())

t.keys "C-g"
wait_for(function()
  return messages():find("testhost: not connected: the question was not answered", 1, true) ~= nil
end, "the cancelled connecting\n" .. messages())
t.proc.run("sleep", "0.3")
t.settle()
t.ok(not t.screen():find("'s password", 1, true), "no prompt comes back\n" .. t.screen())
t.eq(asked(), 1, "asked once")
t.eq(select(2, messages():gsub("Connecting to testhost…", "")), 1, "connecting once\n" .. messages())

t.proc.run("sleep", "2.1")
t.lua(([[ ned.dir.open(%q) ]]):format("/ssh:testhost:" .. dir:match("^(.*)/srv$")))
t.settle()
t.ok(t.api.wait_screen(prompt, 20000), "asked again\n" .. t.screen())
t.type "hunter2"
t.keys "RET"
wait_for(function()
  return shown():find(" srv", 1, true) ~= nil
end, "the host's listing")
t.eq(asked(), 2, "asked once more")

t.lua(([[ ned.dir.open(%q) ]]):format("/ssh:guest@otherhost:" .. dir))
t.settle()
t.ok(t.api.wait_screen("guest@otherhost's password", 20000), t.screen())
t.keys "C-g"
wait_for(function()
  return messages():find("guest@otherhost: not connected", 1, true) ~= nil
end, "the cancelled connecting to otherhost\n" .. messages())
