-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc

local t = ned.test
local script = t.file("second-range", [[
case " $* " in
  *" diff "*" main~2..main "*)
    : > "$0.entered"
    while test -f "$0.hold"; do sleep .02; done ;;
esac
]])
t.lua(("ned.opt.git.program = %q"):format(t.proc.script(script, "before_git")))
local g = assert(loadfile(t.root() .. "/tests/data/git/prompt-at-point.lua"))("linear")
local function range(text)
  g.command("git.diff_range")
  g.wait(function() return t.screen():find("Diff for range", 1, true) end, "the range prompt")
  t.type(text)
  t.keys "RET"
end

local diff = "diff: linear"
range("main~2..main~1")
g.point(diff, "+more")
local before = t.buffer(diff)
local first = g.git("rev-parse", "main~1")
t.file(script .. ".hold", "")
range("main~2..main")
g.wait(function()
  local f = io.open(script .. ".entered")
  if f then f:close(); return true end
end, "the second range is loading")
t.keys "M-w"
g.wait(function() return t.lua "return ned.kill.get()" == first end, "copy uses the visible range")
t.keys "C-g"
t.settle()
assert(os.remove(script .. ".hold"))
t.git.wait(20000)
t.eq(t.buffer(diff), before, "quit keeps the old rows")
t.keys "D C-x C-k -w -U 0 RET"
local function choices()
  return t.lua [[return table.concat(ned.menu.args(), " ")]]
end
local pending = choices()
t.ok(pending:find("--ignore-all-space", 1, true) and pending:find("--unified=0", 1, true), pending)
t.keys "t"
t.ok(t.git.wait(20000))
t.keys "D"
t.eq(choices(), pending, "refining the display preserves the pending diff switches")
t.keys "f"
g.point(diff, "Changes in main~1..main~2")
t.keys "D"
t.eq(choices(), pending, "reversing the range uses those switches")
t.keys "C-g"
