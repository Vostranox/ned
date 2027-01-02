-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2027 Vostranox

-- Exercise each platform guard with the editor's real option setters.
local t = ned.test
local file = assert(io.open(t.root() .. "/examples/settings/quick-terminal.lua"))
local source = file:read("a")
file:close()

for _, system in ipairs { "linux", "macos", "windows" } do
  t.lua [[ ned.option.reset("quick_terminal.key") ]]
  local host = ("local ned = { os = %q, opt = ned.opt }\n"):format(system)
  local ok, err = t.config(host .. source)
  t.ok(ok, err)
  t.settle()
  local expected = system ~= "linux" and "C-`" or nil
  t.eq(t.lua [[ return ned.opt.quick_terminal.key ]], expected, system)
end
