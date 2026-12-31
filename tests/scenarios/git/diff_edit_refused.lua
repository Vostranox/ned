-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

-- One field is stale. Finishing must leave both fields available to abort.
local t = ned.test
t.scheme "ned-adv360"
t.resize(100, 32)
local dir = t.git.fixture("demo")
t.open(dir .. "/a.txt")
t.git.wait(20000)
t.keys "M-x"
t.type "git.diff_unstaged"
t.keys "RET"
t.ok(t.git.wait(20000))
t.settle()
local original = t.buffer("diff: demo")
local function start_of(line)
  local at = assert(t.buffer("diff: demo"):find("\n" .. line .. "\n", 1, true))
  return at + 1
end
local at = start_of("+line 3 changed")
t.lua(("ned.view.current():set_selections({%d})"):format(at))
t.keys "M-a"
t.settle()
t.lua [[
  local file = ned.buffer.get("a.txt")
  file:insert(file:text():find("line 3 changed", 1, true) - 1, "outside ")
]]
t.settle()
local outside = t.buffer("a.txt")
t.lua(("ned.buffer.current():insert(%d, 'mine ')"):format(at))
t.settle()
t.eq(t.buffer("a.txt"), outside)
t.lua(("ned.buffer.current():insert(%d, 'also ')"):format(start_of(" line 4")))
t.settle()

t.keys "C-x C-s"
t.settle()
t.expect_echo("Applied 1 edits, 1 refused")
t.ok(not t.lua "return ned.buffer.current().read_only")
t.ok(t.buffer("diff: demo"):find("+mine line 3 changed", 1, true))
t.ok(t.buffer("a.txt"):find("also line 4", 1, true))
t.ok(t.lua "return ned.buffer.get('a.txt').modified")
t.keys "C-c C-k"
t.settle()
t.eq(t.buffer("diff: demo"), original)
t.eq(t.buffer("a.txt"), outside)
t.ok(t.lua "return ned.buffer.get('a.txt').modified")
