-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc

-- Only the tip matches. A second match would require a walk to the root.
local t = ned.test
local script = t.file("log-more", [[
case " $* " in
  *" log "*" -n2 "*"-Ghelper "*)
    : > "$0.entered"
    while test -f "$0.hold"; do sleep .02; done ;;
esac
]])
t.lua(("ned.opt.git.program = %q"):format(t.proc.script(script, "before_git")))
local g = dofile(t.root() .. "/tests/data/git/prompt-at-point.lua")
g.command("git.status")
g.point("demo", "Add helper")
t.file(script .. ".hold", "")
t.keys "l -n -n 1 RET -G"
t.type "helper"
t.keys "RET l"
g.wait(function()
  local f = io.open(script .. ".entered")
  if f then f:close(); return true end
end, "Git is checking for a second match")
g.point("log: demo", "Add helper")
assert(os.remove(script .. ".hold"))
t.git.wait(20000)
t.ok(not t.buffer("log: demo"):find("show more history", 1, true), "no second match")
