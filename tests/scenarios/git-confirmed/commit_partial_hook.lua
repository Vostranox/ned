-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
local head = r.git("rev-parse", "HEAD")
local function edit(bytes)
  r.write("a.txt", bytes)
  t.touch(r.dir .. "/a.txt", 1577966400)
end
local function extend_locked()
  t.git.lock(r.dir)
  r.run "git.commit_extend"
  t.ok(t.git.busy(10000), "Extend waits for the index")
end

r.write("a.txt", "staged\n")
r.git("add", "a.txt")
edit "earlier\n"
r.hook("pre-commit", "echo formatted >a.txt && git add a.txt\n")
t.mkdir(r.dir .. "/.githooks")
assert(os.rename(r.dir .. "/.git/hooks/pre-commit", r.dir .. "/.githooks/pre-commit"))
r.git("config", "core.hooksPath", ".githooks")
r.open()
extend_locked()
t.ok(r.has("refs/wip/partial/main"), "the backup can finish with the live index locked")
edit "changed\n"
t.git.unlock(r.dir)
r.echoes "a.txt changed since it was shown: nothing was committed"
r.idle()
t.eq(r.git("rev-parse", "HEAD"), head)
t.eq(r.git("show", ":a.txt"), "staged")
t.eq(r.git("show", "refs/wip/partial/main:a.txt"), "earlier")
t.eq(r.read("a.txt"), "changed\n", "the formatter left the later save intact")

edit "working\n"
extend_locked()
t.eq(r.git("show", "refs/wip/partial/main:a.txt"), "working")
t.git.unlock(r.dir)
r.idle()
t.eq(r.git("show", "HEAD:a.txt"), "formatted")
t.eq(r.git("show", "refs/wip/partial/main^2:a.txt"), "staged")
t.eq(r.git("show", "refs/wip/partial/main:a.txt"), "working")
