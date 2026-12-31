-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: clip

-- Terminal copy mode starts at the program cursor and can search and copy scrollback.

local t = ned.test
t.scheme "ned-adv360"
if t.term.engine() ~= "ghostty" then
  print("terminal-copy/copy: this build has no terminal engine")
  return
end
local file = t.file("pasted", "")
local name = t.lua(([[
  return ned.terminal.open {
    cmd = %s,
    name = "copy",
  }:buffer().name
]]):format(t.source(t.script(
  ("i=0; while [ $i -lt 400 ]; do echo row$i; i=$((i+1)); done; echo 'copy me please'; " ..
    "stty raw -echo && printf '\\033[?2004h' && printf ready && exec cat > '%s'"):format(file),
  t.recorder_ps(file, { before = "0..399 | ForEach-Object { 'row' + $_ }; 'copy me please'", prefix = "\\e[?2004h" })))))
t.ok(t.term.wait_screen(name, "ready", 10000), "the program waits for a paste")
local function state()
  return t.lua [[ return ned.terminal.list()[1]:state() ]]
end

t.keys "C-s"
t.eq(state(), "copy", "C-s is copy state")
t.keys "C-r r o w 1 7 3 RET"
t.eq(t.lua [[
  local w = ned.window.current()
  return w.buffer:line(w.buffer:line_col(w:selections()[1].head).line)
]], "row173", "isearch went far up the history")

t.keys "C-s c o p y RET j n o"
t.keys "l"
t.eq(t.lua [[ return (ned.kill.get(0)) ]], "copy me please", "l copied the region")
t.eq(t.ext("clip", "clipboard"), "copy me please", "l copied it to the clipboard too")
t.eq(state(), "char", "l goes back to char")

t.keys "C-s u"
t.eq(state(), "char", "u goes back to char")
local pasted
for _ = 1, 250 do
  pasted = t.term.bytes(file)
  if pasted ~= "" then
    break
  end
  t.term.wait_screen(name, "never shown", 20)
end
t.eq(pasted, "\27[200~copy me please\27[201~", "the paste reached the program bracketed")
