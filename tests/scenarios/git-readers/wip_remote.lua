-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc

-- A remote WIP commit uses a host-local path for its temporary index.
local t = ned.test
t.scheme "ned-adv360"
if not t.ssh_runs("/ssh:testhost:/repo") then return end
local file = t.file("repo/README", "base\n")
local dir = file:match("^(.*)/README$")
local function git(...)
  local out = t.git.git(dir, ...)
  t.eq(out.code, 0, out.stderr)
  return out.stdout
end
git("init", "-q", "-b", "main")
git("config", "user.name", "Fixture")
git("config", "user.email", "fixture@example.org")
git("add", ".")
git("commit", "-qm", "Base")
t.file("repo/README", "staged\n")
t.file("repo/new file", "first\n")
git("add", "README", "new file")
t.file("repo/new file", "second\n")
t.file("repo/README", "worktree\n")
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
wait(function() return t.buffer("README") == "worktree\n" end, "remote file")
t.keys "M-x"
t.type "git.wip_commit"
t.keys "RET"
local function shown(ref)
  local out = t.git.git(dir, "show", ref .. ":README")
  return out.code == 0 and out.stdout or nil
end
wait(function() return shown("refs/wip/wtree/refs/heads/main") == "worktree\n" end, "the work tree's wip commit")
t.eq(shown("refs/wip/index/refs/heads/main"), "staged\n")
t.eq(git("show", "refs/wip/index/refs/heads/main:new file"), "first\n")
t.eq(git("show", "refs/wip/wtree/refs/heads/main:new file"), "second\n")
local leftover = t.proc.run("sh", "-c", "ls " .. dir .. "/.git | grep -c index.ned.wip || true")
t.eq((leftover.stdout or ""):gsub("%s", ""), "0", "the temporary indexes are gone")
