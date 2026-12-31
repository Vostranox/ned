-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: api, proc

-- Privileged edits use askpass to open and save a protected file.

local t = ned.test
t.scheme "ned-adv360"

if t.windows then
  t.expect_root_helper_refused "sudo"
  return
end
local initial = "port = 1\n"
local conf = t.file("sudo3/root.conf", initial)
t.file("sudo3/root.conf.read", initial)
local function closed(on)
  return t.proc.run("chmod", on and "000" or "600", conf).code
end
local sudo = t.file("bin/sudo", table.concat({
  "#!/bin/sh",
  '[ "$1" = -A ] || { echo "sudo: a terminal is required" >&2; exit 1; }',
  "shift",
  '[ "$1" = -- ] && shift',
  'pw=$("$SUDO_ASKPASS" "[sudo] password for tester: " </dev/null) || exit 1',
  '[ "$pw" = hunter2 ] || { echo "Sorry, try again." >&2; exit 1; }',
  '[ "$1" = /usr/bin/perl ] || { echo "sudo: unexpected $1" >&2; exit 1; }',
  -- Only a read has just the path after --. Read a copy so chmod cannot change the file's ctime.
  'if [ "$#" -eq 7 ]; then exec "$1" "$2" "$3" "$4" "$5" "$6" "$7.read"; fi',
  'for last; do :; done',
  'chmod u+rw -- "$last"',
  '"$@"; s=$?',
  'chmod 000 -- "$last"',
  "exit $s",
}, "\n") .. "\n")
t.proc.script(sudo)
t.eq(closed(true), 0)
local bin = sudo:match("^(.*)/sudo$")
t.lua(([[ ned.env.set("PATH", %q .. ":/usr/bin:/bin") ]]):format(bin))
-- macOS uses its own password dialog by default.
t.lua [[ ned.opt.files.root_helper = "sudo" ]]
t.ok(t.api.start().askpass, "the server installed ned's askpass helper")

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

local function password(step)
  t.settle()
  if not t.api.wait_screen("[sudo] password for tester", 20000) then
    error("no password prompt on " .. step .. "\n" .. t.screen() .. "\n" .. (t.buffer "Messages" or ""))
  end
  t.type "hunter2"
  t.ok(not t.screen():find("hunter2", 1, true), "the password is not shown")
  t.keys "RET"
end

local function as_root()
  closed(false)
  local out = t.proc.run("cat", conf).stdout
  closed(true)
  return out
end

t.keys "M-x"
t.type "file.sudo_edit"
t.keys "RET"
t.ok((t.buffer("Minibuf-1") or ""):find("^Find file: "), t.screen())
t.keys "C-a C-a"
t.type(conf)
t.keys "RET"
password("open")
wait_for(function()
  return t.buffer "root.conf" == "port = 1\n"
end, "the file read as root")
t.eq(t.lua "return ned.buffer.current().name", "root.conf")

t.lua [[ local b = ned.buffer.current(); b:insert(b:len(), "host = local\n") ]]
t.keys "C-x C-s"
password("save")
wait_for(function()
  return t.lua "return ned.buffer.get('root.conf').modified" == false
end, "the save as root")
t.eq(as_root(), "port = 1\nhost = local\n", "the file holds the saved text")
t.ok(not (t.buffer "Messages" or ""):find("hunter2", 1, true), "the password is kept nowhere")
