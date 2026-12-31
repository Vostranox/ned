-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- size: 120x30
-- ext: git

-- An octopus merge shows all parents and refs in the revision header.

local t = ned.test
t.scheme "ned-adv360"
local dir = t.git.fixture("demo")
local repo = t.git.open(dir)
t.open(dir .. "/a.txt")
t.git.wait(20000)
local function commit(message, ...)
  local args = { dir, "commit-tree", "main^{tree}", "-m", message }
  for _, parent in ipairs({ ... }) do
    table.insert(args, "-p")
    table.insert(args, parent)
  end
  local out = t.git.git((table.unpack or unpack)(args))
  t.eq(out.code, 0, out.stderr)
  return (out.stdout:gsub("%s+$", ""))
end
local side = commit("Add the side's work", "main")
local work = commit("Tidy the main line", "main")
local merge = commit("Merge branch 'side'", work, side)
local x1 = commit("Teach the parser tabs", merge)
local x2 = commit("Speed up the reader", merge)
local octopus = commit("Merge x1 and x2", merge, x1, x2)
t.eq(t.git.git(dir, "update-ref", "refs/heads/main", octopus).code, 0)
t.eq(t.git.git(dir, "tag", "v2", octopus).code, 0)
t.keys "M-x"
t.type "git.log_current"
t.keys "RET"
t.git.wait(20000)
t.keys "L"
t.keys "- g"
t.keys "- d"
t.keys "g"
for _ = 1, 200 do
  t.git.wait_idle(repo, 100)
  t.settle()
  if (t.buffer("log: demo") or ""):find("Initial commit", 1, true) then
    break
  end
end
t.keys "C-x 1"
local s = "\n" .. t.buffer("log: demo")
local at = s:find("\n%x%x%x%x%x%x%x [^\n]*Merge x1 and x2")
t.lua(("ned.view.current():set_selections({%d})"):format(at - 1))
t.keys "RET"
t.git.wait(20000)
t.keys "C-x 1"
t.git.wait(20000)
t.settle()
t.ok(t.screen():find("Speed up the reader", 1, true), t.screen())
