-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, pointer

-- Status sections fold and navigate by visible level and restore the previous layout on exit.

local t = ned.test
t.scheme "ned-adv360"
local dir = t.git.fixture("demo")
t.git.open(dir)
t.open(dir .. "/a.txt")

local function current()
  return t.lua "return ned.buffer.current().name"
end

local function line()
  return t.lua [[
    local b, v = ned.buffer.current(), ned.view.current()
    return b:line(b:line_col(v:selections()[1].head).line)
  ]]
end

local function go(text)
  local s = "\n" .. t.buffer(current())
  local at = s:find("\n" .. text .. "\n", 1, true)
  t.ok(at, "no line " .. text)
  t.lua(("ned.view.current():set_selections({%d})"):format(at - 1))
end

local function shows(text)
  return t.screen():find(text, 1, true) ~= nil
end

local function cell(text)
  local at = assert(t.buffer(current()):find(text, 1, true), text)
  local xy = t.lua(("return { ned.window.current():xy_of(%d) }"):format(at - 1))
  t.ok(xy[2], "no visible " .. text .. ":\n" .. t.screen())
  return { col = xy[1], row = xy[2] }
end

-- tests/data/git/status/demo.txt (its blank context lines hold one space).
local EXPANDED = table.concat({
  "Head:     main Add helper",
  "Merge:    origin/main Upstream change",
  "Tag:      v1.0 (2)",
  "",
  "Untracked files (2)",
  "new.txt",
  "tmpdir/",
  "",
  "Unstaged changes (2)",
  "modified   a.txt",
  "@@ -1,6 +1,6 @@",
  " line 1",
  " line 2",
  "-line 3",
  "+line 3 changed",
  " line 4",
  " line 5",
  " line 6",
  "@@ -27,7 +27,7 @@ line 26",
  " line 27",
  " line 28",
  " line 29",
  "-line 30",
  "+line 30 changed",
  " line 31",
  " line 32",
  " line 33",
  "modified   b.py",
  "@@ -3,4 +3,4 @@ def f():",
  " ",
  " ",
  " def g():",
  "-    return 2",
  "+    return 20",
  "",
  "Staged changes (1)",
  "modified   b.py",
  "@@ -1,5 +1,5 @@",
  " def f():",
  "-    return 1",
  "+    return 10",
  " ",
  " ",
  " def g():",
  "",
  "Stashes (1)",
  "stash@{0} On main: WIP stash",
  "",
  "Unmerged into origin/main (1)",
  "fb3571c main Add helper",
  "",
  "Unpulled from origin/main (1)",
  "c368252 origin/main Upstream change",
  "",
  "",
}, "\n")

t.keys "C-x g"
t.ok(t.git.wait(20000), "the status settles")
t.eq(current(), "demo")
t.eq(t.lua "return ned.buffer.current().mode", "git-status")
t.eq(line(), "new.txt", "point starts on the first file")
t.ok(not t.buffer("demo"):find("@@", 1, true), "the hunks of folded files are not written")

local arrow = { row = cell("Unstaged changes").row, col = 0 }
t.eq(t.pointer { kind = "move", row = arrow.row, col = 0 }, "hand", "the fold arrow is clickable")
t.eq(t.pointer { kind = "move", row = arrow.row, col = 2 }, "text", "the first letter is ordinary text")
t.click { row = arrow.row, col = 2 }
t.eq(line(), "Unstaged changes (2)", "the first letter selects the heading")
t.ok(not shows("⊙ a.txt"), "the first letter is outside the arrow")
t.click(arrow)
t.ok(t.git.wait(20000))
t.ok(shows("⊙ a.txt"), "one click on ▶ opens the list")
t.click { row = arrow.row, col = 0, clicks = 2 }
t.ok(shows("⊙ a.txt"), "the second press of a double-click does not undo the fold")
t.click(arrow)
t.ok(t.git.wait(20000))
t.ok(shows("▶ Unstaged changes") and not shows("⊙ a.txt"), "one click on ▼ folds it")

t.keys "M-4"
t.ok(t.git.wait(20000))
t.expect_text("demo", EXPANDED)
t.keys "M-1"
t.ok(t.git.wait(20000))
t.ok(shows("Head  main Add helper") and not shows("Merge"), "the headers fold too")
t.ok(shows("▶ Unstaged changes  2") and not shows("⊙ a.txt"))
t.keys "M-2"
t.ok(t.git.wait(20000))
t.ok(shows("⊙ a.txt") and shows("Merge origin/main"), "the lists open")
t.ok(not shows("── line 26 ─"), "their files stay folded")

