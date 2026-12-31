-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
t.lua [[ ned.opt.git.diff_text = "git" ]]
local g = dofile(t.root() .. "/tests/data/git/prompt-at-point.lua")
local name = "diff: demo"
g.command("git.diff")
t.keys "- -"
t.type "a.txt"
t.keys "M-RET u"
g.point(name, "+line 3 changed")
t.ok(not t.buffer(name):find("b.py", 1, true), "the Diff menu filters the initial query")
t.keys "D F"
g.point(name, "modified   b.py")
g.command("git.diff_unstaged")
g.point(name, "+line 3 changed")
g.command("git.diff_toggle_file_filter")
g.selected("a.txt")
t.keys "RET"
g.wait(function()
  local text = t.buffer(name) or ""
  return text:find("+line 3 changed", 1, true) and not text:find("b.py", 1, true)
end, "the filter shows only a.txt")
g.point(name, "+line 3 changed")
g.command("git.stage")
g.wait(function() return g.git("diff", "--cached", "--", "a.txt"):find("+line 3 changed", 1, true) end,
  "the filtered hunk was staged")
t.ok(g.git("diff", "--", "a.txt"):find("+line 30 changed", 1, true), "the other hunk stayed unstaged")
g.command("git.diff_toggle_file_filter")
g.point(name, "modified   b.py")
g.command("git.stage")
g.wait(function() return g.git("diff", "--", "b.py") == "" end, "the unfiltered file was staged")

g.command("git.diff_staged")
g.point(name, "+line 3 changed")
g.command("git.diff_toggle_file_filter")
g.selected("a.txt")
t.keys "RET"
g.wait(function()
  local text = t.buffer(name) or ""
  return text:find("a.txt |", 1, true) and not text:find("b.py", 1, true)
end, "only a.txt is in the staged diffstat")
g.point(name, "a.txt |")
t.keys "RET"
g.wait(function()
  return t.lua [[
    local b, v = ned.buffer.current(), ned.view.current()
    return b.name == "diff: demo" and b:line(b:line_col(v:selections()[1].head).line):find("modified   a.txt", 1, true) ~= nil
  ]]
end, "visiting the stat jumps to the heading")
t.keys "RET"
g.point("a.txt @ index", "line 3 changed")
t.ok(not t.buffer("a.txt @ index"):find("line 30 changed", 1, true), "the heading visits the staged version")
