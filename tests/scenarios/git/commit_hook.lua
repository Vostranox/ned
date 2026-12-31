-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc

-- Once the message editor closes, a silent commit hook must be stoppable again.
local t = ned.test
local g = dofile(t.root() .. "/tests/data/git/prompt-at-point.lua")
t.proc.script(t.file(g.dir .. "/.git/hooks/commit-msg", "#!/bin/sh\n: > .git/checking\nexec sleep 60\n"))
g.command "git.status_dwim"
t.ok(t.git.wait(20000))
t.keys "c - a c"
g.wait(function() return t.lua "return ned.buffer.current().name" == "COMMIT_EDITMSG" end, "the message opens")
t.advance(31000)
t.lua [[ ned.buffer.current():insert(0, "Check my message") ]]
t.keys "C-c C-c"
g.wait(function()
  local marker = io.open(g.dir .. "/.git/checking")
  if marker then return marker:close() end
end, "the hook starts")
t.advance(31000)
t.keys "$"
g.point("process: demo", "waiting for input: commit")
t.keys "k"
g.wait(function() return t.screen():find("Kill git commit", 1, true) end, "confirm stopping the commit")
t.keys "y"
t.ok(t.git.wait(10000), "the commit stops before the hook returns")
