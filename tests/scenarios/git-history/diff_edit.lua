-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Editing an unstaged diff updates the worktree. Staged and committed diffs reject edits.
-- ext: git, pointer

local t = ned.test
t.scheme "ned-adv360"
local dir = t.git.fixture("demo")
local repo = t.git.open(dir)
t.open(dir .. "/a.txt")
t.git.wait(20000)
t.keys "M-x"
t.type "git.diff_unstaged"
t.keys "RET"
t.git.wait(20000)

local function go_end(text, buffer)
  buffer = buffer or "diff: demo"
  local shown = t.buffer(buffer)
  t.ok(shown, "no buffer " .. buffer)
  local s = "\n" .. shown
  local at = s:find("\n" .. text .. "\n", 1, true)
  t.ok(at, "no line " .. text)
  t.lua(("ned.view.current():set_selections({%d})"):format(at - 1 + #text))
end

go_end "+line 3 changed"
t.keys "M-a"
t.settle()
t.ok(t.lua "return ned.buffer.current().read_only == false", "the diff is being edited")
t.eq(t.lua "return ned.modal.current()", "normal", "in normal state")
local xy = t.lua [[
  local w = ned.window.current()
  return { w:xy_of(w:selections()[1].head - 2) }
]]
t.click { row = xy[2], col = xy[1] }
t.click { row = xy[2], col = xy[1], clicks = 2 }
t.eq(t.lua "return ned.buffer.current().name", "diff: demo", "double-clicks stay in the editable diff")
go_end "+line 3 changed"
local before = t.git.snapshot(repo).generation
t.keys "t"
t.type " now"
t.keys "ESC"
t.settle()
local file = t.buffer("a.txt")
t.ok(file:find("\nline 3 changed now\n", 1, true), "the file's buffer took the edit")
t.eq(t.git.snapshot(repo).generation, before, "no git process read the repository while typing")

go_end " line 4"
t.keys "t"
t.type "X"
-- Typing Return would inherit the diff line's indentation.
t.lua [[ ned.buffer.current():insert(ned.view.current():selections()[1].head, "\nnew") ]]
t.keys "ESC"
t.settle()
local screen = t.screen()
t.ok(screen:find("\n  4     line 4%s*\n"), "the old line shows removed, numbered on the old side:\n" .. screen)
t.ok(screen:find("\n      4 line 4X%s*\n"), "the edited line shows added, numbered on the new side")
t.ok(screen:find("\n      5 new%s*\n"), "the typed line is added as line 5")
t.ok(screen:find("\n  5   6 line 5%s*\n"), "the lines below it move down on the new side")
t.ok(screen:find("@@ %-1,6 %+1,7 @@"), "the @@ ranges count the new line")
t.ok(t.buffer("a.txt"):find("\nline 4X\nnew\nline 5\n", 1, true), "the file's buffer took both edits")
t.ok(t.lua "return ned.buffer.get('a.txt').modified", "a.txt is modified, not saved")
t.keys "C-x C-s"
t.settle()
for _ = 1, 100 do
  if t.git.git(dir, "diff", "--", "a.txt").stdout:find("+line 3 changed now", 1, true) then
    break
  end
  t.git.wait_idle(repo, 100)
  t.settle()
end
t.ok(t.git.git(dir, "diff", "--", "a.txt").stdout:find("+line 3 changed now", 1, true), "C-x C-s saved a.txt")
t.git.wait(20000)
t.ok(t.buffer("diff: demo"):find("\n+line 3 changed now\n", 1, true), "the diff read the repository again")

local saved = t.buffer("a.txt")
go_end "+line 3 changed now"
t.keys "M-a"
t.settle()
t.keys "t"
t.type " again"
t.keys "ESC"
t.settle()
t.ok(t.buffer("a.txt"):find("line 3 changed now again", 1, true), "the file's buffer took the edit")
t.keys "M-a"
t.git.wait(20000)
t.ok((t.echo() or ""):find("Edits abandoned", 1, true), "M-a abandons: " .. tostring(t.echo()))
t.eq(t.buffer("a.txt"), saved, "a.txt's buffer is back")
t.ok(not t.lua "return ned.buffer.get('a.txt').modified", "and unmodified")
t.eq(t.lua [[ return ned.keymap.lookup("L").cmd ]], "git.log_refresh", "after aborting the edit")

t.keys "M-x"
t.type "git.diff_staged"
t.keys "RET"
t.git.wait(20000)
go_end "+    return 10"
t.keys "M-a"
t.settle()
t.eq(t.echo(), "Staged changes cannot be edited: u unstages them, C-RET opens the file at this line",
  "a staged hunk refuses, naming what to do instead")
t.eq(t.lua [[ return ned.keymap.lookup("L").cmd ]], "git.log_refresh", "after the refused edit")

t.keys "M-x"
t.type "git.show_commit"
t.keys "RET"
for _ = 1, 100 do
  if t.lua("return ned.buffer.current().name"):find("Minibuf", 1, true) then
    break
  end
  t.git.wait(100)
end
t.type "main"
t.keys "RET"
for _ = 1, 100 do
  if (t.buffer("revision: demo") or ""):find("\n+fn helper() {}\n", 1, true) then
    break
  end
  t.git.wait(100)
  t.settle()
end
go_end("+fn helper() {}", "revision: demo")
t.keys "M-a"
t.settle()
t.eq(t.echo(), "A commit's diff cannot be edited: C-RET opens the file at this line",
  "a commit's hunk refuses, naming what to do instead")
t.keys "C-RET"
for _ = 1, 100 do
  if t.lua "return ned.buffer.current().name" == "lib.rs" then
    break
  end
  t.git.wait(100)
  t.settle()
end
t.eq(t.lua "return ned.buffer.current().name", "lib.rs", "C-RET opens the work tree's file, as it says")
