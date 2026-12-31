-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Resolving a conflict uses the exact path bytes even when two names look identical.
-- ext: git, proc

local t = ned.test
if t.windows then return end
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
local odd, twin = "caf\xe9.txt", "caf\u{fffd}.txt"
-- macOS refuses file names that are not UTF-8.
local probe = io.open(r.dir .. "/" .. odd, "wb")
if not probe then return end
probe:close()
r.commit("Two names", { [odd] = "one\n", [twin] = "one\n" })
r.git("switch", "-q", "-c", "topic")
r.commit("On topic", { [odd] = "topic\n", [twin] = "topic\n" })
r.git("switch", "-q", "main")
r.commit("On main", { [odd] = "main\n", [twin] = "main\n" })
t.eq(t.git.git(r.dir, "merge", "-q", "topic").code, 1, "the merge stops on both")
local before = r.read(twin)
t.eq(r.read(odd), before)
r.open()
t.keys "C-x g"
r.idle()

local function status() return "\n" .. (t.buffer "repo" or "") end
local function select_at(pos)
  t.lua(("ned.view.current():set_selections({%d})"):format((status():sub(1, pos):match ".*\n()" or 1) - 2))
end
-- Git lists the byte below the replacement character's bytes first.
local function first_file() return status():find("\n[^\n]*caf", 1) end
for _ = 1, 3 do
  if status():find("topic\n", 1, true) then break end
  select_at((first_file() or status():find("Unstaged changes", 1, true)) + 1)
  t.keys "TAB"
  r.idle()
  t.settle()
end
local at = assert(status():find("[+ ]+topic\n"), status())
select_at(at + 1)
r.run "git.conflict_keep_lower"
r.eventually(function() return r.read(odd) ~= before or r.read(twin) ~= before end, "a conflict is resolved")
r.idle()
t.eq(r.read(twin), before, "the other file is untouched")
t.eq(r.read(odd), "topic\n", "the file at point is resolved")
