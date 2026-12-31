-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc

-- A failed count must leave the new listing and still-valid counts in place.
local t = ned.test
local script = t.file("held-count", [[
case " $* " in
  *" rev-list --count "*|*"%(ahead-behind:"*)
    if test -f "$0.hold"; then
      : > "$0.entered"
      while test -f "$0.hold"; do sleep .02; done
      echo "count failed" >&2
      exit 1
    fi ;;
esac
]])
t.lua(("ned.opt.git.gutter = false; ned.opt.git.program = %q"):format(t.proc.script(script, "before_git")))
local g = assert(loadfile(t.root() .. "/tests/data/git/prompt-at-point.lua"))("linear")
local buf = "refs: linear"
g.command("git.refs_commit_count")
g.selected("branch")
t.keys "RET"
g.point(buf, "main")
t.ok(t.git.wait(20000))
t.file(script .. ".hold", "")
g.git("branch", "fresh", "HEAD~1")
t.keys "g"
g.wait(function()
  local f = io.open(script .. ".entered")
  if f then f:close(); return true end
end, "the count started")
g.point(buf, "fresh")
local held = t.buffer(buf)
assert(os.remove(script .. ".hold"))
t.ok(t.git.wait(20000))
t.ok(t.buffer(buf):find("fresh", 1, true), t.screen())
t.ok(t.buffer(buf):find("count failed", 1, true), t.screen())
for _, listing in ipairs {held, t.buffer(buf)} do
  t.ok(listing:match("main +0 +%x+ Add helper"), listing)
  t.ok(listing:match("fresh +%x+ Update readme"), listing)
end
