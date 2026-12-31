-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local g = assert(loadfile(t.root() .. "/tests/data/git/prompt-at-point.lua"))("linear")
t.scheme "emacs"
for _, file in ipairs { "a", "b" } do t.file(g.dir .. "/" .. file, "old\ncontext\n") end
g.git("add", "a", "b")
g.git("commit", "-qm", "Two files")
for _, file in ipairs { "a", "b", "untracked" } do t.file(g.dir .. "/" .. file, "new\ncontext\n") end
g.command("git.status_dwim")
g.point("linear", "Untracked files")
t.keys "M-4"
g.point("linear", "modified   a")
for key, command in pairs {
  ["M-n"] = "section.forward_sibling", e = "git.compare_dwim", a = "git.apply",
  ["{"] = "diff.previous_file", ["}"] = "diff.next_file",
} do
  t.eq(t.lua(("return ned.keymap.lookup(%q).cmd"):format(key)), command, key)
end

g.point("linear", "\nUnstaged changes")
t.keys "k"
t.ok(t.git.wait(20000))
t.eq(t.lua("return ned.buffer.current().name"), "linear", "No files to discard on a separator")
t.keys "s"
t.ok(t.git.wait(20000))
t.eq(g.git("diff", "--cached", "--name-only"), "", "The separator stages no files")
g.point("linear", "Untracked files")
t.keys "<end> s"
g.wait(function() return g.git("diff", "--cached", "--name-only") == "untracked" end,
  "End on the heading still stages its files")

g.point("linear", "-old\n")
t.keys "<down> TAB"
t.ok(t.git.wait(20000))
t.ok(t.lua [[
  local v = ned.view.current()
  return v.buffer:line(v.buffer:line_col(v:selections()[1].head).line):match("^@@") ~= nil
]], "Folding a hunk lands on its own heading")
