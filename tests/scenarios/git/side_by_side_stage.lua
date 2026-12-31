-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Selecting either half of a side-by-side change stages the whole row.
-- ext: git, pointer

local t = ned.test
t.scheme "ned-adv360"
local dir = t.git.fixture("demo")
local function write(path, text)
  local f = assert(io.open(path, "wb"))
  f:write(text)
  f:close()
end
write(dir .. "/m.txt", "a\nb\nc\nd\n")
t.git.git(dir, "add", "m.txt")
t.git.git(dir, "commit", "-q", "-m", "Add m.txt")
write(dir .. "/m.txt", "a\nB\nC\nd\n")
t.resize(200, 40)
-- Force a horizontal divider so the status buffer keeps all 200 columns.
t.lua [[ ned.opt.window.split_direction = "below" ]]

t.open(dir .. "/a.txt")
t.git.wait(20000)
t.keys "M-x git.status_dwim RET"
t.git.wait(20000)
t.keys "C-x 1"

local function status()
  return "\n" .. t.buffer("demo")
end
local function find(text, after, offset)
  local s = status()
  local from = after and s:find(after, 1, true) or 1
  local found = s:find(text, from, true)
  t.ok(found, "no " .. text .. " in:\n" .. s)
  return found - 2 + (offset or 0)
end
local function at(text, after, offset)
  t.lua(("ned.view.current():set_selections({%d})"):format(find(text, after, offset)))
end
local function staged(path)
  return t.git.git(dir, "diff", "--cached", "--", path).stdout
end
local function settled()
  t.settle()
  t.git.wait(20000)
  t.settle()
end

at("Unstaged changes")
t.keys "TAB"
settled()
at("modified   m.txt")
t.keys "TAB"
settled()
t.ok(status():find("b\31B\nc\31C\n", 1, true), "m.txt's hunk as rows:\n" .. status())
at("b\31B")
for keys, cmd in pairs { s = "git.stage", u = "git.unstage", k = "git.discard" } do
  t.eq(t.lua(("return ned.keymap.lookup(%q).cmd"):format(keys)), cmd, keys .. " is magit's")
end
t.ok(t.lua [[return ned.keymap.lookup("b").cmd == "git.branch"]], "`b` is magit's branch menu")
t.eq(t.lua [[return ned.keymap.lookup("a").cmd]], "move.down", "a moves down on a hunk")
t.eq(t.lua [[return ned.keymap.lookup("e").cmd]], "move.up", "e moves up on a hunk")
local function current_line()
  return t.lua [[return ned.buffer.current():line_col(ned.view.current():selections()[1].head).line]]
end
local first_row = current_line()
t.keys "a"
t.settle()
t.eq(current_line(), first_row + 1, "a reaches the second changed row")
t.keys "e"
t.settle()
t.eq(current_line(), first_row, "e returns to the first changed row")
t.eq(t.lua [[return ned.keymap.lookup(",").cmd]], "git.section_next", "`,` is the scheme's")
t.eq(t.lua [[return ned.keymap.lookup(".").cmd]], "git.section_previous", "`.` is the scheme's")

at("b\31B")
t.keys "C-SPC"
t.keys "<right>"
t.keys "s"
settled()
local cached = staged("m.txt")
t.ok(cached:find("\n%-b\n%+B\n c\n"), "the row's change is staged, B where b was:\n" .. cached)

at("Staged changes")
t.keys "TAB"
settled()
at("modified   m.txt", "Staged changes")
t.keys "TAB"
settled()
t.ok(status():find("b\31B\nc\31c\n", 1, true), "the staged hunk as rows:\n" .. status())
at("@@ ", "Staged changes")
t.keys "u"
settled()
t.eq(staged("m.txt"), "", "`u` unstages the hunk")

at("@@ ", "modified   m.txt")
t.keys "s"
settled()
t.ok(staged("m.txt"):find("\n%+C\n"), "`s` stages the whole hunk:\n" .. staged("m.txt"))

local function select_first_row(after)
  t.lua(([[ned.view.current():set_selections({ { mark = %d, head = %d } }, { region = "active" })]])
    :format(find("b\31B", after, 2), find("c\31C", after, 2)))
end
at("Staged changes")
select_first_row("Staged changes")
t.keys "u"
settled()
t.ok(staged("m.txt"):find("\n b\n%-c\n%+C\n"), "only B's row is unstaged:\n" .. staged("m.txt"))
t.git.git(dir, "reset", "-q", "--", "m.txt")
settled()
select_first_row("modified   m.txt")
t.keys "s"
settled()
t.ok(staged("m.txt"):find("\n%-b\n%+B\n c\n"), "only B's row is staged:\n" .. staged("m.txt"))
t.git.git(dir, "reset", "-q", "--", "m.txt")
settled()
select_first_row("modified   m.txt")
t.keys "k"
settled()
t.keys "y"
settled()
local f = assert(io.open(dir .. "/m.txt", "rb"))
t.eq(f:read("a"), "a\nb\nC\nd\n", "only B's row is discarded")
f:close()

at("modified   a.txt")
t.keys "TAB"
settled()
at("line 3\31line 3 changed", nil, #"line 3\31" + 2)
t.keys "RET"
settled()
t.eq(t.lua "return ned.buffer.current().name", "a.txt", "the new side visits the file")
t.eq(t.lua "return ned.buffer.current():line_col(ned.view.current():selections()[1].head).line", 3,
  "at the changed line")
t.keys "C-x o"
t.eq(t.lua "return ned.buffer.current().name", "demo", "back in the status")
at("line 3\31line 3 changed", nil, 2)
t.keys "RET"
settled()
local name = t.lua "return ned.buffer.current().name"
t.ok(name:find("^a%.txt @ .+$"), "the old side visits the index's blob (HEAD's, nothing is staged): " .. name)
t.eq(t.lua "return ned.buffer.current():line_col(ned.view.current():selections()[1].head).line", 3,
  "at the old line")
