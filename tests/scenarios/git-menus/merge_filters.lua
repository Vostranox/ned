-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.git("switch", "-qc", "topic")
r.commit("Topic", { ["a.txt"] = "new\n" })
r.git("switch", "-q", "main")
r.open()
r.run "git.status_dwim"
r.idle()
for _, key in ipairs { "m", "n" } do
  t.keys("y - " .. key .. " y")
  r.idle()
  local refs = t.buffer("refs: repo")
  t.eq(refs:find("topic", 1, true) ~= nil, key == "n", refs)
  t.eq(refs:find("main", 1, true) ~= nil, key == "m", refs)
  t.keys "q"
  r.idle()
end
