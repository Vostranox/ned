-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Reserved keys and passthrough determine which terminal input reaches the program.

local t = ned.test
t.scheme "ned-adv360"
if t.term.engine() ~= "ghostty" then
  print("term/reserved: this build has no terminal engine")
  return
end
local file = t.file("keys", "")
local name = t.lua(([[
  return ned.terminal.open {
    cmd = %s, name = "rec",
    placement = "window",
  }:buffer().name
]]):format(t.source(t.recorder(file))))
t.ok(t.term.wait_screen(name, "ready", 10000), "the recorder runs")

for _, step in ipairs {
  { "<f12>", "passthrough" },
  { "C-s C-d M-m", "passthrough" },
  { "<f12>", "char" },
  { "C-s", "copy" },
  { "t", "char" },
} do
  t.keys(step[1])
  t.eq(t.lua [[ return ned.terminal.list()[1]:state() ]], step[2], "after " .. step[1])
end
local sent = "\19\4\27m"
t.eq(t.term.wait_bytes(file, sent, 10000), sent, "reserved keys in passthrough only")

t.lua [[ ned.terminal.keys.reserve { ["C-t"] = { send = "<up>" } } ]]
t.keys "C-a C-e C-t"
t.keys "M-m C-a M-m C-d M-m C-e M-m C-s M-m C-u M-m M-a M-m M-e M-m M-m"
t.keys "M-m C-q C-u"
sent = sent .. "\27[B\27[A\27[A\1\4\5\19\21\27a\27e\27m\21"
t.eq(t.term.wait_bytes(file, sent, 10000), sent, "arrows, a reserved chord, literal chords, a quoted key")
t.eq(t.lua [[ return ned.terminal.list()[1]:state() ]], "char", "and the terminal stays in char state")

t.keys "M-m a a"
local captured = ""
for _ = 1, 500 do
  if t.lua [[ return ned.buffer.get("term-capture: rec") ~= nil ]] then
    captured = t.buffer("term-capture: rec")
    if captured:find("ready", 1, true) then
      break
    end
  end
  t.term.wait_screen(name, "never shown", 10)
end
t.ok(captured:find("ready", 1, true), "the screen went to term-capture: rec")

t.lua(("ned.option.set('terminal.shell', %q)"):format(t.command_line(t.shell("$ "))))
t.keys "M-m h s"
t.eq(t.lua [[ return #ned.terminal.list() ]], 2, "M-m h s splits with a new terminal")
t.eq(t.lua [[ return ned.window.list()[1].buffer.name ]], name, "the recorder stays on the left")
t.eq(t.lua [[ return ned.window.list()[2].buffer.name ]], t.lua [[ return ned.buffer.current().name ]],
  "the new shell is selected on the right")
t.keys "M-m e t"
t.eq(t.lua [[ return #ned.terminal.list() ]], 3, "M-m e t opens one in a new tab")

t.lua [[ ned.opt.keys.leader_alt = "C-a" ]]
t.settle()
t.eq(t.lua [[ return ned.keymap.lookup("C-a [").cmd ]], "terminal.copy_mode", "the leader takes priority over Down")
