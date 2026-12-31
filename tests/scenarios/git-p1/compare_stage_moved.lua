-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

-- Another program changes only the index, before the open comparison can see it.
local t = ned.test
local s = dofile(t.root() .. "/tests/data/git/staging.lua")
local g = s.g
s.compare()
local before = t.buffer(s.side)
local file = g.dir .. "/other"
assert(io.open(file, "wb")):write("staged elsewhere\n"):close()
local oid = g.git("hash-object", "-w", "--no-filters", "other")
g.git("update-index", "--cacheinfo", "100644," .. oid .. ",a.txt")
s.insert "my edit"
g.wait(function() return t.buffer(s.copy) == "my edit\n" .. before end, "the local edit is kept")
g.wait(function() return t.buffer(s.side) == "staged elsewhere\n" end, "the side reads the changed entry")
t.eq(g.git("rev-parse", ":a.txt"), oid, "the other program's staged text stays")
s.insert "another edit"
g.wait(function() return s.staged() == "another edit\nstaged elsewhere\n" end, "edits use the new entry")
t.eq(t.buffer(s.copy), "my edit\n" .. before, "the earlier edit stays in its own document")
