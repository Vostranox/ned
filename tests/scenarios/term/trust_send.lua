-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: term, proc, api

-- Sending the current line can be the first use of the project's environment.
local t = ned.test
t.scheme "ned-adv360"
if t.term.engine() ~= "ghostty" then return end
t.proc.posix_shell()
t.resize(160, 30)
t.lua(([[ ned.opt.terminal.shell = %q ]]):format(t.command_line(t.shell("desk> "))))
t.file("work/.project", "")
t.file("work/.ned/project.toml", '[env]\nLEVEL = "trusted"\n')
local line = t.windows and "echo result-%LEVEL%" or "echo result-$LEVEL"
t.open(t.file("work/source.txt", line .. "\n"))
t.settle()
t.ok(t.api.wait_screen("Trust .ned/project.toml of work?", 10000), t.screen())
t.keys "C-g"
t.record_screens()
t.keys "M-x terminal.send_region RET"
t.ok(t.api.wait_screen("with LEVEL=trusted: trust?", 20000), t.screen() .. "\n" .. (t.buffer("Messages") or ""))
t.eq(t.lua [[ return #ned.terminal.list() ]], 0, "the new shell waits for approval")
t.settle()
t.keys "M-y"
t.ok(t.api.wait_screen("result-trusted", 20000), t.screen() .. "\n" .. (t.buffer("Messages") or ""))
t.eq(t.lua [[ return #ned.terminal.list() ]], 1)
for _, screen in ipairs(t.screens()) do
  t.ok(not screen:find("Not a terminal buffer", 1, true), "no premature subscription error")
end
