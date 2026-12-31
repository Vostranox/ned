-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Lua advice wraps module functions and is removed when its owning unit rolls back.

local t = ned.test
t.area_keys()

t.lua [[
  package.preload["fmt"] = function()
    local M = {}
    function M.label(name, n) return name .. ":" .. n end
    return M
  end
  calls = {}
]]
local function label()
  return t.lua [[ return require("fmt").label("x", 1) ]]
end

t.eq(label(), "x:1")
t.lua [[
  ned.advice.add("fmt", "label", { before = function(name) calls[#calls + 1] = "before " .. name end })
  ned.advice.add("fmt", "label", { filter_return = function(s) return "<" .. s .. ">" end, priority = 10 })
  ned.advice.add("fmt", "label", { around = function(f, name, n) return f(name:upper(), n * 2) end })
  ned.advice.add("fmt", "label", { filter_args = function(name, n) return name, n + 1 end, priority = -5 })
]]
t.eq(label(), "<X:3>", "filter_return outermost, then around (n * 2), before, filter_args (n + 1) innermost")
t.eq(t.lua "return calls[1]", "before X", "before sees what the outer advice passed on")

t.lua [[
  local function quiet() return "quiet" end
  ned.advice.add("fmt", "label", { override = quiet, priority = 20 })
  overriding = quiet
]]
t.eq(label(), "quiet", "an override replaces it all")
t.eq(t.lua "return ned.advice.remove('fmt', 'label', overriding)", true)
t.eq(t.lua "return ned.advice.remove('fmt', 'label', overriding)", false, "removed once")
t.eq(label(), "<X:3>")

t.lua [[
  local fmt = require("fmt")
  fmt.copy = fmt.label
  local function replace() return "copy" end
  ned.advice.add("fmt", "copy", { override = replace })
  assert(fmt.copy("x", 1) == "copy")
  assert(fmt.label("x", 1) == "<X:3>")
  assert(ned.advice.remove("fmt", "copy", replace))
  assert(fmt.copy == fmt.label)
]]

local function write(name, source)
  t.lua(([[
    ned.spawn(function()
      ned.fs.write(ned.dirs.config .. "/" .. %q, %q, { create_parents = true })
    end)
  ]]):format(name, source))
  t.settle()
end
local function reload()
  t.keys "M-x settings.reload RET"
  t.settle()
end
t.config [[
  ned.advice.add("fmt", "label", { after = function() calls[#calls + 1] = "after" end })
]]
t.lua "calls = {}"
label()
t.eq(t.lua "return calls[#calls]", "after", "the configuration's advice runs")

write("lua/user/greet.lua", "local M = {} function M.hi() return 'hi' end return M")
write("init.lua", [[
  ned.advice.add("user.greet", "hi", { filter_return = function(s) return s .. "+advised" end })
]])
reload()
t.lua "calls = {}"
label()
t.eq(t.lua "return calls[#calls]", "before X", "the rolled-back unit's `after` is gone")
local greet = [[ return require("user.greet").hi() ]]
t.eq(t.lua(greet), "hi+advised", "init.lua's advice of its own module")
reload()
t.eq(t.lua(greet), "hi+advised", "the module required again is advised again, once")
reload()
t.eq(t.lua(greet), "hi+advised", "and again")
write("init.lua", "-- no advice")
reload()
t.eq(t.lua(greet), "hi", "the advice left with the unit")

t.lua [[
  package.preload["plain"] = function() return { f = function() return "f" end } end
  original_f = require("plain").f
  local function twice(s) return s .. s end
  ned.advice.add("plain", "f", { filter_return = twice })
  advised = require("plain").f ~= original_f and require("plain").f() == "ff"
  removed = ned.advice.remove("plain", "f", twice)
]]
t.eq(t.lua "return advised", true, "a dispatcher in the function's place")
t.eq(t.lua "return removed and require('plain').f == original_f", true, "the last advice removed, the function is back")

t.ok(not pcall(function() t.lua [[ ned.advice.add("fmt", "label", { before = print, after = print }) ]] end),
  "one kind of advice at a time")
t.ok(not pcall(function() t.lua [[ ned.advice.add("fmt", "nothing", { before = print }) ]] end),
  "only a function of the module")
