-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- Privileged saves preserve symlinks and check for external changes before writing.
-- ext: api, proc

local t = ned.test
t.area_keys()
if t.windows then
  t.expect_root_helper_refused "sudo"
  return
end

local real = t.file("sudo2/real.conf", "token = 1\n")
local dir = real:match("^(.*)/real%.conf$")
local link = dir .. "/link.conf"
t.eq(t.proc.run("ln", "-s", "real.conf", link).code, 0)
local inner = t.file("sudo2/closed/inner.conf", "inner = 1\n")
local closed = inner:match("^(.*)/inner%.conf$")
local slow, writing = dir .. "/slow", dir .. "/writing"
local silent = dir .. "/silent"
local sudo = t.file("bin/sudo", table.concat({
  "#!/bin/sh",
  '[ "$1" = -A ] || { echo "sudo: a terminal is required" >&2; exit 1; }',
  "shift",
  '[ "$1" = -- ] && shift',
  'pw=$("$SUDO_ASKPASS" "[sudo] password for tester: " </dev/null) || exit 1',
  '[ "$pw" = hunter2 ] || { echo "Sorry, try again." >&2; exit 1; }',
  ('if [ -f %q ]; then cat >/dev/null; exit 0; fi'):format(silent),
  'for last; do :; done',
  'd=$(dirname -- "$last")',
  'shut=; [ -x "$d" ] || shut=1',
  'chmod u+rwx "$d"; chmod u+rw -- "$last" 2>/dev/null',
  'case "$1" in',
  '  /usr/bin/perl) if [ -e ' .. slow .. ' ]; then touch ' .. writing .. '; sleep 0.5; fi',
  '       "$@"; s=$? ;;',
  '  *) echo "sudo: unexpected $1" >&2; s=1 ;;',
  "esac",
  '[ ! -e "$last" ] || chmod 000 -- "$last"; [ -n "$shut" ] && chmod 000 "$d"',
  "exit $s",
}, "\n") .. "\n")
t.eq(t.proc.run("chmod", "+x", sudo).code, 0)
t.eq(t.proc.run("chmod", "000", real).code, 0)
t.eq(t.proc.run("chmod", "000", inner).code, 0)
t.eq(t.proc.run("chmod", "000", closed).code, 0)
local bin = sudo:match("^(.*)/sudo$")
t.lua(([[ ned.env.set("PATH", %q .. ":/usr/bin:/bin") ]]):format(bin))
-- Force askpass because macOS defaults to a dialog.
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

local function count(hay, needle)
  return select(2, hay:gsub(needle:gsub("%p", "%%%0"), ""))
end

local function password()
  t.settle()
  t.ok(t.api.wait_screen("[sudo] password for tester", 20000), "the password is asked\n" .. t.screen() .. messages())
  t.type "hunter2"
  t.keys "RET"
end

local function as_root(path)
  t.proc.run("chmod", "u+rwx", closed)
  t.proc.run("chmod", "600", path)
  local out = t.proc.run("cat", path).stdout
  t.proc.run("chmod", "000", path)
  t.proc.run("chmod", "000", closed)
  return out
end

local function sudo_edit(path)
  t.keys "C-u M-x"
  t.type "file.sudo_edit"
  t.keys "RET"
  t.ok((t.buffer("Minibuf-1") or ""):find("^Find file: "), t.screen())
  t.type(path)
  t.keys "RET"
  t.settle()
end

sudo_edit(link)
password()
wait_for(function()
  return t.buffer "link.conf" == "token = 1\n"
end, "the file read as root through its link")

t.keys "M->"
t.type "level = 2\n"
t.keys "M-x"
t.type "file.sudo_edit"
t.keys "RET"
t.settle()
t.ok(not t.screen():find("[sudo] password", 1, true), "nothing is read again\n" .. t.screen())
t.eq(t.buffer "link.conf", "token = 1\nlevel = 2\n", "the unsaved changes stay")
t.ok(t.lua "return ned.buffer.get('link.conf').modified", "still modified")

t.proc.run("chmod", "600", real)
t.proc.run("sh", "-c", ("printf 'theirs = 22\\n' > %q"):format(real))
t.proc.run("chmod", "000", real)
t.keys "C-x C-s"
wait_for(function()
  return messages():find("changed on disk and could not be read", 1, true) ~= nil
end, "the refusal")
t.ok(not t.screen():find("[sudo] password", 1, true), "refused before sudo runs")
t.eq(as_root(real), "theirs = 22\n", "the change on disk is kept")

t.keys "C-x C-s"
t.settle()
t.ok(not t.screen():find("[sudo] password", 1, true), "still unreadable")
t.eq(as_root(real), "theirs = 22\n")
t.ok(t.lua "return ned.buffer.get('link.conf').modified")

t.proc.run("chmod", "600", real)
t.keys "C-x C-s"
t.settle()
t.keys "C-c m u"
t.settle()
t.keys "C-x C-s"
password()
wait_for(function()
  return count(messages(), "Wrote ") == 1
end, "the save")
t.eq(t.proc.run("test", "-L", link).code, 0, "the link is still a link")
t.eq(as_root(real), "token = 1\nlevel = 2\n", "the file it names got the text")
t.ok(not t.lua "return ned.buffer.get('link.conf').modified", "saved")

sudo_edit(inner .. ":1-1")
password()
password()
wait_for(function()
  return t.buffer "inner.conf" == "inner = 1\n"
end, "the file of the closed directory")
t.eq(t.lua("return ned.view.current():selections()[1].mark"), #("inner = 1\n"), "the requested line is selected")
t.keys "C-g M->"
t.type "more = 2\n"
t.keys "C-x C-s"
password()
wait_for(function()
  return count(messages(), "Wrote ") == 2
end, "the save in the closed directory")
t.eq(as_root(inner), "inner = 1\nmore = 2\n", "saved as root")

-- Interrupting the write midway could leave a partial file.
t.keys "M->"
t.type "last = 3\n"
t.proc.run("touch", slow)
t.keys "C-x C-s"
password()
wait_for(function()
  return t.proc.run("test", "-e", writing).code == 0
end, "the write under way")
t.interrupt()
wait_for(function()
  return count(messages(), "Wrote ") == 3
end, "the save that a C-g did not stop")
t.proc.run("rm", "-f", slow, writing)
t.eq(as_root(inner), "inner = 1\nmore = 2\nlast = 3\n", "written whole")
t.ok(not t.lua "return ned.buffer.get('inner.conf').modified", "the buffer is saved")

-- A successful exit alone cannot confirm a write inside a closed directory.
t.keys "M->"
t.type "unsaved = 4\n"
t.proc.run("touch", silent)
t.keys "C-x C-s"
password()
wait_for(function()
  return messages():find("did not confirm the save as root", 1, true)
end, "the missing confirmation")
t.ok(t.lua "return ned.buffer.get('inner.conf').modified", "the unconfirmed draft stays modified")
t.eq(as_root(inner), "inner = 1\nmore = 2\nlast = 3\n", "the file is unchanged")
t.proc.run("rm", "-f", silent)
t.keys "C-x C-s"
password()
wait_for(function()
  return count(messages(), "Wrote ") == 4
end, "retrying the unconfirmed write")
t.eq(as_root(inner), "inner = 1\nmore = 2\nlast = 3\nunsaved = 4\n")

t.proc.run("chmod", "700", closed)
