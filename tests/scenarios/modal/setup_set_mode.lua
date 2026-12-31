-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A mode switch during setup waits for activation to finish. The last queued request wins.

local t = ned.test
t.area_keys()
t.config [[
  log = {}
  ned.mode.define_major("first", {
    files = { "*.first" },
    setup = function(buf)
      log[#log + 1] = "first setup"
      ned.mode.set("second", buf)
      ned.mode.set("third", buf)
      log[#log + 1] = "still " .. ned.mode.current(buf)
    end,
  })
  ned.mode.define_major("second", { setup = function() log[#log + 1] = "second setup" end })
  ned.mode.define_major("third", { setup = function() log[#log + 1] = "third setup" end })
  ned.on("buffer.mode_changed", function(ev)
    log[#log + 1] = "changed to " .. ev.mode .. " from " .. ev.previous
  end)
]]
t.file("x.first", "x\n")
t.open "x.first"
t.eq(t.lua "return ned.mode.current()", "third", "the last request won")
t.eq(t.lua 'return table.concat(log, "; ")', table.concat({
  "first setup", "still first", "third setup",
  "changed to first from plain", "changed to third from first",
}, "; "))
