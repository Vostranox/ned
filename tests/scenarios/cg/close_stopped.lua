-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- An interrupt skips close handlers because Lua disables hooks on a coroutine killed by a hook.
-- requires: lua54 (`<close>`, `coroutine.close`)

local t = ned.test
t.area_keys()
t.config [[
  ran = {}
  local function runaway(name)
    return setmetatable({}, { __close = function() ran[#ran + 1] = name; while true do end end })
  end
  ned.command.define("test.spin_with_close", {
    doc = "Spin with a pending close handler that spins too.",
    run = function()
      local guard <close> = runaway("command")
      while true do end
    end,
  })
  ned.command.define("test.spin_in_coroutine", {
    doc = "Spin in a coroutine with a pending close handler that spins too.",
    run = function()
      killed = coroutine.create(function()
        local guard <close> = runaway("coroutine")
        while true do end
      end)
      coroutine.resume(killed)
    end,
  })
  ned.command.define("test.close_stopped", {
    doc = "Close the coroutine C-g killed.",
    run = function() closed = { coroutine.close(killed) } end,
  })
  ned.command.define("test.ok", { doc = "Insert ok.", run = function(cx) cx.buffer:insert("ok") end })
  ned.keymap.set("global", "<f5>", "test.spin_with_close")
  ned.keymap.set("global", "<f6>", "test.spin_in_coroutine")
  ned.keymap.set("global", "<f7>", "test.close_stopped")
  ned.keymap.set("global", "<f8>", "test.ok")
]]
local cg = t.interrupt_when_busy(30)
t.keys "<f5>"
t.expect_stopped_within(cg, 50)
t.expect_echo "Cancelled"
t.interrupt()
t.expect_echo "Cancelled"

local function stop_coroutine()
  local stop = t.interrupt_when_busy(30)
  t.keys "<f6>"
  t.expect_stopped_within(stop, 50)
  t.expect_echo "Cancelled"
end

local function close_stopped(key)
  t.keys "<f7>"
  t.eq(t.lua "return closed[1]", false, "closing a killed coroutine fails")
  t.eq(t.lua "return closed[2]", "interrupted (" .. key .. ")", "with the error that stopped it")
  t.eq(t.lua "return #ran", 0, "no close handler of a killed coroutine ran")
end

t.lua [[ ned.keys.set("global", "<f9>", "keyboard.quit_dwim") ]]
stop_coroutine()
t.scheme "emacs"
close_stopped("C-g")

t.lua [[ ned.opt.keys.interrupt_keys = { "<f9>" } ]]
stop_coroutine()
t.lua [[ ned.option.reset("keys.interrupt_keys") ]]
close_stopped("<f9>")

t.eq(t.lua "return 40 + 2", 42, "the VM answers")
t.keys "<f8>"
t.eq(t.lua "return ned.buffer.current():text()", "ok")
