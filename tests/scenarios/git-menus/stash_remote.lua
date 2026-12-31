-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc

-- The host can apply stashes, but cannot take the local guarded reflog lock.
local t = ned.test
if not t.ssh_runs("/ssh:testhost:/srv/notes.txt") then return end
local g = dofile(t.root() .. "/tests/data/git/prompt-at-point.lua")
g.git("stash", "push", "-m", "remote")
local oid = g.git("rev-parse", "stash@{0}")
local ssh = t.file("bin/ssh", [==[#!/bin/sh
while [ "$#" -gt 0 ]; do
  case $1 in
    -O) exit 0 ;;
    --) shift 2; exec /bin/sh -c "$1" ;;
    *) shift ;;
  esac
done
exit 1
]==])
t.eq(t.proc.run("chmod", "+x", ssh).code, 0)
t.lua(("ned.env.set('PATH', %q .. ':/usr/bin:/bin')"):format(ssh:match("^(.*)/ssh$")))
t.lua(("ned.dir.open(%q)"):format("/ssh:testhost:" .. g.dir))
g.wait(function() return t.screen():find("README.md", 1, true) end, "host listing")
t.keys "M-x git.status_dwim RET"
g.wait(function() return t.lua("return ned.buffer.current().mode") == "git-status" end, "remote status")
for _, command in ipairs({ "git.stash_pop", "git.stash_branch" }) do
  g.command(command)
  g.wait(function() return t.screen():find("stash@{0}", 1, true) and t.lua("return ned.picker.session() ~= nil") end, "stash prompt")
  t.keys "RET"
  if command == "git.stash_branch" then
    g.wait(function() return t.screen():find("Branch name", 1, true) end, "branch prompt")
    t.type "rescue"
    t.keys "RET"
  end
  g.wait(function() return tostring(t.echo()):find("remote repository", 1, true) end, "remote refusal")
  t.eq(g.git("branch", "--show-current"), "main")
  t.eq(g.git("diff", "HEAD"), "")
  t.eq(g.git("rev-parse", "stash@{0}"), oid)
end
