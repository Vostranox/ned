-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc

local t = ned.test
t.scheme "emacs"
if t.term.engine() ~= "ghostty" then return end
local bash = t.windows and t.git_bash() or t.optional("bash")
if not bash then return end

local name = t.lua(([[
  return ned.terminal.open {
    cmd = { %q, "--noprofile", "--norc", "-i" },
    env = { PS1 = "ready> ", INPUTRC = "/dev/null", HISTFILE = "/dev/null" },
    placement = "window",
  }:buffer().name
]]):format(bash))
t.ok(t.term.wait_screen(name, "ready>", 10000), "Bash prompts")

for _, key in ipairs { "C-a", "C-d", "C-e", "C-s", "C-u", "M-a", "M-e" } do
  t.eq(t.lua(("return ned.keymap.lookup(%q).cmd"):format(key)), "terminal.send_typed", key)
end

t.term.type "b C-a e c h o SPC a C-e c RET"
t.ok(t.term.wait_screen(name, "\nabc\nready>", 10000), "C-a moves before b and C-e moves after it")
t.term.type "C-d"
t.ok(t.term.wait_exit(name, 10000), "C-d on the empty line exits Bash")
