-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Typed table options distinguish empty maps and records and validate their keys and values.

local t = ned.test
t.area_keys()
t.config [[
  ned.option.define {
    name = "test.proxies", type = ned.t.map(ned.t.string), default = {}, doc = "Proxies by scheme.",
  }
  ned.option.define {
    name = "test.font", type = ned.t.record { family = ned.t.string, size = ned.t.number }, default = {},
    doc = "A font.",
  }
  ned.option.define {
    name = "test.limits", type = ned.t.map(ned.t.string, ned.t.int), default = { files = 10 },
    doc = "Limits by kind.",
  }
  ned.option.define {
    name = "test.sizes", type = ned.t.list(ned.t.number), default = { 1, 2, 3 }, doc = "Sizes.",
  }
  ned.option.define {
    name = "test.os", type = ned.t.string, default = function(os) return os end, doc = "The platform.",
  }
]]
t.eq(t.lua "return next(ned.opt.test.proxies) == nil", true, "an empty map")
t.eq(t.lua "return next(ned.opt.test.font) == nil", true, "an empty record")
t.lua [[ ned.opt.test.proxies = { http = "proxy:3128" } ]]
t.eq(t.lua "return ned.opt.test.proxies.http", "proxy:3128")
t.lua [[ ned.opt.test.proxies = {} ]]
t.eq(t.lua "return next(ned.opt.test.proxies) == nil", true, "cleared with {}")
t.lua [[ ned.opt.test.limits = { files = 20, jobs = 4 } ]]
t.eq(t.lua "return ned.opt.test.limits.jobs", 4, "map(K, V): values of type V")
local err = t.lua [[ return tostring(select(2, pcall(ned.t.map, ned.t.int, ned.t.int))) ]]
t.ok(err:find("a map's keys are strings", 1, true), err)
err = t.lua [[ return tostring(select(2, pcall(ned.t.list, ned.t.string, ned.t.int))) ]]
t.ok(err:find("too many arguments", 1, true), err)
t.lua [[
  for _, number in ipairs { ned.t.int, ned.t.number } do
    assert(not pcall(number, { min = 10, max = 1 }))
    assert(not pcall(number, { min = 0 / 0 }))
    assert(not pcall(number, { max = math.huge }))
    assert(ned.t.optional(number { min = 1, max = 1 }))
  end
]]
t.lua [[ ned.opt.remove("test.sizes", 2) ]]
t.eq(t.lua "return #ned.opt.test.sizes == 2 and ned.opt.test.sizes[2] == 3", true, "the integer 2 removed 2.0")
local os = t.lua "return ned.opt.test.os"
t.ok(os == "linux" or os == "macos" or os == "windows", os)
