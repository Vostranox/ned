-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc

-- Remote gutter marks follow the host's Git line-ending settings.

local t = ned.test
t.scheme "ned-adv360"
if not t.ssh_runs("/ssh:testhost:/repo") then return end
local h = dofile(t.root() .. "/tests/scenarios/gutter/support/line_ends.lua")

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

local function wait(check, what)
  for _ = 1, 400 do
    t.settle()
    if check() then return end
    t.proc.run("sleep", "0.02")
  end
  error(what .. ": " .. h.bars() .. "\n" .. t.screen() .. "\n" .. (t.buffer("Messages") or ""))
end

local dir, path = h.repository("input", h.numbered("\n"))
h.git(dir, "config", "core.autocrlf", "input")
h.edit(path, h.numbered("\r\n", { [3] = "three" }))
t.open("/ssh:testhost:" .. path)
wait(function() return h.bars() == "3" end, "one edit, one bar")
local expected = h.applied(dir, 3)
h.go(3)
t.keys "C-x v S"
wait(function() return h.bars() == "3s" end, "the hunk is staged")
t.eq(h.index(dir), expected, "the index holds what git apply --cached makes")

local dir2, path2 = h.repository("plain", h.numbered("\n"))
h.edit(path2, h.numbered("\n", { [30] = "thirty" }))
t.lua [[ ned.env.set("GIT_CONFIG_GLOBAL", "/dev/null") ]]
t.open("/ssh:testhost:" .. path2)
wait(function() return h.bars() == "30" end, "no setting is no failure")
t.ok(not (t.buffer("Messages") or ""):find("The git gutter cannot read", 1, true), t.buffer("Messages"))
