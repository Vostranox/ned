-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2027 Vostranox
-- ext: git, watch

-- A synchronous refresh must let the watcher deliver a pending index unlock.
local t = ned.test
local dir = t.git.fixture("linear")
local repo = t.git.open(dir)
local lock = dir .. "/.git/index.lock"
t.ok(t.git.wait(20000))
t.git.refresh(repo)
t.git.lock(dir)
t.ext("watch", "inject", lock, "created")
t.ok(t.ext("watch", "wait_idle"))
t.advance(150)
t.ok(t.ext("watch", "wait_idle"))
for _ = 1, 1000 do
  if t.git.snapshot(repo).busy then break end
  t.advance(0)
end
t.ok(t.git.snapshot(repo).busy, "the Git actor saw the lock")
t.git.unlock(dir)
t.ext("watch", "inject", lock, "removed")
t.ok(t.ext("watch", "wait_idle"))
t.ok(t.git.snapshot(repo).busy, "the unlock is still debounced")
local before = t.git.snapshot(repo).generation
t.ok(t.git.refresh(repo) > before, "refresh read a fresh generation")
t.ok(t.git.wait(20000))
t.ok(not t.git.snapshot(repo).busy, "Git saw the unlock")

-- A synchronous write must finish its retries before returning an error.
local file = assert(io.open(dir .. "/a.txt", "a"))
file:write("unstaged\n")
file:close()
t.git.lock(dir)
local ok, err = pcall(t.git.stage, repo, "a.txt")
t.git.unlock(dir)
t.ok(t.git.wait(20000))
t.ok(not ok and tostring(err):find("repository is busy", 1, true), tostring(err))
local staged = t.git.git(dir, "diff", "--cached", "--name-only")
t.eq(staged.code, 0)
t.eq(staged.stdout, "", "the failed write did not run after unlock")
