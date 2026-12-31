-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A terminal requesting key events gets releases only for presses it received.

local t = ned.test
t.scheme "ned-adv360"
if t.term.engine() ~= "ghostty" then
  print("term/releases: this build has no terminal engine")
  return
end
local file = t.file("keys", "")
local name = t.lua(([[
  return ned.terminal.open {
    cmd = %s,
    name = "rec", placement = "window",
  }:buffer().name
]]):format(t.source(t.recorder(file, "\\e[>3u"))))
t.ok(t.term.wait_screen(name, "ready", 10000), "the recorder runs")

t.term.type("a")
t.ok(t.term.release(name, "a"), "the release of a press the program got reaches it")
t.term.type("C-s t")
t.ok(not t.term.release(name, "C-s"), "the release of the press ned consumed is swallowed")
t.ok(not t.term.release(name, "b"), "and so is one of a key never pressed")
t.eq(
  t.term.wait_bytes(file, "a\27[97;1:3u", 10000), "a\27[97;1:3u",
  "the program got the press of a and its release only"
)

-- `x` goes through the core (the bypass is off) and `z` past it; the focus leaves before they come up.
t.lua [[ ned.opt.terminal.typing_bypass = false ]]
t.eq(t.term.type("x").routed, 1, "x goes through the core")
t.lua [[ ned.opt.terminal.typing_bypass = true ]]
t.eq(t.term.type("z").bypassed, 1, "z takes the bypass")
t.lua [[
  local other = ned.window.current():split("right")
  other:set_buffer(ned.buffer.get("scratch"))
  other:select()
]]
t.settle()
t.eq(t.lua [[ return ned.buffer.current().name ]], "scratch", "another window has the focus")
t.ok(t.term.release(name, "x"), "the core finds the first terminal")
t.ok(t.term.release(name, "z"), "the release follows its press to the program")
local both = "a\27[97;1:3uxz\27[120;1:3u\27[122;1:3u"
t.eq(t.term.wait_bytes(file, both, 10000), both, "both keys come up in the program")
