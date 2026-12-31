-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: term, proc
-- Without OSC 133 prompt marks, line mode leaves the terminal in character state.

local t = ned.test
t.scheme "ned-adv360"
if t.term.engine() ~= "ghostty" then
  print("term-line/no_marks: this build has no terminal engine")
  return
end
t.file(".project", "")
t.lua [[ ned.option.set("terminal.line_mode", true) ]]
local name = t.lua(([[
  return ned.terminal.open { cmd = %s, name = "sh", placement = "window" }:buffer().name
]]):format(t.source(t.shell("$ "))))
t.ok(t.term.wait_screen(name, "$", 10000), "sh shows its prompt")
t.proc.run("sleep", "0.3")
t.settle()

local function state()
  return t.lua [[ return ned.terminal.list()[1]:state() ]]
end

t.eq(state(), "char", "no marks: char state")
t.term.type "e c h o SPC t a SPC t i RET"
t.ok(t.term.wait_screen(name, "\nta ti\n", 10000), "the keys went to the shell, t included")
t.proc.run("sleep", "0.3")
t.settle()
t.eq(state(), "char", "still char state after a command")
t.keys "C-s"
t.eq(state(), "copy", "C-s still enters copy state")
t.keys "M-x terminal.select_output RET"
t.settle()
t.ok((t.echo() or ""):find("no command marks since startup", 1, true), "the selection explains the missing shell marks")
t.keys "t"
t.eq(state(), "char", "and t goes back to char, with no prompt marked")

local ok, err = t.config(t.key_example "modal")
t.ok(ok, err)
t.settle()
t.lua [[ ned.modal.keys("normal", { r = "modal.insert_replace" }) ]]
for _, key in ipairs { "i", "r" } do
  t.keys "M-m ["
  t.eq(t.lua [[ return ned.modal.current() ]], "copy")
  t.keys(key)
  t.eq(t.lua [[ return ned.modal.current() ]], "char", key .. " returns to the unmarked shell")
end
