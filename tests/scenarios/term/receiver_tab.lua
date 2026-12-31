-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Shell startup, changing directory and choosing a paste target can all outlast a tab switch.
local t = ned.test
t.area_keys()
if t.term.engine() ~= "ghostty" then return end
t.resize(120, 36)
t.file("work/.project", "")
t.open(t.file("work/source.txt", "paste-this\n"))
t.lua(([[
  ned.opt.terminal.shell = %q
  ned.keymap.set("global", "<f7>", "terminal.insert_screen")
  sender = ned.window.current()
  ned.tab.new { name = "notes" }
]]):format(t.command_line(t.shell("ready>"))))
t.open(t.file("work/other/notes.txt", "still-reading-here\n"))
t.lua [[ notes = ned.window.current(); ned.tab.select(1) ]]

local function switch_on_wait()
  t.lua [[
    ned.on("command.pre", function() ned.tab.select("notes") end, { once = true, async = true })
  ]]
end

local function check_receiver(name)
  t.settle()
  t.ok(t.lua [[ return ned.window.current() == notes and #ned.view.list() == 1 ]], t.screen())
  t.lua [[ ned.tab.select(1) ]]
  t.settle()
  t.ok(t.lua [[ return ned.window.current() == sender ]], "the sender kept focus")
  t.eq(t.lua [[
    local popup = ned.window.side("bottom")
    return popup and popup.buffer.name
  ]], name, "the receiving terminal is in the sender's tab")
  t.lua [[ ned.window.side("bottom"):close() ]]
end

switch_on_wait()
t.keys "<f7>"
t.ok(t.term.wait_screen("work/dev", "ready>", 10000), t.screen())
-- The PTY can draw the prompt before the capture returns to the editor.
for _ = 1, 500 do
  if t.buffer("source.txt"):find("ready>", 1, true) then break end
  t.term.wait_screen("work/dev", "\0", 10)
end
t.ok(t.buffer("source.txt"):find("ready>", 1, true), "the prompt was inserted at point")
check_receiver("work/dev")

switch_on_wait()
t.lua [[ ned.spawn(function() ned.command.run("terminal.cd", { notes.buffer.dir }) end) ]]
t.ok(t.api.wait_screen("Terminal directory", 10000), t.screen())
check_receiver("work/dev")

t.lua [[
  ned.terminal.open { name = "inbox", placement = "hidden" }
  local start = assert(sender.buffer:text():find("paste-this", 1, true)) - 1
  sender:set_selections({{mark = start, head = start + #"paste-this"}}, {region = "active"})
  ned.spawn(function() ned.command.run("terminal.send") end)
]]
t.ok(t.term.wait_screen("inbox", "ready>", 10000), t.screen())
t.ok(t.lua [[ return ned.view.current().role == "prompt" ]], t.screen())
t.type "inbox"
t.lua [[ ned.tab.select("notes") ]]
t.keys "RET"
t.ok(t.term.wait_screen("inbox", "paste-this", 10000), t.screen())
check_receiver("inbox")
