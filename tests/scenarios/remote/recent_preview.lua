-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Previewing a recent remote file must never contact its host.
-- ext: proc

local t = ned.test
t.area_keys()
if not t.ssh_runs("/ssh:testhost:/srv/notes.txt") then
  return
end
local ok, err = t.config [[
  ned.keymap.set("global", "C-o", "file.recent")
  ned.opt.project.root_markers = { ".project", ".ned" }
]]
t.ok(ok, err)

local file = t.file("host/srv/alpha.txt", "alpha\n")
local dir = file:match("^(.*)/alpha%.txt$")
local state = t.file("ssh/state/.keep", ""):match("^(.*)/%.keep$")
local log = state .. "/../runs.log"
local ssh = t.file("bin/ssh", [==[#!/bin/sh
ctl=
while [ $# -gt 0 ]; do
  case $1 in
    -o|-J|-p|-l) shift 2 ;;
    -O) ctl=$2; shift 2 ;;
    --) shift; break ;;
    *) shift ;;
  esac
done
host=$1; shift
if [ -e "${FAKE_SSH_STATE:?}/refuse" ]; then echo "refused $host" >> "$FAKE_SSH_LOG"; exit 255; fi
master=$FAKE_SSH_STATE/${host:?}
if [ -n "$ctl" ]; then echo "$ctl $host" >> "$FAKE_SSH_LOG"; rm -f -- "$master"; exit 0; fi
if [ -e "$master" ]; then echo "mux $host" >> "$FAKE_SSH_LOG"; else echo "open $host" >> "$FAKE_SSH_LOG"; : > "$master"; fi
exec /bin/sh -c "$1"
]==])
t.eq(t.proc.run("chmod", "+x", ssh).code, 0)
local bin = ssh:match("^(.*)/ssh$")
t.lua(([[
  ned.env.set("PATH", %q .. ":/usr/bin:/bin")
  ned.env.set("FAKE_SSH_LOG", %q)
  ned.env.set("FAKE_SSH_STATE", %q)
]]):format(bin, log, state))

local remote = "/ssh:testhost:" .. dir .. "/alpha.txt"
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
local function refused()
  local out = t.proc.run("cat", log).stdout
  return select(2, out:gsub("refused testhost\n", ""))
end

t.open(remote)
wait_for(function()
  return t.buffer "alpha.txt" == "alpha\n"
end, "the host's file")
t.lua [[ ned.spawn(function() ned.buffer.current():kill() end) ]]
t.settle()
-- On macOS a late repository lookup could be mistaken for a connection from the preview.
local function runs()
  return #t.proc.run("cat", log).stdout
end
local quiet, last = 0, runs()
for _ = 1, 500 do
  t.settle()
  t.proc.run("sleep", "0.02")
  local now = runs()
  quiet = now == last and quiet + 1 or 0
  last = now
  if quiet >= 50 then
    break
  end
end
t.ok(quiet >= 50, "the host's runs end")
t.eq(t.proc.run("touch", state .. "/refuse").code, 0)

t.lua [[
  ned.opt.prompt.layout = "float"
  ned.opt.picker.preview = "right"
]]
t.keys "C-o"
t.advance(300)
t.settle()
t.ok(t.buffer("picker"):find("alpha.txt", 1, true), "the remote file stays listed:\n" .. t.buffer("picker"))
t.eq(t.buffer("picker-preview"), "Remote file", "its preview runs nothing on the host")
t.eq(refused(), 0, "no connection was tried")
t.ok(not t.screen():find("assword", 1, true), "no password asked:\n" .. t.screen())
t.keys "C-g"
