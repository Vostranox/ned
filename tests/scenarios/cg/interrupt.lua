-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- An interrupt stops busy Lua commands within 50 ms and leaves the VM usable.

local t = ned.test
t.area_keys()

local function busy()
  local cg = t.interrupt_when_busy(30)
  t.keys "<f5>"
  t.expect_stopped_within(cg, 50)
  t.expect_echo "Cancelled"
end

local rows = {
  {
    name = "spin",
    body = [[
      local x = 0
      while true do x = x + 1 end
    ]],
    stop = function()
      busy()
      t.expect_screen "busy_loop"
    end,
  },
  {
    name = "spin_later",
    body = [[
      ned.sleep(5)
      local x = 0
      while true do x = x + 1 end
    ]],
    stop = function()
      t.keys "<f5>"
      local cg = t.interrupt_when_busy(30)
      t.advance(5)
      t.expect_stopped_within(cg, 50)
      t.expect_echo "Cancelled"
    end,
  },
  {
    name = "spawn_spin",
    body = [[
      ned.spawn(function()
        local x = 0
        while true do x = x + 1 end
      end, { name = "test.spinner" })
    ]],
    stop = busy,
  },
  {
    -- Lua keeps hooks per coroutine, so each parent must be armed as the error unwinds.
    name = "nested_spin",
    body = [[
      local outer = coroutine.wrap(function()
        local inner = coroutine.wrap(function()
          local x = 0
          while true do x = x + 1 end
        end)
        inner()
      end)
      outer()
    ]],
    stop = busy,
  },
  {
    -- The stop hook stays armed past pcall until the outermost Lua frame returns.
    name = "pcall_spin",
    body = [[
      while true do
        pcall(function()
          local x = 0
          for i = 1, 1000000 do x = x + i end
        end)
        pcall(error, "swallowed")
      end
    ]],
    stop = busy,
  },
  {
    name = "scan",
    body = "ned.__test.scan(60000)",
    stop = busy,
  },
  {
    name = "tick",
    body = [[
      while true do
        ned.sleep(5)
        ticks = ticks + 1
      end
    ]],
    stop = function()
      t.keys "<f5>"
      t.advance(5)
      t.advance(5)
      t.eq(t.lua "return ticks", 2, "the loop ticks with the editor's clock")
      t.interrupt()
      t.expect_echo "Cancelled"
      t.advance(50)
      t.eq(t.lua "return ticks", 2, "the loop stopped")
    end,
  },
}

local config = {
  [[
    ticks = 0
    ned.command.define("test.ok", { doc = "Insert ok.", run = function(cx) cx.buffer:insert("ok") end })
    ned.keymap.set("global", "<f6>", "test.ok")
  ]],
}
for _, row in ipairs(rows) do
  config[#config + 1] = ("ned.command.define(%q, { doc = 'Run until C-g.', run = function() %s end })"):format(
    "test." .. row.name, row.body)
end
local ok, err = t.config(table.concat(config, "\n"))
t.ok(ok, err)

local armed = t.interrupt_mechanism()
local expected = os.getenv("NED_TEST_INTERRUPT")
if expected then
  t.eq(armed, expected, "the mechanism armed")
else
  t.ok(armed ~= nil, "a mechanism is armed")
end

for _, row in ipairs(rows) do
  t.lua(([[
    ned.message("-")
    local b = ned.buffer.current()
    b:replace(0, b:len(), "")
    ned.keymap.set("global", "<f5>", "test.%s")
  ]]):format(row.name))
  row.stop()
  t.eq(t.lua "return 40 + 2", 42, row.name .. ": the VM answers")
  t.keys "<f6>"
  t.expect_text("scratch", "ok", row.name)
end
