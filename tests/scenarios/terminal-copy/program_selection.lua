-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: clip

-- A mouse-aware agent gets the drag. After its press and release reports (six bytes each
-- in X10 encoding), it writes the selection to the clipboard with OSC 52.
local t = ned.test
if t.term.engine() ~= "ghostty" then return end
t.scheme "emacs"
local file = "selection.txt"
t.open(t.file(file, ""))
local function program_drag(backend)
  t.lua [[ ned.kill.new("older kill") ]]
  t.ext("clip", "wait_for", "older kill")
  local reports = t.file(backend .. ".log", "")
  local cmd = t.script(
    ([=[stty raw -echo && printf '\033[?1000hleft agent right ready' && head -c 12 > '%s' &&
        printf '\033]52;c;YWdlbnQ=\007' && exec cat]=]):format(reports),
    t.recorder_ps(reports, { prefix = "\\e[?1000hleft agent right ", after_bytes = 12,
      ["then"] = "\\e]52;c;YWdlbnQ=\\a" }))
  local source = t.lua(([[
    return ned.agents.start { kind = "claude", argv = %s, placement = "window", wait = false }:buffer().name
  ]]):format(t.source(cmd)))
  t.ok(t.term.wait_screen(source, "right ready", 10000), "the program is listening for its mouse")
  t.ext("pointer", "press",   { buffer = source, row = 0, col = 5 })
  t.ext("pointer", "move",    { buffer = source, row = 0, col = 10 })
  t.ext("pointer", "release", { buffer = source, row = 0, col = 10 })
  local mouse = "\27[M &!\27[M#+!"
  t.eq(t.term.wait_bytes(reports, mouse, 5000), mouse, "the agent receives the press and release")
  t.ext("clip", "wait_for", "agent")
  t.lua(("ned.window.current():set_buffer(ned.buffer.get(%q))"):format(file))
  t.keys "C-y"
  t.ext("clip", "wait")
end

program_drag("memory")
t.eq(t.buffer(file), "agent", "ned pastes the program's selection")
t.ext("clip", "without_primary")
program_drag("without_primary")
t.eq(t.buffer(file), "agentagent", "the same selection pastes without PRIMARY")
