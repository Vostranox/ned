-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A save hook outlasts the script that asked to leave an edited diff.
-- ext: git

local t = ned.test
local dir = t.git.fixture("demo")
t.open(dir .. "/a.txt")
t.git.wait(20000)
t.keys "M-x"
t.type "git.diff_unstaged"
t.keys "RET"
t.git.wait(20000)
t.settle()
t.lua [[
  local text = ned.buffer.current():text()
  ned.view.current():set_selections { text:find("+line 3 changed", 1, true) }
]]
t.keys "C-x C-q"
t.settle()
t.ok((t.echo() or ""):find "^Editing ", tostring(t.echo()))
t.lua [[
  local buf = ned.buffer.current()
  buf:insert(ned.view.current():selections()[1].head, "X")
]]
t.settle()
t.ok(t.buffer("a.txt"):find("Xline 3 changed", 1, true), t.buffer "a.txt")
t.lua [[
  ned.on("buffer.pre_save", function()
    saving = true
    asked:cancel()
    ned.sleep(5000)
    hook_finished = true
  end)
  ned.command.define("test.leave_and_go", { doc = "Test.", run = function()
    asked = ned.spawn(function() ned.command.run "diff.edit_toggle" end)
    pcall(asked.await, asked)
  end })
  ned.spawn(function() ned.command.run "test.leave_and_go" end)
]]
-- Wait for file I/O without advancing the hook's clock.
local repo = t.git.open(dir)
local function wait_for(condition)
  for _ = 1, 100 do
    if t.lua(condition) then return true end
    t.git.wait_idle(repo, 100)
  end
  return t.lua(condition)
end
t.ok(wait_for "return saving", "the pre-save hook started")
t.advance(3000)
t.ok(t.lua "return asked.done and not hook_finished", "the wait ended during the save")
t.advance(2000)
t.ok(t.lua "return hook_finished", "the pre-save hook finished")
t.ok(wait_for "return ned.buffer.get('a.txt').modified == false", "the file is saved")
t.ok(t.git.wait(20000), "the diff settled")
t.settle()
t.ok(t.lua "return ned.buffer.current().read_only", "diff editing ended")
t.ok(t.buffer("a.txt"):find("Xline 3 changed", 1, true), t.buffer "a.txt")
local f = assert(io.open(dir .. "/a.txt"))
t.ok(f:read("a"):find("Xline 3 changed\n", 1, true))
f:close()
