-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: term

local t = ned.test
if t.term.engine() ~= "ghostty" then return end
t.scheme "ned-adv360"
t.file("work/.project", "")
t.open(t.file("work/line.txt", "hello\n"))
t.lua(([[
  ned.opt.terminal.shell = %q
  ned.opt.terminal.default_target = "quake"
  edit = ned.window.current()
  ned.spawn(function() ned.command.run("terminal.cd", { edit.buffer.dir }) end)
]]):format(t.command_line(t.shell("desk> "))))
t.ok(t.api.wait_screen("Terminal directory", 10000), t.screen())
-- The ordinary shell owns the destination. Only the second shell owns the toggle.
t.lua [[
  recipient = ned.terminal.target()
  recipient:rename("inbox")
  ned.window.side("bottom"):close()
]]
t.keys "M-x terminal.toggle RET"
t.settle()
t.lua [[ shell = ned.terminal.of(ned.buffer.current()); shell:rename("runner") ]]
t.ok(t.term.wait_screen("runner", "desk>", 10000))
t.keys "M-m h q"
t.settle()
t.lua [[
  ned.tab.new { name = "owner", buffer = shell:buffer() }
  ned.tab.select(1)
  edit:split("right"):set_buffer(recipient:buffer())
  edit:select()
]]
t.keys "M-x session.save RET"
t.expect_echo "Session saved"
t.lua [[ ned.tab.close_others(); shell:kill(); recipient:kill() ]]
t.settle()
t.keys "M-x session.restore RET"
t.settle()
t.ok(t.term.wait_screen("inbox", "desk>", 10000))
t.ok(t.buffer("runner"):find("comes back from the session", 1, true), t.buffer("runner"))
t.lua [[
  for _, w in ipairs(ned.window.list()) do
    if w.buffer.name == "line.txt" then w:select() end
  end
]]
t.eq(t.lua [[ return ned.terminal.target():name() ]], "inbox")
t.keys "M-x terminal.toggle RET"
t.settle()
t.ok(t.term.wait_screen("runner", "desk>", 10000))
t.eq(t.lua [[ return ned.buffer.current().name ]], "runner")
t.eq(t.lua [[ return #ned.terminal.list() ]], 2)
t.keys "M-m h q"
t.settle()
t.eq(t.lua [[ return ned.buffer.current().name ]], "line.txt")
