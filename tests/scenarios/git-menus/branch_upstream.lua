-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc

local t = ned.test
local script = t.file("hold-upstream", [[
case " $* " in
  *" branch --unset-upstream "*)
    : > "$0.started"
    while test -f "$0.hold"; do sleep .02; done ;;
esac
]])
t.lua(("ned.opt.git.program = %q"):format(t.proc.script(script, "before_git")))
local g = dofile(t.root() .. "/tests/data/git/prompt-at-point.lua")
local original = t.buffer("a.txt")
t.eq(t.lua [[ return ned.keymap.lookup("x").cmd ]], "edit.kill_whole_line")
g.command("git.branch_configure")
g.wait(function() return (t.buffer("menu") or ""):find("branch.main.merge refs/heads/main", 1, true) end,
  "Configure branch shows the upstream")
t.file(script .. ".hold", "")
t.keys "u"
g.wait(function()
  local started = io.open(script .. ".started", "rb")
  if started then started:close(); return true end
end, "Git started removing the upstream")
t.advance(500)
t.settle()
t.keys "x"
local during = t.buffer("a.txt")
local guarded = t.lua [[ return ned.keymap.lookup("x").undefined ]]
assert(os.remove(script .. ".hold"))
t.ok(t.git.wait(20000))
t.ok(guarded, "the menu still owns x while the write is pending")
t.eq(during, original)
t.eq(t.buffer("a.txt"), original)
t.eq(t.git.git(g.dir, "config", "--get", "branch.main.merge").code, 1)
t.keys "d"
t.type "example"
t.keys "RET"
t.ok(t.git.wait(20000))
t.eq(g.git("config", "branch.main.description"), "example", "a real prompt receives the letters")
t.keys "C-g"
