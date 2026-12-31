-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Command specs control argument resolution and availability. Aliases follow redefinitions.

local t = ned.test
t.area_keys()
local ok, err = t.config [[
  local function refusal(f, ...)
    local done, why = pcall(f, ...)
    return done and "accepted" or tostring(why)
  end
  local function nothing() end
  specs = {
    full = refusal(ned.command.define, "user.full", {
      doc = "Insert a greeting at every cursor.",
      args = {},
      modes = { "text" },
      systems = { "windows", "macos", "linux" },
      flags = { "keep_goal" },
      delsel = "replace",
      each = function(cx, sel) sel:insert("hi") end,
    }),
    misspelt = refusal(ned.command.define, "user.misspelt", { doc = "Refused.", runn = nothing }),
    repeat_map = refusal(ned.command.define, "user.repeat_map", { doc = "Refused.", repeat_map = "r", run = nothing }),
    both = refusal(ned.command.define, "user.both", { doc = "Refused.", run = nothing, each = nothing }),
    neither = refusal(ned.command.define, "user.neither", { doc = "Refused." }),
    flag = refusal(ned.command.define, "user.flag", { doc = "Refused.", flags = { "keep_goals" }, run = nothing }),
    delsel = refusal(ned.command.define, "user.delsel", { doc = "Refused.", delsel = "erase", run = nothing }),
    doc = refusal(ned.command.define, "user.doc", { doc = "\nSays nothing first.", run = nothing }),
    state = refusal(ned.command.define, "user.state", { doc = "Repeat the search.", states = { "search" }, run = nothing }),
    callback = refusal(ned.command.define, "user.callback", { doc = "Refresh the preview.", internal = true, run = nothing }),
    mixed = refusal(ned.command.define, "user.mixed", { doc = "Refused.", modes = { "text" }, states = { "picker" }, run = nothing }),
    empty = refusal(ned.command.define, "user.empty", { doc = "Refused.", states = {}, run = nothing }),
    no_system = refusal(ned.command.define, "user.none", { doc = "Refused.", systems = {}, run = nothing }),
    system = refusal(ned.command.define, "user.system", { doc = "Refused.", systems = { ned.os, "unix" }, run = nothing }),
    bad_internal = refusal(ned.command.define, "user.bad_internal", { doc = "Refused.", internal = "yes", run = nothing }),
    mode = refusal(ned.command.define, "user.mode", { doc = "Refused.", modes = { "no-such" }, run = nothing }),
  }
  ned.command.alias("user.again", "user.state")
]]
t.ok(ok, err)

t.eq(t.lua "return specs.mode", "accepted", "a mode can be defined later")
t.ok((t.buffer "Messages"):find("unknown mode no-such", 1, true))
t.eq(t.lua "return specs.full", "accepted", "every field of the spec")
t.eq(t.lua [[return #ned.command.list { prefix = "user.full" }]], 1)
t.eq(t.lua [[return ned.command.describe("user.full").delsel]], "replace")

t.eq(t.lua [[return ned.command.describe("user.full").modes[1] ]], "text")
t.eq(t.lua [[return ned.command.describe("user.state").doc]], "During a search: Repeat the search.")
t.eq(t.lua [[return ned.command.describe("user.again").states[1] ]], "search")
t.eq(t.lua [[return ned.command.describe("user.callback").internal]], true)

local refusals = {
  mixed = "give only one of modes, states, or internal",
  empty = "a place needs at least one nonempty name",
  no_system = "give at least one system",
  system = "unknown system `unix` (linux, macos, windows)",
  bad_internal = "internal must be a boolean",
  misspelt = "unknown field `runn`",
  repeat_map = "unknown field `repeat_map`",
  both = "give `run` or `each`, not both",
  neither = "a `run` or an `each` function is required",
  flag = "unknown command flag `keep_goals`",
  delsel = "unknown delsel `erase`",
  doc = "the doc string's first line must say what it does",
}
for name, expected in pairs(refusals) do
  local got = t.lua(("return specs.%s"):format(name))
  t.ok(got:find(expected, 1, true), ("%s: %s"):format(name, got))
end
t.eq(t.lua [[return ned.command.describe("user.misspelt")]], nil, "a refused spec defines nothing")

t.lua [[
  target = ned.command.define("user.target", { doc = "Record a call.", run = function() end })
  ned.command.alias("user.forward", "user.target", { doc = "Forward a call." })
  ned.command.alias("user.indirect", "user.forward")
]]
local function offered()
  t.keys "M-x"
  t.type "user.forward"
  t.settle()
  local name = t.lua "return ned.picker.session().current"
  t.keys "C-g"
  t.settle()
  return name
end
t.eq(offered(), "user.forward")
t.lua "target:remove()"
t.eq(offered(), nil, "the removed target cannot be invoked through its alias")
t.eq(t.lua [[return ned.command.describe("user.indirect")]], nil, "the whole alias chain is unavailable")
t.lua [[
  target = ned.command.define("user.target", { internal = true, doc = "Handle a callback.",
    run = function() end })
]]
t.eq(offered(), nil, "the redefined target is internal")
t.eq(t.lua [[return ned.command.describe("user.forward").doc]], "Internal: Forward a call.")
t.eq(t.lua [[return ned.command.describe("user.indirect").internal]], true)
t.lua [[
  target:remove()
  target = ned.command.define("user.target", { doc = "Record a call.", run = function() called = true end })
]]
t.eq(offered(), "user.forward", "the alias returns with the target")
t.lua [=[
  ned.config.eval([[
    ned.command.define("user.target", { doc = "Repeat a search.", states = { "search" },
      delsel = "replace", run = function() end })
  ]], { name = "replacement" })
]=]
t.eq(offered(), nil, "the replacement requires an active search")
t.eq(t.lua [[return ned.command.describe("user.indirect").states[1] ]], "search")
t.eq(t.lua [[return ned.command.describe("user.forward").delsel]], "replace")
t.lua [[ned.config.eval("", { name = "replacement" })]]
t.eq(offered(), "user.forward", "rolling back restores the original place")
t.eq(t.lua [[return ned.command.describe("user.forward").doc]], "Forward a call.")
t.keys "M-x user.indirect RET"
t.settle()
t.eq(t.lua "return called", true)
