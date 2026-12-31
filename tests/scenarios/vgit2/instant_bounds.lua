-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Instant fixup checks the rebase range before committing because flattening a merge can lose edits.
-- ext: git

local t = ned.test
local g = assert(loadfile(t.root() .. "/tests/data/git/prompt-at-point.lua"))("merged")

local function says(text)
  g.wait(function()
    return (t.screen() .. (t.buffer("Minibuf-1") or "")):find(text, 1, true)
  end, "shows " .. text)
end
local function instant(kind, subject)
  g.command("git.log_current")
  g.point("log: merged", subject)
  g.command("git.commit_instant_" .. kind)
  says("Target commit")
  t.keys "RET"
end
local function state()
  return g.git("rev-parse", "HEAD") .. "\n" .. g.git("diff", "--cached")
end

t.file(g.dir .. "/evil.txt", "only in the merge\n")
g.git("add", "evil.txt")
g.git("commit", "-q", "--amend", "--no-edit")
t.file(g.dir .. "/staged.txt", "staged\n")
g.git("add", "staged.txt")
local before = state()
for _, kind in ipairs({ "fixup", "squash" }) do
  instant(kind, "Merge branch")
  says("is a merge")
  t.ok(t.git.wait(20000))
  t.eq(state(), before, "a merge is refused before the commit")
end

instant("fixup", "X on main")
says("after it? (y or n)")
t.keys "y"
says("Proceed despite merge in rebase range?")
t.keys "n"
t.ok(t.git.wait(20000))
t.eq(state(), before, "a flattened merge is confirmed before the commit")
