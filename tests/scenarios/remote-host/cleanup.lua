-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- TRAMP-style connection cleanup leaves local projects alone and reconnects on the next remote visit.
-- ext: api, proc, pointer

local t = ned.test
t.area_keys()
if not t.ssh_runs("/ssh:testhost:/srv/notes.txt") then
  return
end

local secret = t.file("host/etc/secret.conf", "key = 42\n")
local dir = secret:match("^(.*)/secret%.conf$")
local state = t.file("ssh/state/.keep", ""):match("^(.*)/%.keep$")
local log = state .. "/../runs.log"
local ssh = t.file("bin/ssh", [==[#!/bin/sh
batch=no; ctl=
while [ $# -gt 0 ]; do
  case $1 in
    -o) case $2 in BatchMode=yes) batch=yes ;; ControlPath=*) socket=${2##*/} ;; esac; shift 2 ;;
    -O) ctl=$2; shift 2 ;;
    -J|-p|-l) shift 2 ;;
    --) shift; break ;;
    *) shift ;;
  esac
done
host=$1; shift
master=${FAKE_SSH_STATE:?}/${socket:?}
if [ -n "$ctl" ]; then echo "$ctl $host" >> "$FAKE_SSH_LOG"; rm -f -- "$master"; exit 0; fi
if [ -e "$master" ]; then echo "mux $host" >> "$FAKE_SSH_LOG"
elif [ $batch = yes ]; then
  echo "refused $host" >> "$FAKE_SSH_LOG"; echo "Permission denied (publickey,password)." >&2; exit 255
else
  pw=$("$SSH_ASKPASS" "$host's password: " </dev/null) || exit 255
  [ "$pw" = "$FAKE_SSH_PASSWORD" ] || { echo "Permission denied, please try again." >&2; exit 255; }
  echo "open $host" >> "$FAKE_SSH_LOG"; : > "$master"
fi
echo "Welcome to $host"
exec /bin/sh -c "$1"
]==])
local sudo = t.file("bin/sudo", [==[#!/bin/sh
echo "sudo $*" >> "$FAKE_SSH_LOG"
while [ $# -gt 0 ]; do case $1 in --) shift; break ;; -u) shift 2 ;; *) shift ;; esac; done
exec "$@"
]==])
t.eq(t.proc.run("chmod", "+x", ssh, sudo).code, 0)
local bin = ssh:match("^(.*)/ssh$")
t.lua(([[
  ned.env.set("PATH", %q .. ":/usr/bin:/bin")
  ned.env.set("FAKE_SSH_LOG", %q)
  ned.env.set("FAKE_SSH_STATE", %q)
  ned.env.set("FAKE_SSH_PASSWORD", "hunter2")
]]):format(bin, log, state))
t.api.start()

local host = "/ssh:testhost:" .. dir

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

local function runs(kind)
  local out = t.proc.run("cat", log).stdout
  return select(2, out:gsub(kind .. " testhost\n", ""))
end

local function password()
  t.settle()
  t.ok(t.api.wait_screen("testhost's password", 20000), "the password is asked\n" .. t.screen())
  t.type "hunter2"
  t.keys "RET"
end

local function shown()
  return t.lua [[ local b = ned.view.current().buffer return b:text(0, b:len()) ]]
end

local here = t.file("local/p/.project", ""):match("^(.*)/%.project$")
t.lua(([[ ned.spawn(function() ned.project.find_root(%q) end) ]]):format(here))
local function local_root()
  return t.lua(("return ned.project.root(%q)"):format(here))
end
wait_for(function()
  return local_root() == here
end, "this machine's project root")

t.lua(([[ ned.dir.open(%q) ]]):format(host))
password()
wait_for(function()
  return shown():find(" secret.conf\n", 1, true) ~= nil
end, "the host's listing")
t.eq(runs "open", 1, "one connection")

t.keys "M-x"
t.type "remote.cleanup"
t.keys "RET"
wait_for(function()
  return messages():find("Closed the connection to testhost", 1, true) ~= nil
end, "the connection closed")
t.eq(runs "stop", 1, "the idle master stopped accepting connections")
t.eq(local_root(), here, "this machine's project root is still known")
t.ok(shown():find(" secret.conf\n", 1, true), "the listing keeps its text")

local root = "/ssh:testhost|sudo:testhost:" .. dir
t.lua(([[ ned.dir.open(%q) ]]):format(root))
password()
wait_for(function()
  return shown():find(" secret.conf\n", 1, true) ~= nil and t.lua("return ned.buffer.current().dir"):find("sudo:", 1, true) ~= nil
end, "the listing as root")
t.eq(runs "open", 2, "connected again")
t.ok(t.proc.run("cat", log).stdout:find("sudo -n -H -u root -- /bin/sh -c", 1, true), "through sudo")
t.resize(200, 24)
local bar = t.lua "return ned.modeline.format()" or ""
t.ok(bar:find("sudo:testhost", 1, true), "the bar names the root hop: " .. bar)
t.resize(80, 24)

local at = shown():find(" secret.conf\n", 1, true)
t.lua(("ned.view.current():set_selections({ %d })"):format(at))
t.keys "RET"
wait_for(function()
  return t.buffer "secret.conf" == "key = 42\n"
end, "the file read as root")
t.eq(t.lua "return ned.buffer.current().path", root .. "/secret.conf")
t.eq(runs "open", 2, "no new connection for the file")
