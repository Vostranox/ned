-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc

-- Run the host's Git through a local SSH fixture. Only ned sees the connection prefix.
local t = ned.test
t.scheme "ned-adv360"
if not t.ssh_runs("/ssh:testhost:/repo") then return end
local file = t.file("repo/README", "base\n")
local dir = file:match("^(.*)/README$")
local function git(...)
  local out = t.git.git(dir, ...)
  t.eq(out.code, 0, out.stderr)
end
git("init", "-q", "-b", "main")
git("config", "user.name", "Fixture")
git("config", "user.email", "fixture@example.org")
git("add", ".")
git("commit", "-qm", "Base")
t.file("repo/README", "changed\n")
git("commit", "-qam", "Change")
t.file("repo/out/.keep", "")
local ssh = t.file("bin/ssh", [[#!/bin/sh
while [ $# -gt 0 ]; do
  case $1 in
    -O) exit 0 ;;
    --) shift; break ;;
    *) shift ;;
  esac
done
test "$1" = testhost || exit 1
exec /bin/sh -c "$2"
]])
t.proc.script(ssh)
t.lua(("ned.env.set('PATH', %q .. ':/usr/bin:/bin')"):format(ssh:match("^(.*)/ssh$")))
local host = "/ssh:testhost:" .. dir
local function wait(check, why)
  for _ = 1, 200 do
    t.settle()
    if check() then return end
    t.proc.run("sleep", "0.02")
  end
  error(why .. "\n" .. t.screen() .. "\n" .. (t.buffer("Messages") or ""))
end
t.open(host .. "/README")
wait(function() return t.buffer("README") == "changed\n" end, "remote file")
t.keys "M-x"
t.type "git.patch_create"
t.keys "RET"
wait(function() return t.screen():find("Output directory", 1, true) end, "patch menu")
t.keys "C-m l C-m o"
t.settle()
t.type "out"
t.keys "RET"
wait(function()
  return t.lua "return table.concat(ned.menu.args(), '|')" == "--cover-letter|--output-directory=" .. host .. "/out/"
end, "editor path kept in the menu")
t.keys "c"
wait(function() return t.screen():find("Create patches for range", 1, true) end, "patch range")
t.type "HEAD"
t.keys "RET"
wait(function()
  return t.lua "return ned.buffer.current().path" == host .. "/out/0000-cover-letter.patch"
end, "cover letter opened on the same host")
assert(io.open(dir .. "/out/0001-Change.patch", "r")):close()
