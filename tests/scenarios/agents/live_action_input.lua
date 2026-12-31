-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: term

-- Change the filter and act in the same turn, while the old selection is still on screen.
local t = ned.test
t.scheme "ned-adv360"
if t.term.engine() ~= "ghostty" then return end
t.open(t.file("work/send-two/notes.txt", "send these words\n"))
t.lua [[
  ned.opt.picker.preview = "right"
  ned.window.current():set_selections({{ mark = 0, head = 16 }}, { region = "active" })
  ned.command.define("test.filter_then_act", {
    doc = "Change the Live filter and act before the matcher runs.",
    run = function(cx, action)
      local head = cx.view:selections()[1].head
      cx.buffer:replace(head - 3, head, "two")
      ned.command.run(action)
    end,
  })
]]

local function open(name, argv)
  return t.lua(([[ return ned.terminal.open { name = %q, cmd = %s, placement = "hidden" }:buffer().name ]])
    :format(name, t.source(argv)))
end

local function act(prefix, command)
  t.lua [[ ned.spawn(function() ned.command.run("live.switch") end) ]]
  t.settle()
  t.type(prefix .. "one")
  t.settle()
  t.eq(t.lua [[ return ned.picker.session().current ]], prefix .. "one")
  t.lua(([[
    ned.spawn(function() ned.command.run("test.filter_then_act", { %q }) end)
  ]]):format(command))
  t.settle()
end

local first = t.file("work/first", "")
local second = t.file("work/second", "")
local one = open("send-one", t.recorder(first))
local two = open("send-two", t.recorder(second))
t.ok(t.term.wait_screen(one, "ready", 10000))
t.ok(t.term.wait_screen(two, "ready", 10000))

-- Both terminals match their directory. A tick during typing is not a manual choice.
t.keys "SPC z w"
t.type "send-"
t.settle()
t.advance(1100)
t.type "tw"
t.settle()
t.eq(t.lua [[ return ned.picker.session().current ]], one)
-- Rebuild after the session follows the final edit, before it can apply a matcher reply.
t.lua [[
  ned.buffer.current():on("buffer.changed", function()
    before_refresh = ned.picker.session().current
    ned.opt.live.show_empty_groups = true
  end, { priority = -1, once = true })
]]
t.type "o"
t.settle()
t.eq(t.lua [[ return before_refresh ]], one)
t.eq(t.lua [[ return ned.picker.session().current ]], two)
t.keys "<down>"
t.advance(1100)
t.settle()
t.eq(t.lua [[ return ned.picker.session().current ]], one)
t.keys "C-g"
t.lua [[ ned.opt.live.show_empty_groups = false ]]

act("send-", "live.send_selection")
t.lua [[ ned.terminal.of(ned.buffer.get("send-one")):send_text("end") ]]
t.eq(t.term.wait_bytes(first, "end", 10000), "end")
t.eq(t.term.wait_bytes(second, "words", 10000), "send these words")
if t.lua [[ return ned.picker.session() ~= nil ]] then t.keys "C-g" end

for _, name in ipairs { "done-one", "done-two" } do
  t.ok(t.term.wait_exit(open(name, t.script("echo done", "echo done")), 10000))
end
act("done-", "live.close_finished")
t.ok(t.screen():find("Close 1 finished (done-two)", 1, true), t.screen())
t.keys "n C-g"
