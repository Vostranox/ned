-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox
-- ext: git, proc

-- Git has emitted one complete file but the last file still needs EOF.
local t = ned.test
t.resize(120, 40)
local script = t.file("held-diff", [[
case " $* " in
  *" for-each-ref "*" refs/heads/main "*)
    while test -f "$0.refs"; do sleep .02; done ;;
  *" diff "*" main~2..main "*)
    : > "$0.entered"
    while test -f "$0.hold"; do sleep .02; done ;;
esac
]])
t.lua(("ned.opt.git.gutter = false; ned.opt.git.program = %q"):format(t.proc.script(script, "after_git")))
local g = assert(loadfile(t.root() .. "/tests/data/git/prompt-at-point.lua"))("linear")
t.file(script .. ".hold", "")
local buf = "diff: linear"
g.command("git.diff_range")
g.wait(function() return t.screen():find("Diff for range", 1, true) end, "the range prompt")
t.type "main~2..main"
-- A late answer from the initial branch read must not restart the stopped diff.
t.file(script .. ".refs", "")
t.keys "RET"
local function entered()
  local f = io.open(script .. ".entered")
  if f then f:close(); return true end
end
g.point(buf, "modified   README.md")
g.wait(entered, "the first diff is held open")
local batch = t.buffer(buf)
-- The held branch read can also be in the process log. Stop just the range diff.
t.keys "$"
g.point("process: linear", "run git diff --no-ext-diff")
t.keys "k"
g.wait(function() return t.screen():find("Kill git diff ", 1, true) end, "confirm stopping the diff")
t.keys "y"
assert(os.remove(script .. ".refs"))
t.keys "q"
t.ok(t.git.wait(5000), "the stopped diff stays stopped when refs arrive")
local stopped = t.buffer(buf)
assert(os.remove(script .. ".entered"))
t.keys "g"
g.wait(entered, "refresh started a second diff")
local file = "modified   README.md"
local stat = "README.md |"
g.point(buf, stat)
t.keys "RET"
local function point()
  return t.lua "return ned.view.current():selections()[1].head"
end
t.eq(point(), assert(t.buffer(buf):find(file, 1, true)) - 1, "visit while the diff is streaming")
t.lua "ned.window.delete_others()"
t.resize(120, 7)
t.lua "ned.view.current():recenter()"
t.settle()
local above = assert(t.screen():match("^(.-)⊙ README.md"))
local _, rows = above:gsub("\n", "")
t.lua(("ned.view.current():scroll(%d)"):format(rows))
t.settle()
t.ok(t.screen():match("^⊙ README.md"), t.screen())
t.record_screens()
t.record_cursor()
assert(os.remove(script .. ".hold"))
t.ok(t.git.wait(20000))
for _, listing in ipairs {batch, stopped} do
  t.ok(listing:find("README.md |", 1, true), listing)
  t.ok(not listing:find("file changed", 1, true), listing)
end
t.ok(t.buffer(buf):find("2 files changed", 1, true), t.screen())
local at = assert(t.buffer(buf):find(file, 1, true))
t.eq(point(), at - 1, "point stays on the first patch")
local cursors = t.cursor_lines()
for i, frame in ipairs(t.screens()) do
  t.ok(not frame:find("1 file changed", 1, true), frame)
  t.ok(frame:match("^⊙ README.md"), frame)
  t.ok(cursors[i]:find("⊙ README.md", 1, true), frame)
end
t.keys "M-x jump.back RET"
t.eq(point(), assert(t.buffer(buf):find("\nREADME%.md +|")), "back to the file below the new summary")
t.keys "M-x jump.forward RET"
t.eq(point(), at - 1, "forward to the patch")

-- Refreshing this diff produces README.md before src/lib.rs. A partial replacement
-- would move point to the first file and leave it there even after the second arrived.
g.point(buf, "+fn helper() {}")
local old, selected = t.buffer(buf), point()
assert(os.remove(script .. ".entered"))
t.file(script .. ".hold", "")
t.keys "D -w g"
g.wait(entered, "the refresh is waiting for EOF")
t.eq(t.buffer(buf), old, "the complete diff stays visible during refresh")
t.eq(point(), selected, "the last file stays selected")
assert(os.remove(script .. ".hold"))
t.ok(t.git.wait(20000))
t.eq(point(), selected, "the refreshed diff keeps the selected line")
