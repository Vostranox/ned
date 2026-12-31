-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: term

-- A send to a saved project destination loads its owner even if a duplicate
-- started first. Visiting the saved tab must reach the same terminal.
local t = ned.test
if t.term.engine() ~= "ghostty" then return end
t.scheme "ned-adv360"
t.file("work/.project", "")
t.open(t.file("work/line.txt", "hello\n"))
t.lua(([[
  ned.opt.terminal.shell = %q
  ned.opt.terminal.default_target = "dev"
  local function shell()
    return ned.terminal.open { name = "dev", placement = "hidden" }
  end
  owner, duplicate = shell(), shell()
  owner:rename("runner")
  edit = ned.window.current()
  ned.tab.new { name = "owner", buffer = owner:buffer() }
  ned.tab.select(1)
  edit:split("right"):set_buffer(duplicate:buffer())
  edit:select()
]]):format(t.command_line(t.shell("desk> "))))
t.ok(t.term.wait_screen("runner", "desk>", 10000))
t.ok(t.term.wait_screen("dev<2>", "desk>", 10000))
t.eq(t.lua [[ return ned.terminal.target() == owner ]], true)
t.keys "M-x session.save RET"
t.expect_echo "Session saved"
t.lua [[ ned.tab.close_others(); owner:kill(); duplicate:kill() ]]
t.settle()
t.keys "M-x session.restore RET"
t.settle()
t.ok(t.term.wait_screen("dev<2>", "desk>", 10000))
t.ok(t.buffer("runner"):find("comes back from the session", 1, true), t.buffer("runner"))
t.lua [[
  for _, w in ipairs(ned.window.list()) do
    if w.buffer.name == "line.txt" then w:select() end
  end
]]
t.keys "M-x terminal.insert_screen RET"
t.settle()
t.ok(t.term.wait_screen("runner", "desk>", 10000))
t.eq(t.lua [[ return ned.terminal.target():name() ]], "runner")
t.eq(t.lua [[ return #ned.terminal.list() ]], 2)
t.lua [[ restored = ned.terminal.target(); ned.tab.select("owner") ]]
t.settle()
t.ok(t.lua [[ return ned.buffer.current() == restored:buffer() ]])
t.eq(t.lua [[ return ned.terminal.target() == restored ]], true)
t.eq(t.lua [[ return #ned.terminal.list() ]], 2)
t.lua [[ restored:kill() ]]
t.settle()
t.eq(t.lua [[ return ned.terminal.target() == nil ]], true, "the duplicate never inherits the destination")
