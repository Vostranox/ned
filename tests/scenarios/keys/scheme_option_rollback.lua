-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A failed scheme rolls back earlier options even if one refuses its default.

local t = ned.test
t.area_keys()
local config = t.lua "return ned.dirs.config"

local function scheme_file(name, options)
  t.open(("%s/keys/%s.lua"):format(config, name))
  t.lua(([==[
  ned.view.current().buffer:insert(0, [[
return {
  inherits = "area-keys",
  options = { %s },
}
]])
]==]):format(options))
  t.lua [[ ned.spawn(function() ned.command.run("file.save") end) ]]
  t.settle()
end

scheme_file("halfway", [[["editing.subwords"] = "on", ["zz.no_such_option"] = true]])
local subwords = [[
  local info = ned.option.info("editing.subwords", "global")
  return info.source.kind .. " " .. tostring(info.value)
]]
local before = t.lua(subwords)
t.ok(before:find("^default "), before)
t.lua [[ ned.option.set("keys.scheme", "halfway") ]]
t.settle()
t.eq(t.lua [[ return require("ned.layouts").active() ]], "area-keys", "the scheme that fails stays inactive")
t.ok((t.echo() or ""):find("^keys%.scheme: cannot load halfway %("), t.echo())
t.eq(t.lua(subwords), before, "the failed scheme's earlier option is taken back")

-- Options apply in name order, so sticky must be set before width fails.
t.lua [[
  ned.option.define {
    name = "rollback.sticky", type = ned.t.bool, default = false, doc = "Refuses to go back.",
    apply = function(new, old)
      if old == true and new == false then
        error("stays on", 0)
      end
    end,
  }
  ned.option.define { name = "rollback.width", type = ned.t.int, default = 1, doc = "A number." }
]]
scheme_file("sticky", [[["rollback.sticky"] = true, ["rollback.width"] = "many"]])
local keys = t.lua "return ned.keys.reference()"
t.lua [[ ned.option.set("keys.scheme", "sticky") ]]
t.settle()
t.eq(t.lua [[ return require("ned.layouts").active() ]], "area-keys", "the previous scheme is back")
t.eq(t.lua "return ned.keys.reference()", keys, "with all its keys")
local echo = t.echo() or ""
t.ok(echo:find("^keys%.scheme: cannot load sticky %(") and echo:find("rollback.sticky not reset", 1, true), echo)
