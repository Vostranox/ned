-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local g = assert(loadfile(t.root() .. "/tests/data/git/prompt-at-point.lua"))("linear")
local git = g.git
t.scheme "emacs"
t.resize(160, 48)
t.lua [[ned.opt.git.side_by_side = "never"]]
local function write(path, text) t.file(g.dir .. "/" .. path, text) end
local function read(path)
  local file = assert(io.open(g.dir .. "/" .. path, "r"))
  local contents = file:read("*a")
  file:close()
  return contents
end
local function keys(seq)
  t.keys(seq)
  t.ok(t.git.wait(20000), seq)
  t.settle()
end

local gap = "\n1\n2\n3\n4\n5\n6\n7\n8\n9\n"
local function alpha(first, last) return "start\n" .. first .. gap .. last .. "\nend\n" end
local beta = "before\nold B\nafter\n"
local gamma = "header\nold\nmiddle\nold\n"
write("alpha", alpha("old A", "old Z"))
write("beta", beta)
write("gamma", gamma)
git("add", "alpha", "beta", "gamma")
git("commit", "-qm", "Before")
write("alpha", alpha("new A", "new Z"))
write("beta", "before\nnew B\nafter\n")

g.command("git.status")
g.point("linear", "Unstaged changes (2)")
keys("M-4")
g.point("linear", "+new B")
local status = t.buffer("linear")
local separator = assert(status:find("\n\n", status:find("+new B", 1, true), true))
t.lua(("ned.view.current():set_selections({%d})"):format(separator))
keys("s")
t.eq(git("diff", "--cached"), "", "the list separator selects no changes")

write("gamma", "header\nnew\nmiddle\nold\n")
git("commit", "-qam", "Three files")
g.command("git.log_current")
g.point("log: linear", "Three files")
keys("RET")
local rev = "revision: linear"
g.point(rev, "+new Z")
local function apply(a, b)
  t.lua(('ned.view.current():set_selections({{mark=%d, head=%d}}, {region="active"})'):format(a, b))
  keys("h a")
  t.eq(git("diff", "--cached"), "")
end
local function check(from, to, a, b, c)
  local text = t.buffer(rev)
  for _, backwards in ipairs { false, true } do
    git("restore", "--source=HEAD^", "--worktree", "--", "alpha", "beta", "gamma")
    local start = assert(text:find(from, 1, true)) - 1
    local stop = assert(text:find(to, start + 1, true)) - 1
    if backwards then start, stop = stop, start end
    apply(start, stop)
    t.eq(read("alpha"), a, from)
    t.eq(read("beta"), b, to)
    t.eq(read("gamma"), c, from)
  end
end

check("gamma |", "@@ -1,", alpha("new A", "new Z"), beta, "header\nnew\nmiddle\nold\n")
check("+new A", " 9\n", alpha("old A\nnew A", "old Z"), beta, gamma)
check("+new A", "+new Z", "start\nold A\nnew A" .. gap .. "end\n", beta, gamma)
check("+new Z", "-old B", alpha("old A", "old Z\nnew Z"), beta, gamma)
check("+new Z", "+new B", alpha("old A", "old Z\nnew Z"), "before\nafter\n", gamma)

-- A one-line trace has no context. The last line also reads "old".
git("restore", "--worktree", "--", "gamma")
t.open(g.dir .. "/gamma")
t.lua [[ned.view.current():set_selections({7})]]
g.command("git.log_trace")
g.point("log: linear", "+new\n")
local added = assert(t.buffer("log: linear"):find("+new\n", 1, true)) - 1
git("restore", "--source=HEAD^", "--worktree", "--", "gamma")
apply(added, added + 5)
t.eq(read("gamma"), "header\nold\nnew\nmiddle\nold\n")
