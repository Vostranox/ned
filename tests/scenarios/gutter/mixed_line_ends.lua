-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

-- The buffer's lone LF stays in the hunk even before a save.
local t = ned.test
t.scheme "ned-adv360"
local h = dofile(t.root() .. "/tests/scenarios/gutter/support/line_ends.lua")
local dir, path = h.repository("mixed/line-ends", "a\r\nb\r\nc\r\nd\ne\n")
t.open(path)
t.lua [[ ned.buffer.current():insert({ line = 4 }, "x") ]]
h.expect_bars(dir, "4", "the changed line", true)
h.go(4)
t.keys "C-x v S"
h.asks "f.txt has unsaved changes; stage the hunk as the buffer shows it?"
t.keys "y"
h.says "Hunk staged"
t.ok(t.git.wait(20000), "the stage settles")
local mixed = "a\r\nb\r\nc\r\nxd\ne\n"
t.eq(h.git(dir, "show", ":f.txt"), mixed, "the staged line keeps its LF")
t.keys "C-x C-s"
t.settle()
t.eq(h.read(path), mixed, "save and stage agree")

-- Staging or unstaging one line across a CR conversion would join it to the next.
for _, staged in ipairs { false, true } do
  local repo, file = h.repository("mixed/cr-" .. tostring(staged), "a\nb\nc\n")
  h.edit(file, "a\rB\rc\r")
  if staged then h.git(repo, "add", "f.txt") end
  local before = h.index(repo)
  t.open(file)
  h.expect_bars(repo, staged and "2s" or "2", "one logical change", true)
  h.go(2)
  t.keys(staged and "C-x v u" or "C-x v S")
  h.says "The index also differs around this hunk; use git.status for the whole change"
  t.ok(t.git.wait(20000))
  t.eq(h.index(repo), before, "no mixed blob")
end
