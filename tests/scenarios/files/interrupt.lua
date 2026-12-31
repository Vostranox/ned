-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- The interrupt key cancels a pending save even when a search or prompt has focus.

local t = ned.test
t.scheme "emacs"
t.open(t.file("notes.txt", "before\n"))
local ok, err = t.config [[
  ned.on("buffer.pre_save", function() ned.sleep(600) end)
]]
t.ok(ok, err)
t.keys "x"

local function saving()
  t.keys "C-x C-s"
  t.advance(250)
  t.ok((t.echo() or ""):find("C-g to cancel", 1, true), t.screen())
end

saving()
t.keys "C-s b"
t.eq(t.lua [[ return ned.view.current():selections()[1].head ]], 2)
t.keys "C-g"
t.eq(t.lua [[ return ned.view.current():selections()[1].head ]], 1, "the search returned to its start")
t.settle()
t.eq(t.lua [[ return ned.buffer.current().modified ]], true, "the save stopped too")

saving()
t.keys "M-x"
t.eq(t.lua [[ return ned.keymap.lookup("C-g").cmd ]], "prompt.abort")
t.keys "C-g"
t.settle()
t.eq(t.lua [[ return ned.view.current().role ]], "window", "the prompt closed")
t.eq(t.lua [[ return ned.buffer.current().modified ]], true, "the second save stopped too")

t.lua [[
  ned.command.define("test.later_save", {
    doc = "Waits, then saves the buffer from a task of its own.",
    run = function()
      ned.sleep(300)
      local buffer = ned.buffer.current()
      ned.spawn(function() buffer:save() end)
    end,
  })
  ned.keymap.set("global", "<f6>", "test.later_save")
]]
t.keys "<f6>"
t.advance(250)
t.advance(100)
t.advance(250)
t.ok((t.echo() or ""):find("C-g to cancel", 1, true), t.screen())
t.keys "C-g"
t.settle()
t.eq(t.lua [[ return ned.buffer.current().modified ]], true, "the spawned save stopped too")

saving()
t.keys "y C-x C-s"
t.ok(not (t.echo() or ""):find("pre_save hook cannot save", 1, true), t.screen())
t.advance(600)
t.settle()
t.ok(not (t.buffer("Messages") or ""):find("pre_save hook cannot save", 1, true), t.screen())
t.eq(t.lua [[ return ned.buffer.current().modified ]], false, "both saves finished")
