-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Independent commands can queue, but the second hook must not close a cycle.
local t = ned.test
t.open(t.file("a.txt", "a\n"))
t.open(t.file("b.txt", "b\n"))
t.settle()
local ok, err = t.config [[
  local a, b = ned.buffer.get("a.txt"), ned.buffer.get("b.txt")
  local other = { [a.id] = b, [b.id] = a }
  started, finished, refused = 0, 0, 0
  ned.on("buffer.pre_save", function(ev)
    started = started + 1
    for _ = 1, 500 do
      if started >= 2 then break end
      ned.sleep(10)
    end
    assert(started >= 2, "both saves reached the hook")
    local target = other[ev.buffer.id]
    local saved, why = pcall(function() target:save() end)
    if not saved then
      refusal = why.message
      refused = refused + 1
    end
  end)
  for name, buffer in pairs({ a = a, b = b }) do
    ned.command.define("test.save_" .. name, {
      doc = "Save the test file.",
      run = function()
        buffer:save()
        finished = finished + 1
      end,
    })
  end
]]
t.ok(ok, err)
t.lua [[
  for _, name in ipairs({ "a", "b" }) do
    ned.buffer.get(name .. ".txt"):insert(0, "new ")
    ned.spawn(function() ned.command.run("test.save_" .. name) end)
  end
]]
t.settle()
t.eq(t.lua("return started"), 2)
t.eq(t.lua("return finished"), 2)
t.eq(t.lua("return refused"), 1)
t.eq(t.lua("return refusal"), "A buffer.pre_save hook cannot save the buffer it runs for")
