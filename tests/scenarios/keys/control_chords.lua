-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A fallback applies only when the original chord has no binding.
local t = ned.test
local dir = t.lua "return ned.dirs.config"
t.file(dir .. "/keys/plain.lua", [[
return { areas = require "ned.keys.areas", maps = { global = {
  TAB = "move.right", RET = "edit.newline", ["M-TAB"] = "move.up", ["C-e"] = "move.line_end",
  ["C-x C-f"] = "file.find",
} } }
]])
t.file(dir .. "/keys/tab.lua", [[
return { inherits = "plain", options = { ["keys.fallbacks"] = { ["C-i"] = "TAB" } } }
]])
t.file(dir .. "/keys/several.lua", [[
return { inherits = "plain", options = { ["keys.fallbacks"] = {
  ["C-m"] = "RET", ["C-i"] = "TAB", ["C-["] = "ESC", ["C-M-i"] = "M-TAB",
} } }
]])
t.scheme "tab"
t.file("a.txt", "one\n")
t.open "a.txt"

local function runs(keys)
  return t.lua(([[ return ned.keymap.lookup(%q).cmd ]]):format(keys))
end
local function names_a_key(keys)
  return t.lua(([[ return (pcall(ned.keymap.lookup, %q)) ]]):format(keys))
end

t.ok(runs "TAB" ~= nil, "TAB runs a command")
t.eq(runs "C-i", runs "TAB", "C-i is TAB in the tab scheme")
t.eq(runs "C-m", nil, "C-m is free in the tab scheme")
t.eq(runs "C-[", nil, "C-[ is free in the tab scheme")
t.eq(t.lua [[ return ned.option.get("keys.fallbacks")["C-i"] ]], "TAB", "the scheme's keys.fallbacks")
for _, gone in ipairs { "<return>", "<tab>", "<escape>", "C-<return>", "S-<tab>" } do
  t.eq(names_a_key(gone), false, gone .. " is no key name")
end
t.eq(names_a_key "C-RET", true, "C-RET is Control+Return")

local tab = runs "TAB"
t.lua [[ ned.keymap.set("global-override", "C-i", "move.down") ]]
t.eq(runs "C-i", "move.down", "C-i bound itself")
t.eq(runs "TAB", tab, "TAB untouched")
t.lua [[ ned.keymap.set("global-override", "C-i", false) ]]
t.eq(runs "C-i", tab, "unbound again, C-i falls back to TAB")

local refused = t.lua [[
  local ok, err = pcall(ned.option.set, "keys.fallbacks", { ["C-x C-i"] = "TAB" })
  return ok and "set" or tostring(err)
]]
t.ok(refused:find("is not one key", 1, true), refused)
t.ok(not refused:find("keys.fallbacks: keys.fallbacks", 1, true), "the option is named once: " .. refused)

local ok, err = t.config [[
  ned.opt.keys.leader_alt = "M-m"
  ned.opt.set { keys = { echo_keystrokes_ms = 500, key_hints = true } }
]]
t.ok(ok, tostring(err))
t.eq(t.lua [[ return ned.option.get("keys.echo_keystrokes_ms") ]], 500)
t.eq(t.lua [[ return ned.option.get("keys.key_hints") ]], true)

t.lua [[ ned.option.set("keys.scheme", "several") ]]
t.settle()
t.eq(runs "C-m", runs "RET", "C-m is RET in the second scheme")
t.eq(runs "C-i", runs "TAB", "C-i is TAB in the second scheme")
t.eq(t.lua [[ return ned.option.get("keys.fallbacks")["C-["] ]], "ESC", "C-[ is ESC in the second scheme")
t.eq(runs "C-M-i", runs "M-TAB", "C-M-i is M-TAB in the second scheme")
t.keys "C-e C-m"
t.settle()
t.eq(t.lua "return ned.buffer.current():text()", "one\n\n", "C-m typed a newline")

t.lua [[ ned.option.set("keys.scheme", "plain") ]]
t.settle()
t.eq(t.lua [[ return next(ned.option.get("keys.fallbacks")) ]], nil, "no fallbacks")
t.eq(runs "C-i", nil, "C-i is free in the plain scheme")
