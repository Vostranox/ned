-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

-- Inline hunks show removed lines in place and follow navigation, edits and staging.

local t = ned.test
t.area_keys()
local dir = t.git.fixture("demo")

local function git(...)
  local out = t.git.git(dir, ...)
  t.eq(out.code, 0, out.stderr)
  return out.stdout
end

local function go(n)
  t.lua(("local b = ned.buffer.current(); ned.view.current():set_selections({ b:pos({ line = %d }) })"):format(n))
end

local function line()
  return t.lua [[
    local b, v = ned.buffer.current(), ned.view.current()
    return b:line_col(v:selections()[1].head).line
  ]]
end

local function bars()
  return t.lua [[
    local b = ned.buffer.current()
    local out = {}
    for _, d in ipairs(ned.decor.namespace("git-gutter"):get(b)) do
      if d.data then out[#out + 1] = tostring(b:line_col(d.from).line) end
    end
    return table.concat(out, " ")
  ]]
end

local function inline()
  return t.lua [[
    local b = ned.buffer.current()
    local out = {}
    for _, d in ipairs(ned.decor.namespace("git-gutter-inline"):get(b, { view = ned.view.current() })) do
      local at = b:line_col(d.from)
      local what = d.kind == "virtual_lines" and ("=" .. d.text) or (":" .. d.face)
      if d.kind == "underlay" then what = ":" .. at.col .. ":" .. d.face end
      out[#out + 1] = d.kind .. "@" .. at.line .. what
    end
    table.sort(out)
    return table.concat(out, " ")
  ]]
end

local wait_until = dofile(t.root() .. "/tests/scenarios/gutter/support/line_ends.lua").wait_until

local function expect_inline(expected, what)
  wait_until(function() return inline() == expected end)
  t.eq(inline(), expected, what)
end

local function says(message)
  wait_until(function() return t.echo() == message end)
  t.expect_echo(message)
end

local line3 = "line_face@3:git-diff-added-line underlay@3:6:git-diff-refine-added virtual_lines@3=line·3"
local line30 = "line_face@30:git-diff-added-line underlay@30:7:git-diff-refine-added virtual_lines@30=line·30"
local every = "line_face@30:git-diff-added-line line_face@3:git-diff-added-line "
  .. "underlay@30:7:git-diff-refine-added underlay@3:6:git-diff-refine-added virtual_lines@30=line·30 virtual_lines@3=line·3"

t.open(dir .. "/a.txt")
wait_until(function() return bars() == "3 30" end)
t.eq(bars(), "3 30", "a.txt's two hunks")

go(3)
t.keys "C-x v *"
expect_inline(line3, "line 3's hunk shows inline")
t.settle()
t.expect_screen "inline"
local screen = t.screen()
t.ok(not screen:find("Diff with HEAD", 1, true) and not screen:find("(q)Quit", 1, true), "no header, no key help")
t.ok(not screen:find("-line·3", 1, true), "no - column")

t.keys "n"
expect_inline(line30, "n shows the next hunk instead")
t.eq(line(), 30, "point is on it")
t.keys "p"
expect_inline(line3, "p shows the previous one")
t.eq(line(), 3)

local function rows()
  local out, row = {}, 0
  for text in (t.screen() .. "\n"):gmatch("(.-)\n") do
    row = row + 1
    if text:find("line·", 1, true) then out[#out + 1] = row .. ":" .. text end
  end
  return table.concat(out, "\n")
end
t.expect_echo(nil)
local shown = rows()

t.keys "C-e"
t.settle()
t.eq(inline(), line3, "point moved inside the hunk")
t.eq(rows(), shown, "the hunk and the lines keep their rows")
t.keys "C-n"
t.settle()
t.eq(inline(), "", "point left the hunk")

go(3)
t.keys "C-x v *"
expect_inline(line3, "shown")
t.keys "*"
expect_inline("", "* hides it")
t.keys "C-x v *"
expect_inline(line3, "shown again")
t.keys "C-x v *"
expect_inline("", "C-x v * hides it")
t.keys "C-x v *"
expect_inline(line3, "shown")
t.keys "C-g"
t.settle()
t.eq(inline(), "", "C-g hides it")

t.keys "C-x v *"
expect_inline(line3, "shown")
t.keys "a"
expect_inline(every, "every hunk shows")
go(10)
t.settle()
t.eq(inline(), every, "they stay while point moves")
local before = git("diff", "--", "a.txt")
for _, key in ipairs { "c", "r", "R" } do
  t.keys(key)
  says "No hunk shown at point"
  t.eq(line(), 10, "point stays between hunks")
end
t.eq(git("diff", "--", "a.txt"), before, "no nearby hunk was reverted")
t.lua [[ ned.spawn(function() ned.command.run("git.hunk_show_all") end) ]]
expect_inline("", "git.hunk_show_all again hides them")
t.keys "M-x git.hunk_show_all RET"
expect_inline(every, "M-x offers it without a hunk shown")
t.keys "M-x git.hunk_show_all RET"
expect_inline("", "and hides them")

local doc = t.lua [[ return ned.command.describe("git.peek_revert").doc ]]
t.ok(doc:find("confirmation for unstaged changes", 1, true), doc)
t.ok(doc:find("asks before saving a modified buffer", 1, true), doc)
t.ok(doc:find("discarding staged changes", 1, true), doc)
go(30)
t.keys "C-x v *"
expect_inline(line30, "shown")
t.keys "r"
says "Hunk reverted"
t.eq(t.lua "return ned.buffer.current():line(30)", "line 30", "line 30 is HEAD's again")
expect_inline("", "the revert hid it")
wait_until(function() return bars() == "3" end)
t.eq(bars(), "3", "line 30's bar is gone")

go(3)
t.keys "C-x v *"
expect_inline(line3, "shown")
t.lua [[ ned.buffer.current():insert({ line = 3, col = 1 }, "x") ]]
t.settle()
t.eq(inline(), "", "an edit hides it")
t.lua "ned.buffer.current():undo()"

t.open(dir .. "/b.py")
wait_until(function() return bars() == "2 6" end)
go(6)
t.keys "C-x v *"
expect_inline("line_face@6:git-diff-added-line underlay@6:11:git-diff-refine-added virtual_lines@6=····return·2",
  "b.py's unstaged hunk shows")
t.keys "S"
says "Hunk staged"
t.ok(t.git.wait(20000), "the stage settles")
t.ok(git("diff", "--cached", "--", "b.py"):find("+    return 20", 1, true), "the hunk is staged")
t.eq(inline(), "line_face@6:git-diff-added-line underlay@6:11:git-diff-refine-added virtual_lines@6=····return·2",
  "it stays shown")
t.keys "R"
wait_until(function() return t.screen():find("y or n", 1, true) end)
t.keys "n"
t.ok(t.git.wait(20000))
t.eq(t.lua "return ned.keymap.lookup('q').cmd", "git.peek_quit")
t.keys "S"
says "The hunk at point is staged already"
t.eq(t.lua "return ned.keymap.lookup('u').cmd", "git.peek_unstage")

t.resize(40, 24)
t.keys "C-x v *"
expect_inline("", "C-x v * hides it")
t.keys "C-x v *"
expect_inline("line_face@6:git-diff-added-line underlay@6:11:git-diff-refine-added virtual_lines@6=····return·2",
  "and shows it again")
t.expect_echo(nil)
