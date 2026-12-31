-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc

-- The tag and trust warning belong to the header fold.
local t = ned.test
t.scheme "ned-adv360"
t.resize(140, 32)
t.lua "ned.opt.git.gutter = false"
local dir = t.git.fixture("demo")
t.eq(t.git.git(dir, "config", "core.fsmonitor", "unused-monitor").code, 0)
-- Register the repository before waiting for its status and staging views.
t.git.open(dir)
t.open(dir .. "/a.txt")
for _, command in ipairs {"git.status_dwim", "git.staging"} do
  t.keys("M-x " .. command .. " RET")
  t.ok(t.git.wait(20000))
  local text = t.lua "return ned.buffer.current():text()"
  for _, row in ipairs {"Tag:", "Blocked:"} do
    local at = assert(text:find(row, 1, true))
    t.lua(("ned.view.current():set_selections({%d})"):format(at - 1))
    t.keys "TAB"
    t.settle()
    local folded = t.screen()
    t.ok(folded:find("Head", 1, true) and not folded:find("v1.0", 1, true)
      and not folded:find("core.fsmonitor", 1, true), folded)
    t.keys "TAB"
    t.settle()
    t.ok(t.screen():find("v1.0", 1, true) and t.screen():find("core.fsmonitor", 1, true), t.screen())
  end
end
