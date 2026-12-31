-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc

-- Insert untracked files above point, then release the last group after a level change.
local t = ned.test
t.scheme "ned-adv360"
t.resize(120, 30)
local dir = t.git.fixture("demo")
local script = t.file("held-git", [[
case " $* " in
  *" status -z --porcelain=v2 "*|*" ls-files -z --others "*) hold="$0.files" ;;
  *" diff --ita-invisible-in-index "*) hold="$0.staged" ;;
  *) exit 0 ;;
esac
while test -f "$hold"; do sleep .02; done
]])
t.file(script .. ".files", "")
t.file(script .. ".staged", "")
t.lua(("ned.opt.git.gutter = false; ned.opt.git.program = %q"):format(t.proc.script(script, "before_git")))
local repo = t.git.open(dir)
t.open(dir .. "/a.txt")

local function wait_for(row)
  for _ = 1, 300 do
    t.advance(20)
    if t.screen():find(row, 1, true) then return end
    t.git.wait_idle(repo, 20)
  end
  error(t.screen())
end

local function position(row)
  return assert(("\n" .. t.buffer("demo")):find("\n" .. row .. "\n", 1, true)) - 1
end

local function go(row)
  t.lua(("ned.view.current():set_selections({%d})"):format(position(row)))
  t.settle()
end

t.keys "M-x git.status_dwim RET"
wait_for("▶ Unstaged changes  2")
local unstaged = "Unstaged changes (2)"
go(unstaged)
t.record_cursor()
assert(os.remove(script .. ".files"))
wait_for("⊕ new.txt")
t.eq(t.lua("return ned.view.current():selections()[1].head"), position(unstaged), "point follows the heading")
for _, line in ipairs(t.cursor_lines()) do
  t.ok(line:find("Unstaged changes", 1, true), line)
end
t.keys "M-2"
wait_for("⊙ a.txt")
go "Untracked files (2)"
t.keys "TAB"
wait_for("▶ Untracked files  2")
t.record_screens()
assert(os.remove(script .. ".staged"))
t.ok(t.git.wait(20000))
for _, frame in ipairs(t.screens()) do
  t.ok(not frame:find("▶ Staged changes", 1, true), frame)
end

local function check()
  local screen = t.screen()
  t.ok(screen:find("▼ Unstaged changes  2", 1, true), screen)
  t.ok(screen:find("▼ Staged changes  1", 1, true), screen)
  t.ok(screen:find("▶ Untracked files  2", 1, true), screen)
end
check()
t.keys "g"
t.ok(t.git.wait(20000))
check()