go "Unstaged changes (2)"
t.keys ","
t.eq(line(), "modified   a.txt")
t.keys ". ."
t.eq(line(), "tmpdir/")
go "modified   b.py"
t.keys "TAB"
t.ok(t.git.wait(20000))
t.ok(shows("── def f(): ─") and not shows("@@"), "TAB opens a folded file")
t.keys "TAB"
t.ok(t.git.wait(20000))
t.ok(not shows("── def f(): ─"), "TAB folds it again")
t.keys "TAB"
t.ok(t.git.wait(20000))

t.lua [[ ned.tab.new { buffer = ned.buffer.get("a.txt") } ]]
t.lua [[ ned.window.current():split("right") ]]
t.keys "C-x g"
t.ok(t.git.wait(20000))
t.eq(current(), "demo")
t.lua [[ ned.tab.select(1) ]]
t.keys "q"
t.ok(t.git.wait(20000))
t.eq(current(), "a.txt", "q restores the window configuration")
t.eq(t.lua [[ return #ned.window.list() ]], 1, "the first tab had one window")
t.lua [[ ned.tab.select(2) ]]
t.keys "q"
t.ok(t.git.wait(20000))
t.eq(current(), "a.txt")
t.eq(t.lua [[ return #ned.window.list() ]], 2, "the second tab keeps its split")
t.lua [[ ned.tab.close(2) ]]

t.lua [[ ned.opt.git.refresh_hidden_status = false ]]
local file = assert(io.open(dir .. "/b.py", "ab"))
file:write("# appended\n")
file:close()
t.ok(t.git.wait(20000))
t.ok(not t.buffer("demo"):find("+# appended", 1, true), "the hidden status waits for its tab")
t.keys "C-x g"
t.ok(t.git.wait(20000))
t.ok(shows("── def f(): ─") and t.buffer("demo"):find("\n@@ -3,4 +3,5 @@ def f():\n", 1, true),
  "the folding is kept: b.py is still open, its hunk longer")
t.ok(t.buffer("demo"):find("+# appended", 1, true), "the change made while buried shows")

t.lua [[ ned.opt.git.side_by_side = "never" ]]
t.keys "SPC m e"
t.ok(t.git.wait(20000))
t.eq(current(), "staging: demo")
t.eq(t.lua "return ned.buffer.current().mode", "git-staging")
local staging = t.buffer("staging: demo")
t.ok(staging:find("Unstaged changes (2)", 1, true) and staging:find("Staged changes (1)", 1, true))
t.ok(not staging:find("Untracked files", 1, true) and not staging:find("Stashes", 1, true))

t.keys "C-x 1 M-2"
t.ok(t.git.wait(20000))
go "Staged changes (1)"
local name = cell("a.txt")
t.click { row = name.row, col = 65 }
t.click { row = name.row, col = 65, clicks = 2 }
t.ok(t.git.wait(20000))
t.ok(not t.buffer(current()):find("@@", 1, true), "empty space after a file cannot toggle it")
t.click(name)
t.eq(current(), "staging: demo", "a single click stays in staging")
t.eq(line(), "modified   a.txt", "the click places point on the file")
t.ok(not t.buffer(current()):find("@@", 1, true), "the file stays folded")
name.clicks = 2
t.click(name)
t.ok(t.git.wait(20000))
t.ok(shows("── line 26 ─"), "a double click loads the file's hunks")
local fringe = { row = cell("a.txt").row, col = -1 }
t.click(fringe)
t.ok(t.git.wait(20000))
t.ok(not shows("── line 26 ─"), "the left fringe folds the file")
t.click(fringe)
t.ok(t.git.wait(20000))

local function double_click_hunk()
  local row = cell("@@ -1,6 +1,6 @@").row
  t.click { row = row, col = 4 }
  t.click { row = row, col = 4, clicks = 2 }
end
double_click_hunk()
t.ok(not shows("line 3 changed") and shows("── line 26 ─"), "only the clicked hunk folds")
double_click_hunk()
t.ok(shows("line 3 changed"), "the hunk opens again")

local body = cell("line 3 changed")
t.pointer { kind = "press", row = body.row, col = body.col }
t.pointer { kind = "move", row = body.row, col = body.col + 4 }
t.pointer { kind = "release", row = body.row, col = body.col + 4 }
t.ok(t.lua [[
  local s = ned.view.current():selections()[1]
  return s.mark ~= nil and s.mark ~= s.head
]], "dragging across the diff selects text")

local visit = cell("line 5")
visit.button = "middle"
t.click(visit)
t.ok(t.git.wait(20000))
t.eq(current(), "a.txt", "middle click visits the worktree file")
t.eq(line(), "line 5", "at the clicked context line")
t.keys "C-x o"
t.eq(current(), "staging: demo", "the visit used the other window")

t.keys "$"
t.ok(t.git.wait(20000))
t.eq(current(), "process: demo")
t.eq(t.lua "return ned.buffer.current().mode", "git-command-log")
