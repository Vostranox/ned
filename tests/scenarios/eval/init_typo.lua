-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A syntax error in init.lua reports its location and leaves the active configuration intact.

local t = ned.test
t.area_keys()
local ok, err = t.config [[
  ned.command.define("user.hello", { doc = "Insert hello.", run = function(cx) cx.buffer:insert("hello") end })
  ned.keymap.set("global", "<f5>", "user.hello")
]]
t.ok(ok, err)
local function configured()
  return t.lua [[ return ned.command.describe("user.hello") ~= nil and ned.keymap.get("global", "<f5>") ~= nil ]]
end
t.eq(configured(), true, "at startup")
local init = t.lua [[ return ned.dirs.config ]] .. "/init.lua"
t.lua(([[ ned.spawn(function() ned.command.run("file.find", { %q }) end) ]]):format(init))
t.settle()
t.lua [[ local b = ned.buffer.current(); b:insert(b:len(), "\nned.keymap.set('global', '<f6>', 'user.hello'\n") ]]
t.keys "M-x lua.eval_buffer RET"
t.settle()
t.eq(configured(), true, "the configuration is still there")
t.ok(t.buffer("Messages"):find("init.lua", 1, true), "the error names the file")
