-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local g = assert(loadfile(t.root() .. "/tests/data/git/prompt-at-point.lua"))("linear")
local git = g.git
t.scheme "emacs"
t.resize(160, 48)
t.lua [[ned.opt.git.side_by_side = "never"]]
local pair = g.dir .. "/pair"
t.file(pair, "header\nold A\nold B\ntail\n")
t.file(g.dir .. "/gone", "deleted\n")
t.file(g.dir .. "/prior", "unchanged\n")
t.file(g.dir .. "/z", "old\n")
git("add", "pair", "gone", "prior", "z")
git("commit", "-qm", "Parent tree")
local parent = git("rev-parse", "HEAD")
t.file(pair, "header\nnew A\nnew B\ntail\n")
t.file(g.dir .. "/z", "new\n")
git("rm", "gone")
git("mv", "prior", "later")
git("commit", "-qam", "Child tree")
local short = git("rev-parse", "--short", parent)
git("branch", short, "HEAD")

local function keys(k)
  t.keys(k)
  t.ok(t.git.wait(20000), k)
  t.settle()
end
local function select(from, to, offset)
  local s = t.lua "return ned.buffer.current():text()"
  local a = assert(s:find(from, 1, true)) - 1 + (offset or 0)
  local b = assert(s:find(to, 1, true)) - 1
  t.lua(('ned.view.current():set_selections({{mark=%d, head=%d}}, {region="active"})'):format(a, b))
end
local rev = "revision: linear"
g.command("git.log_current")
g.point("log: linear", "Child tree")
keys("RET")
g.point(rev, "Parent:")
keys("C-w")
t.eq(t.lua "return ned.kill.get()", parent, "the displayed parent wins over a short ref")
select("-old A", " tail", 1)
keys("C-u C-w")
t.eq(t.lua "return ned.kill.get()", "new A\nnew B\n")
select("+new A", " tail", 1)
keys("M-- C-w")
t.eq(t.lua "return ned.kill.get()", "")

local function visit(row, path)
  g.point(rev, row)
  local at = t.lua "return ned.view.current():selections()[1].head"
  keys("RET")
  t.eq(t.lua "return ned.buffer.current().name", path .. " @ " .. short, row)
  t.eq(t.lua "return ned.buffer.current():text()", git("show", parent .. ":" .. path) .. "\n", row)
  keys("q")
  t.eq(t.lua "return ned.buffer.current().name", rev)
  t.eq(t.lua "return ned.view.current():selections()[1].head", at)
end
visit("deleted    gone", "gone")
visit("rename from prior", "prior")
g.point(rev, "-old A")
keys("C-w")
local unified = t.lua "return ned.kill.get()"
keys("|")
g.point(rev, "old A")
keys("C-w")
t.eq(t.lua "return ned.kill.get()", unified, "paired and unified hunk copy agree")
visit("tail\31tail", "pair")
keys("|")

-- Both windows use the same cached parent, with a different source row in each.
keys("C-x 1 C-x 2")
local positions = {}
for i, row in ipairs { "-old A", "-old B" } do
  g.point(rev, row)
  positions[i] = t.lua "return ned.view.current():selections()[1].head"
  keys("RET")
  t.eq(t.lua "return ned.buffer.current().name", "pair @ " .. short)
  keys("C-x o")
end
for _, pos in ipairs(positions) do
  keys("q")
  t.eq(t.lua "return ned.buffer.current().name", rev)
  t.eq(t.lua "return ned.view.current():selections()[1].head", pos)
  keys("C-x o")
end
keys("C-x 1")

git("restore", "--source=" .. parent, "--worktree", "--", "pair", "z")
select("modified   pair", "modified   z")
keys("a")
t.eq(git("diff", "--name-only"), "z", "apply stops before the next file heading")

-- Restore the parent, then apply only the first of the two added lines.
t.open(pair)
t.lua [[
  local v = ned.view.current()
  v:set_selections({{mark=0, head=#v.buffer:text()-1}}, {region="active"})
]]
g.command("git.log_trace")
g.point("log: linear", "+new B")
git("restore", "--source=" .. parent, "--worktree", "--", "pair")
select("+new A", "+new B")
keys("a")
local disk = assert(io.open(pair, "r"))
t.eq(disk:read("*a"), "header\nold A\nold B\nnew A\ntail\n")
disk:close()
