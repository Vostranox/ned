-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A failed option rolls back its own value in a normal batch and the entire batch in an atomic one.

local t = ned.test
t.area_keys()
t.config [[
  log = {}
  for _, name in ipairs { "a", "b" } do
    ned.option.define {
      name = "test." .. name, type = ned.t.int, default = 0, doc = "Part " .. name .. ".",
      apply = function(new, old)
        log[#log + 1] = name .. ":" .. old .. ">" .. new
        if new == 13 then error("13 is unlucky") end
      end,
    }
  end
]]
local err = t.lua [[ return tostring(select(2, pcall(ned.opt.set_atomic, { test = { a = 1, b = 13 } }))) ]]
t.ok(err:find("test.b: .*13 is unlucky"), err)
t.eq(t.lua "return ned.opt.test.a .. ',' .. ned.opt.test.b", "0,0", "the whole batch rolled back")
t.eq(t.lua "return table.concat(log, ' ')", "a:0>1 b:0>13 a:1>0", "a's applier undid its change")
t.lua [[ log = {} ]]
err = t.lua [[ return tostring(select(2, pcall(ned.opt.set, { ["test.a"] = 2, ["test.b"] = 13 }))) ]]
t.ok(err:find("13 is unlucky"), err)
t.eq(t.lua "return ned.opt.test.a .. ',' .. ned.opt.test.b", "2,0", "each option rolled back alone")
t.lua [[ ned.opt.test = { a = 3, b = 4 } ]]
t.eq(t.lua "return ned.opt.test.a + ned.opt.test.b", 7, "a group's members in one assignment")
