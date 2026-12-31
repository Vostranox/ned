-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc

-- A patch carries its commit even when the metadata cannot be read.
local t = ned.test
t.resize(140, 32)
local script = t.file("held-headers", [[
case " $* " in
  *" log --no-walk --decorate=full "*)
    : > "$0.entered"
    while test -f "$0.hold"; do sleep .02; done
    echo "cannot read metadata" >&2
    exit 1 ;;
esac
]])
t.lua(("ned.opt.git.gutter = false; ned.opt.git.program = %q"):format(t.proc.script(script, "before_git")))
local g = assert(loadfile(t.root() .. "/tests/data/git/prompt-at-point.lua"))("linear")
local oid = g.git("rev-parse", "HEAD~1")
t.file(script .. ".hold", "")
g.command("git.show_commit")
g.wait(function() return t.screen():find("Show commit", 1, true) end, "the commit prompt")
t.type(oid)
t.keys "RET"
local buf = "revision: linear"
g.point(buf, "+more")
g.wait(function()
  local f = io.open(script .. ".entered")
  if f then f:close(); return true end
end, "metadata read started")

local function defaults()
  t.ok(not t.buffer(buf):find("CommitDate:", 1, true))
  for _, command in ipairs {"git.find_file", "git.checkout"} do
    g.command(command)
    g.selected(oid)
    t.keys "C-g"
  end
end
defaults()
assert(os.remove(script .. ".hold"))
t.ok(t.git.wait(20000))
g.wait(function() return t.screen():find("cannot read metadata", 1, true) end, "the failed read")
g.point(buf, "+more")
defaults()
