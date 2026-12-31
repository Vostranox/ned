-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- TRAMP-style SSH paths share a connection and reconnect after the master exits.
-- ext: api, proc

local t = ned.test
t.area_keys()
if not t.ssh_runs("/ssh:testhost:/srv/notes.txt") then
  return
end

local motd = t.file("host/etc/motd.conf", "greeting = hi\n")
local dir = motd:match("^(.*)/motd%.conf$")
t.file("host/etc/notes.txt", "notes\n")
local state = t.file("ssh/state/.keep", ""):match("^(.*)/%.keep$")
local log = state .. "/../runs.log"
local ssh = t.file("bin/ssh", [==[#!/bin/sh
batch=no; ctl=
while [ $# -gt 0 ]; do
  case $1 in
    -o) [ "$2" = BatchMode=yes ] && batch=yes; shift 2 ;;
    -O) ctl=$2; shift 2 ;;
    -J|-p|-l) shift 2 ;;
    --) shift; break ;;
    *) shift ;;
  esac
done
host=$1; shift
master=${FAKE_SSH_STATE:?}/${host:?}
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
t.eq(t.proc.run("chmod", "+x", ssh).code, 0)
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
  t.ok(not t.screen():find("hunter2", 1, true), "the password is masked")
  t.keys "RET"
end

local function bar()
  return t.lua "return ned.modeline.format()" or ""
end

local function shown()
  return t.lua [[ local b = ned.view.current().buffer return b:text(0, b:len()) ]]
end

t.resize(160, 24)
t.lua(([[ ned.dir.open(%q) ]]):format(host))
password()
wait_for(function()
  local text = shown()
  return text:find(" motd.conf\n", 1, true) and text:find(" notes.txt", 1, true)
end, "the host's listing")
t.ok(messages():find("Connected to testhost", 1, true), messages())
t.ok(bar():find("@testhost", 1, true), "the bar names the host: " .. bar())

local at = shown():find(" motd.conf\n", 1, true)
t.lua(("ned.view.current():set_selections({ %d })"):format(at))
t.keys "RET"
wait_for(function()
  return t.buffer "motd.conf" == "greeting = hi\n"
end, "the host's file")
t.eq(t.lua "return ned.buffer.current().path", host .. "/motd.conf", "the buffer visits the remote name")
t.ok(bar():find("@testhost", 1, true), bar())

t.keys "M->"
t.type "level = 2\n"
t.keys "C-x C-s"
wait_for(function()
  return messages():find("Wrote " .. host .. "/motd.conf", 1, true) ~= nil
end, "the save")
t.eq(t.proc.run("cat", motd).stdout, "greeting = hi\nlevel = 2\n", "saved on the host")
t.ok(not t.lua "return ned.buffer.current().modified", "the buffer is saved")

t.keys "M-x"
t.type "file.sudo_edit"
t.keys "RET"
wait_for(function()
  return messages():find("is on another host: root here cannot write it", 1, true) ~= nil
end, "the refusal of root here")

t.keys "C-x C-f"
t.type "new.txt"
t.keys "RET"
wait_for(function()
  return t.lua [[ local b = ned.buffer.current() return b.name == "new.txt" and not b.read_only ]]
end, "the new file's buffer")
t.type "fresh\n"
t.keys "C-x C-s"
wait_for(function()
  return t.proc.run("cat", dir .. "/new.txt").stdout == "fresh\n"
end, "the new file on the host")
t.eq(runs "open", 1, "one connection for all of it")
t.ok(runs "mux" > 5, "every access went through it")

t.proc.run("rm", "-f", state .. "/testhost")
t.keys "M->"
t.type "again\n"
t.keys "C-x C-s"
password()
wait_for(function()
  return t.proc.run("cat", dir .. "/new.txt").stdout == "fresh\nagain\n"
end, "the save after the connection opened again")
t.ok(messages():find("Lost the connection to testhost; connecting again", 1, true), messages())
t.eq(runs "open", 2, "opened once more")
t.ok(not messages():find("hunter2", 1, true), "the password is never logged")

-- The project watch cannot see a host write. Close the buffer as soon as the save returns.
t.file("host/etc/code/.project", "")
t.file("host/etc/code/main.rs", "fn caller() {}\n")
t.file("host/etc/code/lib.rs", "fn old_name() {}\n")
t.open(host .. "/code/main.rs")
wait_for(function() return t.buffer("main.rs") == "fn caller() {}\n" end, "the caller")
t.lua [[
  ned.opt.prompt.command_layouts = { ["symbol.pick_project"] = "float" }
  ned.spawn(function() ned.index.files { paths = { "lib.rs" } } end)
]]
wait_for(function() return messages():find("Indexed 1 file of Project code", 1, true) end, "the remote index")
local function project_symbols()
  t.keys "M-x symbol.pick_project RET"
  wait_for(function() return (t.buffer("picker") or ""):find("caller", 1, true) end, "the project symbols")
  local rows = t.buffer("picker")
  t.keys "C-g"
  return rows
end
wait_for(function() return project_symbols():find("old_name", 1, true) end, "the original definition")
t.open(host .. "/code/lib.rs")
wait_for(function() return t.buffer("lib.rs") == "fn old_name() {}\n" end, "the indexed file")
t.lua [[ ned.spawn(function()
  local b = ned.buffer.current()
  b:replace(3, 11, "new_name")
  b:save()
  b:kill()
  ned.view.current():set_buffer(ned.buffer.get("main.rs"))
end) ]]
wait_for(function()
  return not t.buffer("lib.rs") and t.lua "return ned.buffer.current().name" == "main.rs"
end, "the saved buffer to close")
wait_for(function()
  local rows = project_symbols()
  return rows:find("new_name", 1, true) and not rows:find("old_name", 1, true)
end, "the saved definition without a visiting buffer")
