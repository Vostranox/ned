-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A stopped rebase can leave only an unmerged path, with no patch against our side.
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
for _, branch in ipairs { "topic", "replacement" } do
  r.git("switch", "-q", "-c", branch, "main")
  r.commit(branch, { ["a.txt"] = branch .. "\n" })
end
r.git("switch", "-q", "main")
r.git("rm", "-q", "a.txt")
r.commit("Delete a")
local function stop(branch)
  t.eq(t.git.git(r.dir, "rebase", "main", branch).code, 1)
  t.eq(r.git("show", ":3:a.txt"), branch)
end
local function at(row)
  local status = t.buffer "repo"
  local pos = assert(status:find(row, 1, true), status)
  t.lua(("ned.view.current():set_selections({%d})"):format(pos - 1))
end

stop "topic"
r.open()
t.keys "C-x g"
r.idle()
t.keys "c c"
r.echoes "Nothing staged (or unstaged)"
r.idle()

r.write("b.txt", "unrelated edit\n")
t.keys "g"
r.idle()
t.keys "M-2"
r.idle()
at "unmerged   a.txt"
t.keys "k"
r.echoes "a.txt has conflicts"
at "Unstaged changes (2)"
t.keys "k"
r.shows 'Discard unstaged changes in "b.txt"?'
t.keys "y"
r.idle()
t.ok((t.buffer "Messages"):find("Left a.txt alone (conflict)", 1, true))
t.eq(r.read "b.txt", "b\n")
t.eq(r.read "a.txt", "topic\n")
t.eq(r.git("show", ":3:a.txt"), "topic")

-- Replace only the incoming side before staging from the displayed row.
at "unmerged   a.txt"
r.git("rebase", "--abort")
stop "replacement"
t.keys "s"
r.echoes "a.txt changed since it was shown"
r.idle()
t.eq(r.git("show", ":3:a.txt"), "replacement")
