-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: term

local t = ned.test
t.scheme "emacs"
if t.term.engine() ~= "ghostty" then return end
t.open(t.file("region.txt", "echo ONE; echo OUTSIDE\necho TWO; echo AFTER\n"))
local received = t.file("keys", "")
local name = t.lua(([[
  rec = ned.terminal.open { cmd = %s, name = "box", placement = "hidden" }
  return rec:buffer().name
]]):format(t.source(t.recorder(received, "\\e[?2004h"))))
t.ok(t.term.wait_screen(name, "ready", 10000))
local function rectangle()
  t.lua [[ ned.window.current():set_selections({0}) ]]
  t.keys "C-x SPC C-n C-f C-f C-f C-f C-f C-f C-f C-f"
end
rectangle()
t.keys "M-m c h"
t.ok(t.lua [[ return ned.buffer.current():text():find("echo ONE\necho TWO", 1, true) ~= nil ]], t.screen())
t.keys "C-g"
local paste = "\27[200~echo ONE\necho TWO\27[201~"
rectangle()
t.lua [[ edit = ned.window.current(); ned.opt.live.follow = true ]]
t.keys "M-m l o"
t.settle()
t.lua [[
  local w = ned.window.current()
  w:set_selections({assert(w.buffer:text():find("box", 1, true)) - 1})
]]
t.settle()
t.eq(t.lua [[ return edit.buffer.name ]], "Live preview")
t.keys "s"
t.eq(t.term.wait_bytes(received, paste, 10000), paste)
t.keys "q"
t.settle()
rectangle()
t.keys "M-x terminal.send RET"
t.eq(t.term.wait_bytes(received, paste .. paste, 10000), paste .. paste)
