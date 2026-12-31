-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Check that push help leaves the remote alone and the preview matches the push.
-- ext: git, pointer

local t = ned.test
t.scheme "ned-adv360"
local base = t.file("net/README", "fixture\n"):match("^(.*)/README$")
local work, other = base .. "/work", base .. "/other"

local function git(dir, ...)
  local out = t.git.git(dir, ...)
  t.eq(out.code, 0, table.concat({ ... }, " ") .. ": " .. out.stderr)
  return out.stdout
end

local function press(keys)
  t.keys(keys)
  t.ok(t.git.wait(20000), "the repositories and the git buffers settle")
end

git(base, "init", "-q", "-b", "main", "other")
t.file("net/other/a.txt", "one\n")
git(other, "add", "a.txt")
git(other, "commit", "-q", "-m", "First")
git(base, "clone", "-q", "--bare", "other", "origin.git")
git(base, "clone", "-q", "origin.git", "work")
t.resize(120, 50)
t.git.open(work)
t.open(work .. "/a.txt")
press "M-x git.status_dwim RET"

t.file("net/work/c.txt", "three\n")
git(work, "add", "c.txt")
git(work, "commit", "-q", "-m", "Local change")

-- Both menus bind u. Opening Push must retire Fetch in the other frame.
local status = t.lua "return ned.frame.current().id"
press "C-x 5 2"
local fetch = t.lua "return ned.frame.current().id"
t.ok(fetch ~= status)
t.open(work .. "/a.txt")
press "M-x git.fetch RET"
local card = t.ext("pointer", "screen", fetch)
t.ok(card:find("Fetch from", 1, true), card)
t.ext("pointer", "focus", fetch, false)
t.ext("pointer", "focus", status, true)
press "P"
t.ok(t.screen():find("Dry run", 1, true), t.screen())
t.ext("pointer", "focus", status, false)
t.ext("pointer", "focus", fetch, true)
t.settle()
card = t.ext("pointer", "screen", fetch)
t.ok(not card:find("Fetch from", 1, true), card)
t.ok(t.lua [[ local key = ned.keymap.lookup("u"); return not key or key.cmd ~= "menu.dispatch" ]])
press "C-x 5 0"
t.ext("pointer", "focus", status, true)
press "- n"
press "u"
press "M-x command.repeat RET"
t.expect_echo "There is nothing to repeat"
t.eq(git(base .. "/origin.git", "rev-parse", "main"), git(other, "rev-parse", "HEAD"), "repeat cannot publish a dry run")
press "$"
t.ok((t.buffer("process: work") or ""):find("--dry-run", 1, true), "the dry run reached Git")
press "q"

press "P"
press "- f"
press "C-h"
press "u"
local line = "git push -v --progress --force-with-lease origin refs/heads/main:refs/heads/main"
local help = t.buffer("Help") or ""
t.ok(help:find(line, 1, true), help)
t.ok(git(base .. "/origin.git", "rev-parse", "main") ~= git(work, "rev-parse", "HEAD"), "without pushing")
press "q"
press "C-g"
t.eq(t.lua "return ned.buffer.current().name", "work", "back in the status")
press "P"
press "- f"
press "u"
press "$"
local logged = t.buffer("process: work") or ""
t.ok(logged:find(line:sub(5), 1, true), logged)
t.eq(git(base .. "/origin.git", "rev-parse", "main"), git(work, "rev-parse", "HEAD"), "P u pushed")
press "q"

-- A rejected tag must leave even a fast-forwardable branch alone on an atomic push.
local origin = base .. "/origin.git"
local before = git(origin, "rev-parse", "main")
git(origin, "tag", "v1.0", "main")
git(work, "commit", "-q", "--allow-empty", "-m", "Prepare release")
git(work, "tag", "v1.0")
press "g"
press "P - a - T u"
press "$"
logged = t.buffer("process: work") or ""
t.ok(logged:find("--atomic --tags", 1, true), logged)
press "q"
t.eq(git(origin, "rev-parse", "main"), before)
t.eq(git(origin, "rev-parse", "v1.0"), before)

press "P - a - F r"
press "RET"
t.type "main v1.0"
press "RET"
local head = git(work, "rev-parse", "HEAD")
t.eq(git(origin, "rev-parse", "main"), head)
t.eq(git(origin, "rev-parse", "v1.0"), head)
