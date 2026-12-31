-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
local patches = {}
for _, name in ipairs { "a", "b", "c", "d", "e", "f", "g" } do
  r.commit(name, { [name] = name .. "\n" })
  patches[name] = r.git("format-patch", "-1", "--stdout") .. "\n"
end
r.git("reset", "--hard", "HEAD~7")
for name, patch in pairs(patches) do r.write(name .. ".patch", patch) end
r.write("a.txt", "local edit\n")
r.open()
r.run "git.status_dwim"
r.idle()
t.keys "M-4"
r.idle()

local function at(text, start)
  return assert(t.buffer("repo"):find(text, start or 1, true)) - 1
end
local function go(pos)
  t.lua(("ned.view.current():set_selections({%d})"):format(pos))
end
local function mark(pos)
  go(pos)
  t.keys ";"
  r.idle()
end
local function apply(first, after)
  t.lua(("ned.view.current():set_selections({{mark=%d,head=%d}}, {region='active'})")
    :format(at(first), at(after)))
  t.keys "w w"
  r.idle()
end

mark(at("Base", at("Recent commits")))
apply("a.patch", "c.patch")
t.eq(r.git("log", "--format=%s"), "b\na\nBase", "a commit mark leaves the patch region usable")
t.keys "M-U"
mark(at("@@"))
apply("c.patch", "e.patch")
t.eq(r.git("log", "-2", "--format=%s"), "d\nc", "a hunk mark leaves the patch region usable")
t.keys "M-U"
mark(at("f.patch"))
mark(at("e.patch"))
apply("g.patch", "Unstaged changes")
t.eq(r.git("log", "-2", "--format=%s"), "f\ne", "Apply takes marked patches in buffer order")
go(at("modified   a.txt"))
t.keys "s"
r.idle()
t.eq(r.git("diff", "--cached", "--name-only"), "a.txt", "Stage no longer targets the applied mail")
