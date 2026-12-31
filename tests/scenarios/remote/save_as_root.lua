-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Saving a protected file offers elevation and remembers it only for that destination.
-- ext: api, proc

local t = ned.test
t.area_keys()
if not t.ssh_runs("/ssh:testhost:/srv/notes.txt") then
  return
end

local locked = t.file("prot/locked.conf", "token = 1\n")
local dir = locked:match("^(.*)/locked%.conf$")
local other = t.file("prot/other.conf", "other = 1\n")
local free = t.file("free/.keep", ""):match("^(.*)/%.keep$")
local sudo_log = free .. "/../sudo.log"
local sudo = t.file("bin/sudo", table.concat({
  "#!/bin/sh",
  ('echo run >> "%s"'):format(sudo_log),
  '[ "$1" = -A ] || { echo "sudo: a terminal is required" >&2; exit 1; }',
  "shift",
  '[ "$1" = -- ] && shift',
  'pw=$("$SUDO_ASKPASS" "[sudo] password for tester: " </dev/null) || exit 1',
  '[ "$pw" = hunter2 ] || { echo "Sorry, try again." >&2; exit 1; }',
  "for last; do :; done",
  'case "$1" in',
  '  */perl) chmod u+w -- "$last"; "$@"; s=$?; chmod 444 -- "$last"; exit $s ;;',
  '  *) echo "sudo: unexpected $1" >&2; exit 1 ;;',
  "esac",
}, "\n") .. "\n")
t.eq(t.proc.run("chmod", "+x", sudo).code, 0)
t.eq(t.proc.run("chmod", "444", locked, other).code, 0)
t.eq(t.proc.run("chmod", "555", dir).code, 0)
local bin = sudo:match("^(.*)/sudo$")
t.lua(([[ ned.env.set("PATH", %q .. ":/usr/bin:/bin") ]]):format(bin))
-- macOS normally opens its administrator dialog.
t.lua [[ ned.opt.files.root_helper = "sudo" ]]
t.api.start()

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

local function completed_writes(suffix)
  local count = 0
  for line in messages():gmatch("[^\n]+") do
    if line:find("^Wrote ") and line:sub(-#suffix) == suffix then
      count = count + 1
    end
  end
  return count
end

local function password()
  t.settle()
  t.ok(t.api.wait_screen("[sudo] password for tester", 20000), "the password is asked\n" .. t.screen())
  t.type "hunter2"
  t.ok(not t.screen():find("hunter2", 1, true), "the password is masked")
  t.keys "RET"
end

local function edit(path, line)
  t.open(path)
  t.settle()
  t.keys "C-x C-q M->"
  t.type(line)
end

edit(other, "other = 2\n")
t.keys "C-x C-s"
t.settle()
t.ok(t.screen():find("File other.conf is not writable; save it as root?", 1, true), t.screen())
t.ok(not t.screen():find("write-protected", 1, true), "no write-protected question first")
t.keys "n"
wait_for(function()
  return messages():find("Could not save", 1, true) ~= nil
end, "the refusal")
t.ok(messages():find("other.conf: Permission denied", 1, true), messages())
t.eq(t.proc.run("cat", other).stdout, "other = 1\n", "unchanged")
t.ok(t.lua "return ned.buffer.current().modified", "still modified")

t.keys "C-x C-s"
t.settle()
t.ok(t.screen():find("File other.conf is not writable; save it as root?", 1, true), t.screen())
t.keys "y"
t.settle()
t.ok(t.api.wait_screen("[sudo] password for tester", 20000), "the password is asked\n" .. t.screen())
t.keys "C-g"
wait_for(function()
  return not t.screen():find("[sudo] password", 1, true)
end, "the refused password")
t.eq(t.proc.run("cat", other).stdout, "other = 1\n", "unchanged")
t.ok(not t.lua("return ned.modeline.format()"):find("sudo:", 1, true), t.lua "return ned.modeline.format()")
t.keys "C-x C-s"
t.settle()
t.ok(t.screen():find("File other.conf is not writable; save it as root?", 1, true), "asked again\n" .. t.screen())
t.keys "n"
t.settle()

edit(locked, "level = 2\n")
t.keys "C-x C-s"
t.settle()
t.ok(t.screen():find("File locked.conf is not writable; save it as root?", 1, true), t.screen())
t.keys "y"
password()
wait_for(function()
  return completed_writes("/prot/locked.conf") == 1
end, "the save as root")
t.eq(t.proc.run("cat", locked).stdout, "token = 1\nlevel = 2\n", "saved as root")
t.ok(not t.lua "return ned.buffer.current().modified", "the buffer is saved")
t.ok(t.lua("return ned.modeline.format()"):find("sudo:", 1, true), t.lua "return ned.modeline.format()")

t.type "level = 3\n"
t.keys "C-x C-s"
t.settle()
t.ok(not t.screen():find("not writable", 1, true), "no question the second time\n" .. t.screen())
password()
wait_for(function()
  return completed_writes("/prot/locked.conf") == 2
end, "the second save as root")
t.eq(t.proc.run("cat", locked).stdout, "token = 1\nlevel = 2\nlevel = 3\n", "saved again")
t.ok(not messages():find("hunter2", 1, true), "the password is never logged")

local runs = #t.proc.run("cat", sudo_log).stdout
t.keys "C-x C-w"
t.type(free .. "/copy.conf")
t.keys "RET"
wait_for(function()
  return completed_writes("/free/copy.conf") == 1
end, "the write to the user's file")
t.eq(t.proc.run("cat", free .. "/copy.conf").stdout, "token = 1\nlevel = 2\nlevel = 3\n", "written")
t.eq(#t.proc.run("cat", sudo_log).stdout, runs, "no sudo for the user's own file")
t.ok(not t.lua("return ned.modeline.format()"):find("sudo:", 1, true), t.lua "return ned.modeline.format()")

t.proc.run("chmod", "755", dir)
