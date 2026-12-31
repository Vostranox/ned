-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: clip
-- Switching key schemes updates the interrupt key without leaving a pending cancellation.

local t = ned.test
t.scheme "emacs"
t.open(t.file("busy.txt", ("abc abc\n"):rep(80)))
local ok, err = t.config [[
  ned.command.define("test.wait", {
    doc = "Record completion after a delay.",
    run = function() started = true; ned.sleep(600); completed = true end,
  })
  ned.keys.set("global", "<f9>", "test.wait")
  ned.keys.unset("global", "C-t")
]]
t.ok(ok, err)

local function held(key, finishes)
  t.lua [[ started, completed = false, false ]]
  t.keys "<f9>"
  t.eq(t.lua [[ return started ]], true, "command is running")
  t.keys(key)
  t.advance(200) -- let the gate release ordinary keys before the sleep ends
  t.advance(400)
  t.settle()
  t.eq(t.lua [[ return completed ]], finishes, key)
end
for _, scheme in ipairs { "ned-adv360", "emacs" } do
  t.lua(("ned.opt.keys.scheme = %q"):format(scheme))
  t.settle()
  held("C-t", scheme == "emacs")
  held("C-g", false)
end
t.keys "C-S-v"
local scrolled = t.ext("clip", "state")
t.ok(scrolled.head > 0 and not scrolled.active, "Emacs scrolls without extending the selection")
t.lua [[
  ned.view.current():set_selections({0})
  ned.keys.set("global", "<f6>", "cursors.add_next_match")
  ned.opt.keys.interrupt_keys = { "ESC", "C-g" }
]]
t.keys "<f6> <f6>"
t.eq(t.lua [[ return #ned.view.current():selections() ]], 2)
held("ESC", false)
held("<f7>", true)
-- An ordinary quit binding runs when the input gate opens. The sleep still listens for quit.
t.lua [[ ned.keys.set("global", "<f7>", "keyboard.quit_dwim") ]]
held("<f7>", false)
t.lua [[ ned.opt.keys.interrupt_keys = { "<f7>", "<f8>" } ]]
held("<f7>", false)
held("<f8>", false)
-- When Escape does not interrupt, finish its Emacs prefix before the next command.
held("ESC", true)
t.keys "<right>"

t.lua [[ ned.option.reset("keys.interrupt_keys") ]]
held("ESC", true)
t.keys "<right>"
held("C-g", false)

t.lua [[ ned.opt.keys.interrupt_keys = { "<deletechar>", "C-DEL" } ]]
held("<delete>", false)
held("C-<backspace>", false)

t.lua [[
  ned.option.reset("keys.interrupt_keys")
  ned.view.current():set_selections({0})
  ned.keys.set("global", "C-g", "goto.line")
  ned.command.define("test.save_then_wait", {
    doc = "Save the unchanged buffer, then wait.",
    run = function()
      ned.buffer.current():save()
      started = true; ned.sleep(600); completed = true
    end,
  })
  ned.keys.set("global", "<f10>", "test.save_then_wait")
  started, completed = false, false
]]
t.eq(t.lua [[ return ned.buffer.current().modified ]], false)
t.keys "<f10>"
t.eq(t.lua [[ return started ]], true, "the save is done")
t.advance(250)
t.keys "C-g"
t.eq(t.lua [[ return ned.keymap.lookup("C-g").cmd ]], "prompt.abort", "Go to Line asks for a line")
t.advance(600)
t.settle()
t.eq(t.lua [[ return completed ]], false, "the interrupt also stopped the wait after the save")
t.keys "C-g"
