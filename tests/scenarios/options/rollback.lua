-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A failing Lua option handler restores both the value and its source and propagates the error.

local t = ned.test
t.area_keys()
t.config [[
  applied = {}
  ned.option.define {
    name = "test.level", type = ned.t.enum { "low", "high", "broken" }, default = "low",
    doc = "A level whose applier refuses `broken`.",
    apply = function(new, old, scope)
      applied[#applied + 1] = old .. ">" .. new .. "@" .. scope.scope
      if new == "broken" then error("cannot apply " .. new) end
    end,
  }
  ned.opt.test.level = "high"
]]
t.eq(t.lua "return table.concat(applied, ' ')", "low>high@global", "applied while init.lua ran")
local result = t.lua [[
  local ok, err = pcall(function() ned.opt.test.level = "broken" end)
  return { ok, tostring(err) }
]]
local ok, err = result[1], result[2]
t.eq(ok, false, "the assignment raised")
t.ok(err:find("test.level: init.lua:%d+: cannot apply broken"), err)
t.eq(t.lua "return ned.opt.test.level", "high", "the old value is back")
t.eq(t.lua [[ return ned.option.info("test.level").source.location ]], "init.lua:10", "with its provenance")
t.eq(t.lua "return table.concat(applied, ' ')", "low>high@global high>broken@global")
t.lua [[ ned.opt.test.level = "high" ]]
t.eq(t.lua "return #applied", 2, "an unchanged effective value runs no applier")
local refused = t.lua [[ return tostring(select(2, pcall(function() ned.opt.test.level = "medium" end))) ]]
t.ok(refused:find("expected one of low, high, broken"), refused)
local unknown = t.lua [[ return tostring(select(2, pcall(function() ned.opt.test.nope = 1 end))) ]]
t.ok(unknown:find("unknown option `test.nope`"), unknown)
