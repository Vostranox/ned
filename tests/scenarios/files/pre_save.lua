-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A save started outside a command can run a command in a separate task from its hook.
local t = ned.test
local path = t.file("hook.txt", "one\n")
t.open "hook.txt"
local ok, err = t.config [[
  ned.on("buffer.pre_save", function()
    if finished then ned.buffer.current():insert(0, "hook ") end
    local saved, why = pcall(ned.command.run, "file.save")
    nested = saved and "saved" or why.message
  end)
]]
t.ok(ok, err)
t.lua [[
  local b = ned.buffer.current()
  b:insert("first ")
  ned.spawn(function()
    b:save()
    finished = true
  end)
]]
t.settle()
t.eq(t.lua "return nested", "A buffer.pre_save hook cannot save the buffer it runs for")
t.eq(t.lua "return finished", true, "the outer save finishes")

t.lua [[ ned.buffer.current():insert(0, "second ") ]]
t.lua [[ ned.spawn(function() ned.command.run("file.save") end) ]]
t.settle()
local file = assert(io.open(path, "rb"))
t.eq(file:read("a"), "hook second first one\n", "a caught refusal keeps the hook's earlier edit")
file:close()
