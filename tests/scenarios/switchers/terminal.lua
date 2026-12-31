-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: term

-- `terminal.switch` and `live.switch` choose among the same terminals.

local t = ned.test
t.scheme "ned-adv360"
local check, _, check_shared = dofile(t.root() .. "/tests/scenarios/switchers/support/layouts.lua")

local argv = t.source(t.script("read answer", "$answer = [Console]::ReadLine()"))
t.lua("argv = " .. argv)
t.lua [[ edit = ned.view.current() ]]
local entries = {}
for _, name in ipairs { "mru-a", "mru-b", "mru-c" } do
  t.lua(([[ last = ned.terminal.open { name = %q, cmd = argv, placement = "hidden" }:buffer() ]]):format(name))
  t.settle()
  entries[#entries + 1] = t.lua("return last.name")
end
local commands = { "terminal.switch", "live.switch" }
for _, command in ipairs(commands) do
  check(command, function()
    for _, name in ipairs(entries) do
      t.lua(("edit:set_buffer(ned.buffer.get(%q))"):format(name))
      t.settle()
    end
    return entries[2]
  end, function(name) t.eq(t.lua("return ned.buffer.current().name"), name) end)
end

for _, command in ipairs(commands) do
  check_shared(command, entries[2])
  t.lua [[ ned.space.switch("main"); ned.space.kill("work") ]]
  t.settle()
end

t.lua [[
  ned.opt.space.buffers = "shared"
  ned.space.switch("work")
  ned.space.add_buffer(ned.buffer.get("mru-a"), "work")
]]
t.keys "M-x terminal.switch RET"
t.settle()
t.eq(t.lua("return ned.picker.session().current"), "mru-a")
t.keys "C-g"
t.lua [[ ned.opt.space.buffers = "own" ]]
t.keys "M-x live.switch RET mru-b RET"
t.settle()
t.eq(t.lua("return ned.buffer.current().name"), "mru-b")
