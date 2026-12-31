-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A job's clipboard request leaves the next keys with the terminal.

local t = ned.test
t.area_keys()
if t.term.engine() ~= "ghostty" then
  print("term/job_prompt: this build has no terminal engine")
  return
end
t.lua [[ ned.option.set("terminal.osc52", "ask") ]]
local file = t.file("keys", "")
local name = t.lua(([[
  return ned.terminal.open {
    cmd = %s,
    name = "rec",
  }:buffer().name
]]):format(t.source(t.script(
  ("stty raw -echo && printf ready && head -c 2 > '%s' && printf '\\033]52;c;aGk=\\007' && exec cat >> '%s'")
    :format(file, file),
  t.recorder_ps(file, { after_bytes = 2, ["then"] = "\\e]52;c;aGk=\\a" })))))
t.ok(t.term.wait_screen(name, "ready", 10000), "the recorder runs")
t.term.hold_route()
t.eq(t.term.type("a b").bypassed, 2, "the first keys go straight to the program")

local asked = false
for _ = 1, 400 do
  t.settle()
  if t.screen():find("wants to copy", 1, true) then
    asked = true
    break
  end
  t.term.wait_screen(name, "never shown", 10)
end
t.ok(asked, "the program's clipboard write asks")

local typed = t.term.type("x y n SPC", { stale = true })
t.eq(typed.bypassed, 0, "a stale terminal route still goes through the core")
t.eq(t.term.wait_bytes(file, "abxyn ", 10000), "abxyn ", "every key still reaches the running job")
t.settle()
t.ok(t.screen():find("wants to copy", 1, true), "the clipboard request still needs a decision")
t.ok(not (t.buffer("Messages") or ""):find("copied 2 B", 1, true), "typing granted no permission")

t.keys "M-y"
t.settle()
t.expect_messages("copied 2 B to the clipboard")
