-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox
-- ext: term
-- Previewing a live terminal leaves its size and the source selection intact.

local t = ned.test
t.scheme "ned-adv360"
if t.term.engine() ~= "ghostty" then return end
t.open(t.file("work/source.txt", "send these words\n"))
t.lua [[
  ned.opt.picker.preview = "right"
  edit = ned.window.current()
  file = edit.buffer
  edit:set_selections({{ mark = 0, head = 16 }}, { region = "active" })
]]
local function open(name, argv)
  return t.lua(([[ return ned.terminal.open { name = %q, cmd = %s, placement = "hidden" }:buffer().name ]])
    :format(name, t.source(argv)))
end
t.term.watch_wakes()
local terminal = open("watch-output", t.script(
  [[for i in $(seq 1 80); do echo screen-$i; done; printf 'before '; stty size; read answer; printf 'after '; stty size; echo "got-$answer"; read more; echo "received-$more"]],
  [==[1..80 | ForEach-Object { "screen-$_" }; "before $([Console]::WindowHeight) $([Console]::WindowWidth)"; $a = [Console]::ReadLine(); "after $([Console]::WindowHeight) $([Console]::WindowWidth)"; "got-$a"; "received-$([Console]::ReadLine())"]==]))
t.ok(t.term.wait_screen(terminal, "before ", 10000))
local before
for _ = 1,100 do
  before=t.term.screen(terminal):match("before (%d+ %d+)")
  if before then break end
  t.term.wait_screen(terminal,"size pending",20)
end
t.ok(before, t.term.screen(terminal))
local function row(cmd)
  t.lua(([[ ned.spawn(function() ned.command.run(%q) end) ]]):format(cmd))
  t.settle()
end
row("live.switch")
t.type("watch-output")
t.settle()
local preview = t.screen()
t.ok(preview:find("screen-80", 1, true), preview)
local native_first = tonumber(t.term.screen(terminal):match("screen%-(%d+)"))
local preview_first = tonumber(preview:match("screen%-(%d+)"))
t.ok(preview_first > native_first, "the preview cropped the top of the native grid: " .. preview)
t.eq(t.lua [[ return edit.buffer == file ]], true)
local wakes=t.term.wakes()
t.lua(([[ local term = ned.terminal.of(ned.buffer.get(%q)); term:send_text("update"); term:send_keys("RET") ]]):format(terminal))
t.ok(t.term.wait_screen(terminal, "got-update", 10000))
t.settle()
t.ok(t.term.wakes()>wakes, "output woke the preview")
t.ok(t.screen():find("got-update", 1, true), "live output in the open preview: " .. t.screen())
t.eq(t.term.screen(terminal):match("after (%d+ %d+)"), before, "preview kept the child's PTY size")
t.keys "C-g"
row("terminal.send")
t.settle()
t.ok(t.lua(([[ for _, w in ipairs(ned.window.list()) do
  if w.buffer.name == %q then return true end
end return false ]]):format(terminal)), "sending revealed the hidden terminal")
t.lua(([[ ned.terminal.of(ned.buffer.get(%q)):send_keys("RET") ]]):format(terminal))
t.ok(t.term.wait_screen(terminal, "received-send these words", 10000), "the child read the selected text")
t.ok(t.term.wait_exit(terminal,10000))
t.eq(t.lua [[ return ned.window.current()==edit and edit.buffer==file ]],true)

local first = open("batch-one", t.script("echo first", "echo first"))
local second = open("batch-two", t.script("echo second", "echo second"))
local keep = open("other-job", t.script("echo other", "echo other"))
for _, name in ipairs({first, second, keep}) do t.ok(t.term.wait_exit(name, 10000)) end
row("live.side_focus")
t.keys "/"
t.type("batch finished")
t.keys "RET"
t.settle()
local panel = t.buffer("Live")
t.ok(panel:find(first, 1, true) and panel:find(second, 1, true), panel)
t.ok(not panel:find(keep, 1, true) and not panel:find(terminal, 1, true), panel)
t.advance(1000)
t.settle()
t.eq(t.echo() or "", "", "the selected terminal's output stays out of the message line")
row("live.side")
row("live.switch")
t.type("batch finished")
t.settle()
local shown = t.screen()
local pos = assert(shown:find("batch-one", 1, true), shown)
t.ok(shown:find("batch-two", pos, true) and not shown:find("other-job", 1, true), shown)
t.keys "C-g"
row("live.side_focus")
t.keys "K"
t.settle()
t.ok(t.screen():find("Close 2 finished", 1, true), t.screen())
local function restart_first()
  t.lua(([[ ned.spawn(function()
    edit:set_buffer(ned.buffer.get(%q))
    ned.command.run("terminal.restart", {}, {view=edit})
  end) ]]):format(first))
  t.settle()
  t.ok(t.term.wait_exit(first, 10000), "the restarted job also exited")
end
-- Restart one of the confirmed rows through a second window before answering.
restart_first()
t.keys "y"
t.settle()
t.eq(t.lua(([[ return ned.buffer.get(%q) ~= nil and ned.buffer.get(%q) == nil and ned.buffer.get(%q) ~= nil ]])
  :format(first, second, keep)), true, "close finished only affected the filtered entries")
t.keys "1 k"
t.settle()
t.ok(t.screen():find("Kill terminal " .. first .. "?", 1, true), t.screen())
restart_first()
t.keys "y"
t.settle()
t.expect_echo "That Live entry has closed or restarted"
t.ok(t.buffer(first) ~= nil, "the answer for the exited terminal cannot close its replacement")
t.keys "1 m"
t.settle()
restart_first()
t.type "Rename"
t.keys "RET"
t.settle()
t.expect_echo "That Live entry has closed or restarted"
t.lua [[ ned.opt.live.show_empty_groups = true; ned.opt.live.groups = {"agents"} ]]
t.settle()
t.ok(t.buffer("Live"):find("Agents 0", 1, true), t.buffer("Live"))

t.lua(([[ ned.space.switch("builds"); ned.space.switch("main")
  shared = ned.buffer.get(%q); ned.space.add_buffer(shared, "builds")
  ned.opt.live.groups = {"terminals"}; ned.opt.live.show_empty_groups = false
  ned.opt.live.group_by = "space"
]]):format(first))
row("live.side")
row("live.switch")
t.type("builds batch")
t.settle()
t.ok(t.screen():match("main%s+1") and t.screen():find(first, 1, true), t.screen())
t.lua [[ ned.space.remove_buffer(shared, "main") ]]
t.settle()
t.ok(t.screen():match("builds%s+1") and t.screen():find(first, 1, true), t.screen())
t.keys "C-g"
