-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Resolving a conflict from status must still target the displayed conflict after buffer edits.
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
local lines = {}
for n = 1, 40 do lines[n] = "line " .. n end
local function change(branch)
  lines[2], lines[30] = "line 2 on " .. branch, "line 30 on " .. branch
  r.commit("On " .. branch, { ["c.txt"] = table.concat(lines, "\n") .. "\n" })
end
r.commit("Lines", { ["c.txt"] = table.concat(lines, "\n") .. "\n" })
r.git("switch", "-q", "-c", "topic")
change "topic"
r.git("switch", "-q", "main")
change "main"
t.eq(t.git.git(r.dir, "merge", "-q", "topic").code, 1, "the merge stops on its conflicts")
local before = r.read "c.txt"
r.open()
t.keys "C-x g"
r.idle()

local function status() return "\n" .. (t.buffer "repo" or "") end
local function at(needle)
  local s = status()
  local found = assert(s:find(needle, 1, true), s)
  t.lua(("ned.view.current():set_selections({%d})"):format((s:sub(1, found):match ".*\n()" or 1) - 2))
end
for _ = 1, 3 do
  if status():find("line 30 on topic", 1, true) then break end
  at(status():find "\n[%w ]*c%.txt" and "c.txt" or "Unstaged changes")
  t.keys "TAB"
  r.idle()
  t.settle()
end

-- The first conflict moved to the second one's disk position.
local _, first = before:sub(1, before:find("line 2 on topic", 1, true)):gsub("\n", "")
local _, second = before:sub(1, before:find("line 30 on topic", 1, true)):gsub("\n", "")
t.open(r.dir .. "/c.txt")
t.lua(([[ ned.buffer.current():insert(0, string.rep("mine\n", %d)) ]]):format(second - first))
t.settle()
local edited = t.buffer "c.txt"
t.lua [[ ned.window.current():set_buffer(ned.buffer.get("repo")) ]]
t.settle()
at "line 30 on topic"
r.run "git.conflict_keep_lower"
r.echoes "c.txt has unsaved changes"
r.idle()
t.eq(r.read "c.txt", before, "nothing was saved")
t.eq(t.buffer "c.txt", edited, "and the buffer is as it was")

local function kill()
  t.lua [[ ned.spawn(function() ned.buffer.get("c.txt"):kill() end) ]]
  t.settle()
end
kill()
if not t.windows then
  t.symlink(r.dir, r.top .. "/alias")
  t.open(r.top .. "/alias/c.txt")
  t.lua [[ ned.buffer.current():insert(0, "typed through the link\n") ]]
  t.settle()
  edited = t.buffer "c.txt"
  t.lua [[ ned.window.current():set_buffer(ned.buffer.get("repo")) ]]
  t.settle()
  at "line 30 on topic"
  r.run "git.conflict_keep_lower"
  r.echoes "c.txt has unsaved changes"
  r.idle()
  t.eq(t.buffer "c.txt", edited, "the buffer opened through a link keeps its text")
  t.eq(r.read "c.txt", before)
  kill()
end
at "line 30 on topic"
r.run "git.conflict_keep_lower"
r.eventually(function() return not r.read("c.txt"):find("line 30 on main", 1, true) end, "the conflict shown is resolved")
t.ok(r.read("c.txt"):find("line 2 on main", 1, true), "and only that one")
r.eventually(function() return t.buffer "c.txt" == nil end, "the buffer the command opened goes again")
