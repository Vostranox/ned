-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- The first rule wins a priority tie. An invalid manifest cannot replace a working one.

local t = ned.test
t.area_keys()

t.lua [==[
  _G.TOY = [=[
id = "toy"
version = "1.0"
min_engine_version = 3
[[rules]]
id = "dialog"
state = "blocked"
priority = 900
region = "after_last_horizontal_rule"
visible_blocker = true
contains = ["allow?"]
any = [ { contains = ["yes"] }, { contains = ["no"] } ]
[[rules]]
id = "spinner"
state = "working"
visible_working = true
priority = 800
region = "osc_title"
regex = ['^[\x{2800}-\x{28FF}] ']
[[rules]]
id = "spinner-again"
state = "idle"
priority = 800
region = "osc_title"
regex = ['^[\x{2800}-\x{28FF}] ']
[[rules]]
id = "viewer"
state = "unknown"
priority = 1000
region = "top_non_empty_lines(1)"
skip_state_update = true
contains = ["transcript"]
]=]
  ned.spawn(function()
    _G.id = ned.agents.manifest(TOY)
    _G.dialog = ned.agents.detect { kind = "toy", screen = "old: allow?\n──────\nAllow? yes / no\n" }
    _G.ruled = ned.agents.detect { kind = "toy", screen = "Allow? yes\n──────\nfooter\n" }
    _G.spinning = ned.agents.detect { kind = "toy", screen = "", title = "⠋ build" }
    _G.viewer = ned.agents.detect { kind = "toy", screen = "Transcript\nallow? yes\n" }
    _G.quiet = ned.agents.detect { kind = "toy", screen = "nothing" }
    _G.crlf = ned.agents.detect { kind = "toy", screen = "old: allow?\r\n──────\r\nAllow? yes / no\r\n" }
    _G.replaced = ned.agents.manifest('id = "toy"\n[[rules]]\nid = "busy"\nstate = "working"\ncontains = ["allow?"]\n')
    _G.anew = ned.agents.detect { kind = "toy", screen = "old: allow?\n──────\nAllow? yes / no\n" }
    _G.broken = select(2, pcall(ned.agents.manifest, 'id = "toy"\n[[rules]]\nid = "r"\nregion = "middle"\ncontains = ["x"]\n'))
    _G.kept = ned.agents.detect { kind = "toy", screen = "Allow? yes\n" }
    _G.newer = select(2, pcall(ned.agents.manifest, 'id = "x"\nmin_engine_version = 9\n[[rules]]\nid = "r"\ncontains = ["x"]\n'))
  end)
]==]
t.settle()
t.eq(t.lua [[ return id ]], "toy")
t.eq(t.lua [[ return table.concat(ned.agents.kinds(), " "):find("toy", 1, true) ~= nil ]], true, "a kind ned knows")
t.eq(t.lua [[ return dialog.state ]], "blocked")
t.eq(t.lua [[ return dialog.matched_rule ]], "dialog")
t.eq(t.lua [[ return dialog.visible_blocker ]], true)
t.eq(t.lua [[ return dialog.wait_for ]], "input")
t.eq(t.lua [[ return ruled.state ]], "unknown", "the dialog above the rule is not read")
t.eq(t.lua [[ return ruled.fallback_reason ]], "no_matching_rule")
t.eq(t.lua [[ return spinning.visible_working ]], true)
t.eq(t.lua [[ return spinning.matched_rule ]], "spinner", "a tie goes to the first rule")
t.eq(t.lua [[ return viewer.skip_state_update ]], true, "a viewer says nothing")
t.eq(t.lua [[ return quiet.state ]], "unknown")
t.eq(t.lua [[ return #dialog.rules ]], 4, "every rule is explained")
t.eq(t.lua [[ return crlf.matched_rule ]], "dialog", "CRLF line ends cut the same regions")
t.eq(t.lua [[ return replaced ]], "toy")
t.eq(t.lua [[ return anew.state .. " " .. anew.matched_rule ]], "working busy", "the second manifest replaced the first")
t.ok(t.lua [[ return tostring(broken):find("no region", 1, true) ~= nil ]], "an unknown region is refused")
t.eq(t.lua [[ return broken.kind ]], "user")
t.eq(t.lua [[ return kept.matched_rule ]], "busy", "a refused manifest leaves the one before in force")
t.ok(t.lua [[ return tostring(newer):find("engine 9", 1, true) ~= nil ]], "a newer engine is refused")

t.lua [[
  ned.config.eval([=[
    ned.spawn(function() ned.agents.manifest(TOY) end)
  ]=], {name = "manifest"})
]]
t.settle()
local function current_rule()
  t.lua [[
    ned.spawn(function()
      current = ned.agents.detect {kind = "toy", screen = "old: allow?\n──────\nAllow? yes / no\n"}
    end)
  ]]
  t.settle()
  return t.lua "return current.matched_rule"
end
t.eq(current_rule(), "dialog")
t.lua [[ ned.config.eval("", {name = "manifest"}) ]]
t.eq(current_rule(), "busy")

t.lua [=[
  ned.spawn(function()
    ned.agents.manifest('id = "other"\naliases = ["toy"]\n[[rules]]\nid = "idle"\nstate = "idle"\ncontains = ["allow?"]\n')
    ned.agents.manifest('id = "toy"\n[[rules]]\nid = "no_matching_rule"\nstate = "working"\ncontains = ["allow?"]\n')
    exact = ned.agents.detect { kind = "toy", screen = "allow?" }
  end)
]=]
t.settle()
t.eq(t.lua "return exact.state", "working")

t.lua [=[
  ned.spawn(function()
    ned.agents.manifest('id = "first"\naliases = ["shared"]\n[[rules]]\nid = "idle"\nstate = "idle"\ncontains = ["x"]\n')
    _, clash = pcall(ned.agents.manifest, 'id = "second"\naliases = ["shared"]\n[[rules]]\nid = "idle"\nstate = "working"\ncontains = ["x"]\n')
    still = ned.agents.detect { kind = "shared", screen = "x" }
    again = pcall(ned.agents.manifest, 'id = "first"\naliases = ["shared"]\n[[rules]]\nid = "idle"\nstate = "idle"\ncontains = ["x"]\n')
  end)
]=]
t.settle()
t.ok(t.lua [[ return tostring(clash):find("alias shared is already an alias of agent first", 1, true) ~= nil ]],
  "a second alias for the same name is refused")
t.eq(t.lua "return still.state", "idle", "the first manifest keeps the alias")
t.eq(t.lua "return again", true, "a manifest may replace itself with its own aliases")
