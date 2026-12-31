-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: term, proc, api

-- A saved terminal's directory has since become an ordinary file.
local t = ned.test
if t.term.engine() ~= "ghostty" then return end
t.scheme "emacs"
local dir = t.file("work/marker", ""):match("^(.*)/marker$")
local name = t.lua(([[
  _G.saved = ned.terminal.open { cmd = %s, cwd = %q, name = "saved", placement = "window" }
  return saved:buffer().name
]]):format(t.source(t.shell("here> ")), dir))
t.ok(t.term.wait_screen(name, "here>", 10000), "the shell started in the saved folder")
t.lua [[ ned.spawn(function() ned.command.run("session.save") end) ]]
t.ok(t.api.wait_screen("Session saved", 10000), t.screen())
t.lua [[ saved:kill() ]]
t.settle()
assert(os.rename(dir, dir .. "-old"))
t.file("work", "ordinary file")
t.lua [[ ned.spawn(function() ned.command.run("session.restore_snapshot") end) ]]
t.ok(t.api.wait_screen("Restore snapshot", 10000), t.screen())
t.keys "RET"
for _ = 1, 300 do
  t.settle()
  if (t.buffer("Messages") or ""):find("not a directory", 1, true) then break end
  t.proc.run("sleep", "0.02")
end
t.ok((t.buffer("Messages") or ""):find("not a directory", 1, true), t.buffer("Messages"))
t.eq(t.lua [[ return #ned.terminal.list() ]], 0, "no shell was started in the file")
