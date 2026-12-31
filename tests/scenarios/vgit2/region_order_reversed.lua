-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Reversing the log display leaves the order of commits passed to Git unchanged.
-- ext: git

local t = ned.test
local g = assert(loadfile(t.root() .. "/tests/data/git/prompt-at-point.lua"))("linear")

local file = g.dir .. "/n.txt"
local function commit(text, message)
  t.file(file, text)
  g.git("add", "n.txt")
  g.git("commit", "-qm", message)
end
commit("0\n", "Zero")
commit("1\n", "Zero to one")
commit("2\n", "One to two")
local top = g.git("rev-parse", "HEAD")

local function show_log(branch)
  t.open(g.dir .. "/a.txt")
  t.keys "C-x g"
  t.ok(t.git.wait(20000))
  t.keys "l"
  t.ok(t.git.wait(20000))
  t.keys "- r"
  t.ok(t.git.wait(20000))
  t.keys(branch and "o" or "l")
  if branch then
    g.wait(function() return t.screen():find("Log rev", 1, true) end, "the revision to log")
    t.type(branch)
    t.keys "RET"
  end
  g.point("log: linear", "One to two")
  t.ok(t.git.wait(20000))
end

local function select_both()
  local text = t.buffer("log: linear")
  local one, two = text:find("Zero to one", 1, true), text:find("One to two", 1, true)
  t.ok(one and two, text)
  t.lua(("ned.view.current():set_selections({{mark = %d, head = %d}}, {region = 'active'})")
    :format(math.min(one, two), math.max(one, two)))
  return one < two
end

show_log()
t.eq(select_both(), true, "the log's order")
g.command("git.revert_no_commit")
g.wait(function() return g.git("diff", "--cached", "--", "n.txt"):find("+0", 1, true) end, "both changes are undone")
t.ok(t.git.wait(20000))
t.eq(g.git("diff", "--name-only", "--diff-filter=U"), "", "without a conflict")
g.git("reset", "-q", "--hard", top)

show_log()
select_both()
t.keys "V - e V" -- Multiple reverts without an editor.
g.wait(function() return g.git("rev-list", "--count", top .. "..HEAD") == "2" end, "two reverts")
t.ok(t.git.wait(20000))
t.eq(g.git("show", "HEAD:n.txt"), "0")
g.git("reset", "-q", "--hard", top)

g.git("branch", "changes")
g.git("reset", "-q", "--hard", top .. "~2")
show_log("changes")
select_both()
g.command("git.cherry_copy")
g.wait(function() return g.git("log", "-1", "--format=%s") == "One to two" end, "both commits are picked")
t.ok(t.git.wait(20000))
t.eq(g.git("log", "-3", "--format=%s"), "One to two\nZero to one\nZero")
g.git("reset", "-q", "--hard", top)

show_log()
select_both()
t.keys "W"
t.ok(t.git.wait(20000))
t.keys "c"
t.ok(t.git.wait(20000))
t.keys "c"
t.ok(t.git.wait(20000))
t.eq(g.git("ls-files", "--others", "--", "*.patch"), "0001-Zero-to-one.patch\n0002-One-to-two.patch", t.screen())
g.git("clean", "-qf")
