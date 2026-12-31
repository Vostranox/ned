-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc

-- The final mail conflicts beyond the argument budget. Abort must undo every earlier mail.
local t = ned.test
t.scheme "ned-adv360"
local file = t.file("series/base", "base\n")
local dir = file:match("^(.*)/base$")
local function git(...)
  local result = t.git.git(dir, ...)
  t.eq(result.code, 0, result.stderr)
  return result.stdout
end
git("init", "-q", "-b", "main")
git("add", "base")
git("commit", "-qm", "base")
t.file("series/file100", "main\n")
git("add", "file100")
git("commit", "-qm", "main")
local before = git("rev-parse", "HEAD")
git("checkout", "-qb", "topic", "HEAD~")
t.file("series/file000", "topic\n")
git("add", "file000")
git("commit", "-qm", "Add file000")
local template = git("format-patch", "--stdout", "-1")
git("checkout", "-q", "main")
local function name(n)
  return ("%03d-"):format(n) .. string.rep("p", 112) .. ".patch"
end
for n = 1, 100 do
  t.file("series/" .. name(n), (template:gsub("file000", ("file%03d"):format(n))))
end

-- Reject path arguments even on systems with a larger command line limit.
local wrapper = t.file("check-am", [[#!/bin/sh
case " $* " in
  *" am "*".patch "*) echo "patch names reached argv" >&2; exit 1 ;;
  *" am "*)
    cat > .git/mail-on-stdin || exit 2
    exec < .git/mail-on-stdin ;;
esac
git "$@"
exit $?
]])
t.lua(("ned.opt.git.program = %q"):format(t.proc.script(wrapper)))
t.git.open(dir)
t.open(file)
local function press(keys)
  t.keys(keys)
  t.ok(t.git.wait(20000), t.screen())
end
press "M-x git.status_dwim RET"
press "M-2"
t.lua [[ ned.keymap.set("git-status", "w", ned.cmd.git.am_apply_patches) ]]
local status = t.buffer("series")
local first = assert(status:find(name(1), 1, true))
local last = assert(status:find(name(100), 1, true))
t.lua(("ned.view.current():set_selections({{head = %d, mark = %d}}, {region = 'active'})"):format(last, first - 1))

-- A slow worktree can take several waits to apply 99 commits. Each full wait must advance HEAD.
local function applied()
  return tonumber(git("rev-list", "--count", before:match("%S+") .. "..HEAD"))
end
local deadline = os.time() + 120
t.keys "w"
local previous = 0
while true do
  local remaining = deadline - os.time()
  local done = remaining > 0 and t.git.wait(math.min(20, remaining) * 1000)
  t.ok(os.time() < deadline, "git am did not finish within 120 s")
  if done then break end
  local count = applied()
  t.ok(count > previous and count <= 99, ("git am stalled after %d commits\n%s"):format(count, t.screen()))
  previous = count
end
t.eq(applied(), 99, "all mails before the conflict became commits")

local input = assert(io.open(dir .. "/.git/mail-on-stdin", "rb"))
local series = input:read("a")
input:close()
t.ok(series:find("Add file001", 1, true) and series:find("Add file100", 1, true))
local function sequence(field)
  local f = assert(io.open(dir .. "/.git/rebase-apply/" .. field))
  local n = f:read("n")
  f:close()
  return n
end
t.eq(sequence("next"), 100, "the conflict is the 100th mail of one session")
t.eq(sequence("last"), 100)
t.eq(git("log", "-1", "--format=%s"), "Add file099\n")
git("am", "--abort")
t.eq(git("rev-parse", "HEAD"), before, "abort restores the starting commit")
