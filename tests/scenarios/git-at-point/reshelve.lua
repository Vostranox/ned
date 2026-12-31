-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- ext: git
-- Reshelving from an unmerged branch leaves HEAD and an existing backup intact.

local t = ned.test
local setup = assert(loadfile(t.root() .. "/tests/data/git/prompt-at-point.lua"))
local g = setup("branches")
local backup = "refs/original/refs/heads/main"
local tip, saved = g.git("rev-parse", "HEAD"), g.git("rev-parse", "HEAD~1")
g.git("update-ref", backup, saved)
g.command("git.show_refs_head")
g.point("refs: branches", "feature/x")
g.command("git.reshelve_since")
g.selected("feature/x")
t.keys "RET"
g.wait(function()
  return (t.echo() or ""):find("isn't an ancestor of HEAD", 1, true)
end, "Refused the unmerged branch before asking for a date")
t.eq(g.git("rev-parse", "HEAD"), tip, "Main was not rewritten")
t.eq(g.git("rev-parse", backup), saved, "The existing backup survived the refusal")
