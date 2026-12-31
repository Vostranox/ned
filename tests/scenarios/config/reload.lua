-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Reloading settings replaces startup files and modules while active commands keep running.

local t = ned.test
t.area_keys()
local function write(name, source)
  t.lua(([[
    ned.spawn(function()
      ned.fs.write(ned.dirs.config .. "/" .. %q, %q, { create_parents = true })
    end)
  ]]):format(name, source))
  t.settle()
end
write("lua/user/greeting.lua", "module_runs = (module_runs or 0) + 1 return { text = 'hello' }")
local ok, err = t.config [[
  local greeting = require("user.greeting")
  ned.command.define("user.greet", {
    doc = "Insert the greeting.",
    run = function(cx) cx.buffer:insert(greeting.text) end,
  })
  ned.command.define("user.old", { doc = "Only the first init.lua has it.", run = function() end })
  ned.keymap.set("global", "<f5>", "user.greet")
  ned.opt.notify.timeout_ms = 1234
]]
t.ok(ok, err)
t.keys "<f5>"
t.expect_text("scratch", "hello")
t.eq(t.lua "return ned.opt.notify.timeout_ms", 1234, "init.lua set the option")

write("init.lua", [[
  local greeting = require("user.greeting")
  ned.command.define("user.shout", {
    doc = "Insert the greeting, loudly.",
    run = function(cx) cx.buffer:insert(greeting.text:upper()) end,
  })
  ned.keymap.set("global", "<f5>", "user.shout")
]])
t.keys "M-x settings.reload RET"
t.settle()
t.expect_echo "[ned] Configuration reloaded"
t.expect_messages "^%[ned%] Reloading the configuration$"
t.keys "<f5>"
t.expect_text("scratch", "helloHELLO")
t.eq(t.lua "return ned.help.describe('command', 'user.old')", nil, "a command init.lua no longer defines is gone")
t.eq(t.lua "return ned.keymap.lookup('<f5>').cmd", "user.shout", "the binding was replaced")
t.ok(t.lua "return ned.opt.notify.timeout_ms" ~= 1234, "an option init.lua no longer sets falls back")
t.eq(t.lua "return module_runs", 2, "the module init.lua requires ran again")

write("init.lua", [[
  ned.keymap.set("global", "<f5>", "user.broken")
  error("reload boom")
]])
t.keys "M-x settings.reload RET"
t.settle()
t.expect_echo "[ned][error] Reloading the configuration failed. Review Messages."
t.expect_messages "^%[ned%]%[error%] init%.lua:2: reload boom$"
t.keys "<f5>"
t.expect_echo "<f5> is undefined"

write("init.lua", [[ ned.keymap.set("global", "<f5>", "user.fixed")
  ned.command.define("user.fixed", { doc = "Insert a mark.", run = function(cx) cx.buffer:insert("!") end }) ]])
t.lua [[ ned.spawn(function() reloaded = ned.config.reload() end) ]]
t.settle()
t.eq(t.lua "return reloaded[1].unit .. ' ' .. reloaded[1].status", "init.lua ok", "ned.config.reload reports the units")
t.keys "<f5>"
t.expect_text("scratch", "helloHELLO!")

write("init.lua", [[
  ned.timer.after(1, function()
    ned.timer.every(10, function() ticks = (ticks or 0) + 1 end)
  end)
]])
for reload = 1, 2 do
  t.keys "M-x settings.reload RET"
  t.settle()
  t.advance(1)
  t.lua "ticks = 0"
  t.advance(10)
  t.eq(t.lua "return ticks", 1, "one ticker after reload " .. reload)
end

write("init.lua", [[
  ned.command.define("user.start", { doc = "Start work.", run = function()
    ned.env.set("NED_COMMAND_TEST", "running")
    ned.spawn(function() ned.sleep(10) finished = true end)
    ned.timer.after(10, function() fired = true end)
    ned.advice.add("worker", "status", { override = function() return "running" end })
  end })
  ned.keymap.set("global", "<f6>", function() ned.env.set("NED_KEY_TEST", "pressed") end)
]])
t.keys "M-x settings.reload RET"
t.settle()
t.lua [[ package.loaded.worker = { status = function() return "idle" end } ]]
write("init.lua", "")
t.keys "M-x user.start RET"
t.keys "<f6>"
t.keys "M-x settings.reload RET"
t.settle()
t.eq(t.lua "return ned.command.describe('user.start')", nil)
t.eq(t.lua "return ned.env.get('NED_COMMAND_TEST')", "running")
t.eq(t.lua "return ned.env.get('NED_KEY_TEST')", "pressed")
t.eq(t.lua "return require('worker').status()", "running")
t.eq(t.lua "return finished and fired", true)
