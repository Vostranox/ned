-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
local common = "first shared line\nsecond shared line\nthird shared line\n"
r.commit("Common", { ["a.txt"] = common .. "base\n" })
r.git("switch", "-q", "-c", "topic")
r.commit("Topic", { ["a.txt"] = common .. "topic\n", ["b.txt"] = "automatic\n" })
r.git("switch", "-q", "main")
r.git("mv", "a.txt", "renamed")
r.commit("Main", { renamed = common .. "main\n" })
t.eq(t.git.git(r.dir, "cherry-pick", "topic").code, 1)
t.eq(r.git("diff", "--name-only", "--diff-filter=U"), "renamed")
r.write("renamed", common .. "resolved\n")
r.git("add", "renamed")
r.open()
r.run "git.sequencer_skip"
r.shows '"renamed" — Skip and discard changes?'
t.ok(not (t.buffer("Minibuf-1") or ""):find("b.txt", 1, true))
t.keys "n"
r.idle()
r.write("b.txt", "build fix\n")
r.git("add", "b.txt")
r.run "git.sequencer_continue"
r.idle()
t.eq(r.git("show", "HEAD:renamed"), common .. "resolved")
t.eq(r.git("show", "HEAD:b.txt"), "build fix")
t.ok(not r.has("CHERRY_PICK_HEAD"))
