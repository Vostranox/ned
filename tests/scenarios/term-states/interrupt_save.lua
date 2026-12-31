-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: term
-- A slow save still stops on its interrupt key when the key goes straight to a focused terminal.

local t = ned.test
t.scheme "emacs"
if t.term.engine() ~= "ghostty" then
  print("term-states/interrupt_save: this build has no terminal engine")
  return
end
t.open(t.file("notes.txt", "before\n"))
local ok, err = t.config [[
  ned.on("buffer.pre_save", function() ned.sleep(600) end)
]]
t.ok(ok, err)
local name = t.lua(([[ return ned.terminal.open { cmd = %s, name = "sh" }:buffer().name ]]):format(
  t.source(t.shell("$ "))
))
t.ok(t.term.wait_screen(name, "$", 10000), "sh runs")

local function select(buffer)
  t.lua(([[
    for _, w in ipairs(ned.window.list()) do
      if w.buffer.name == %q then w:select() end
    end
  ]]):format(buffer))
  t.eq(t.lua [[ return ned.buffer.current().name ]], buffer)
end

select "notes.txt"
t.keys "x C-x C-s"
t.advance(250)
t.ok((t.echo() or ""):find("C-g to cancel", 1, true), t.screen())
select(name)
local typed = t.term.type "C-g"
t.eq(typed.bypassed, 1, "the key went once, straight to the terminal")
t.eq(typed.routed, 0)
t.settle()
t.eq(t.lua [[ return ned.buffer.get("notes.txt").modified ]], true, "the save stopped")
