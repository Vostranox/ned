-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
if t.windows then return end
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
local function change(text)
  r.commit(text, { ['"release"'] = text .. "\n", ["line\nbreak"] = text .. "\n", ["a.txt"] = text .. "\n" })
end
change "base"
r.git("switch", "-q", "-c", "topic")
change "topic"
r.git("switch", "-q", "main")
change "main"
t.eq(t.git.git(r.dir, "merge", "-q", "topic").code, 1)
local stages = r.git("ls-files", "-u")
r.open()
t.keys "C-x g"
r.idle()
t.keys "c - a c"
r.shows "3 files still have conflict markers"
t.keys "n"
r.idle()
t.eq(r.git("ls-files", "-u"), stages)

-- The checkout comparison needs the literal names of all three conflicts.
r.git("merge", "--abort")
t.eq(t.git.git(r.dir, "cherry-pick", "topic").code, 1)
r.run "git.sequencer_abort"
r.idle()
t.ok(not r.has("CHERRY_PICK_HEAD"), tostring(t.buffer("Minibuf-1")))
t.eq(r.git("status", "--porcelain"), "")
