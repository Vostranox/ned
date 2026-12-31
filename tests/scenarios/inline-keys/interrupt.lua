-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- The configured interrupt key stops busy Lua and Rust work and still respects key prefixes.

local t = ned.test

local function interrupt(key)
  local stop = t.interrupt_when_busy(30)
  local ok, err = t.config("while true do end", "spin.lua")
  t.ok(stop:fired(), "the user interrupt won over the watchdog")
  t.ok(not ok, "interrupted the load")
  local message = "spin.lua: interrupted (" .. key .. "); rolled back: nothing"
  t.ok(err:find(message, 1, true), err)
  t.expect_messages((message:gsub("(%W)", "%%%1")))
  t.eq(stop:key(), key)

  local scan = t.interrupt_when_busy(30)
  local ran, why = pcall(t.lua, "ned.__test.scan(5000)")
  t.ok(scan:fired() and not ran, "interrupted the Rust scan")
  t.ok(tostring(why):find("interrupted (" .. key .. ")", 1, true), tostring(why))

  local raised, reason = pcall(t.lua, [[error(ned.Error { kind = "quit", message = "cancelled by the caller" })]])
  t.ok(not raised and tostring(reason):find("interrupted (" .. key .. ")", 1, true), tostring(reason))
end

local dir = t.lua "return ned.dirs.config" .. "/keys/"
t.file(dir .. "one.lua", [[
return { maps = { global = { ESC = "keyboard.quit_dwim" } } }
]])
t.file(dir .. "two.lua", [[
return { inherits = "one", options = { ["keys.interrupt_keys"] = { "ESC", "C-g" } } }
]])
t.scheme "one"
t.eq(t.lua [[ return ned.keymap.lookup("ESC").cmd ]], "keyboard.quit_dwim")
t.eq(t.lua [[ return table.concat(ned.opt.keys.interrupt_keys, ",") ]], "C-g")
interrupt "C-g"

t.scheme "two"
t.eq(t.lua [[ return table.concat(ned.opt.keys.interrupt_keys, ",") ]], "ESC,C-g")
interrupt "ESC"

local ok, why = t.config [[ ned.opt.keys.interrupt_keys = { "<f7>", "<f8>" } ]]
t.ok(ok, why)
for _, bad in ipairs {
  { "{}", "at least one interrupt key" },
  { '{ "ESC", "C-x C-f" }', "single keys" },
  { '{ "<mouse-1>" }', "keyboard key" },
  { '{ "ESC", "C-<mouse-1>" }', "keyboard key" },
  { '{ "S-1" }', "keyboard key" },
  { '{ "S-<backtab>" }', "keyboard key" },
  { '{ "ESC", "C-S-<backtab>" }', "keyboard key" },
} do
  local accepted, message = pcall(t.lua, "ned.opt.keys.interrupt_keys = " .. bad[1])
  t.ok(not accepted and tostring(message):find(bad[2], 1, true), tostring(message))
  t.eq(t.lua [[ return table.concat(ned.opt.keys.interrupt_keys, ",") ]], "<f7>,<f8>")
end
interrupt "<f7>"

t.area_keys()
t.lua [[
  ned.keys.set("global", "C-x C-g", "move.buffer_start")
  ned.keys.set("global", "<f8>", "move.buffer_start")
]]
t.type "ab"
t.keys "C-x <f8>"
t.expect_echo "Cancelled"
t.keys "C-u C-x <f8>"
t.expect_echo "Cancelled"
t.type "c"
t.eq(t.lua "return ned.buffer.current():text()", "abc")
t.keys "C-x C-g"
t.type "d"
t.eq(t.lua "return ned.buffer.current():text()", "dabc")
