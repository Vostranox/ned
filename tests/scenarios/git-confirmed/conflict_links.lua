-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.git("config", "core.symlinks", "false")
local function link(target)
  r.write("link", target)
  local oid = r.git("hash-object", "-w", "--no-filters", "link")
  r.git("update-index", "--add", "--cacheinfo", "120000," .. oid .. ",link")
  r.git("commit", "-qm", target)
end
link "base"
r.git("switch", "-q", "-c", "topic")
link "topic"
r.git("switch", "-q", "main")
link "main"
t.eq(t.git.git(r.dir, "cherry-pick", "topic").code, 1)
local target = r.git("show", "AUTO_MERGE:link")
t.eq(r.read("link"), target)
r.open()
local function decline()
  r.run "git.sequencer_abort"
  r.shows '"link" — Abort this cherry-pick?'
  t.keys "n"
  r.idle()
  t.ok(r.has("CHERRY_PICK_HEAD"))
end
r.write("link", "edited")
decline()
r.write("link", target)
r.git("config", "core.symlinks", "true")
decline()
r.git("config", "core.symlinks", "false")
r.run "git.sequencer_abort"
r.idle()
t.ok(not r.has("CHERRY_PICK_HEAD"))
t.eq(r.read("link"), "main")
