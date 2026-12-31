-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc

-- Gutter actions distinguish fully and partly staged hunks when toggling or reverting to HEAD.

local t = ned.test
t.scheme "ned-adv360"
local path = t.file("unstage/f.txt", "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n")
local dir = path:match("^(.*)/f%.txt$")
-- The fixture's own configuration names programs, which run only in a trusted project.
t.lua(("ned.opt.project.trusted_dirs = { %q }"):format(dir))

local function git(...)
  local out = t.git.git(dir, ...)
  t.eq(out.code, 0, out.stderr)
  return out.stdout
end

local function write(name, bytes)
  local file = assert(io.open(dir .. "/" .. name, "wb"))
  file:write(bytes)
  file:close()
end

local function read(name)
  local file = assert(io.open(dir .. "/" .. name, "rb"))
  local bytes = file:read("a")
  file:close()
  return bytes
end

local function bars()
  return t.lua [[
    local b = ned.buffer.current()
    local out = {}
    for _, d in ipairs(ned.decor.namespace("git-gutter"):get(b)) do
      local staged = (d.face or ""):find("^git%-gutter%-staged%-") and "s" or ""
      out[#out + 1] = b:line_col(d.from).line .. staged
    end
    return table.concat(out, " ")
  ]]
end

local function expect_bars(expected, what)
  for _ = 1, 100 do
    if bars() == expected then break end
    t.git.wait(50)
  end
  t.eq(bars(), expected, what)
end

local function face(line)
  return t.lua(([[
    local b = ned.buffer.current()
    for _, d in ipairs(ned.decor.namespace("git-gutter"):get(b)) do
      if b:line_col(d.from).line == %d then return d.face end
    end
  ]]):format(line))
end

local function wait_until(done)
  for _ = 1, 400 do
    if done() then return end
    t.git.wait(25)
    -- t.git.wait excludes Git jobs started by commands.
    t.proc.run("sleep", "0.02")
  end
end

local function go(n)
  t.lua(("local b = ned.buffer.current(); ned.view.current():set_selections({ b:pos({ line = %d }) })"):format(n))
end

local function says(message)
  wait_until(function() return (t.echo() or ""):find(message, 1, true) == 1 end)
  t.eq((t.echo() or ""):sub(1, #message), message, "the echo area")
end

local function asks(question)
  local prompt = question .. " (y or n)"
  wait_until(function() return t.screen():find(prompt, 1, true) end)
  t.ok(t.screen():find(prompt, 1, true), "the echo area asks " .. question .. ": " .. (t.echo() or ""))
end

local function line(n)
  return t.lua(("return ned.buffer.current():line(%d)"):format(n))
end

-- In-process filters lack the usr/bin path Git for Windows gives its children.
local function tool(name)
  if t.lua "return ned.os" ~= "windows" then
    return name
  end
  local found = t.proc.run("sh", "-c", "cygpath -m \"$(command -v " .. name .. ")\"")
  t.eq(found.code, 0, found.stderr)
  return "'" .. found.stdout:gsub("\n$", "") .. "'"
end

local numbers = "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n"
local staged = "1\nTWO\n3\n4\n5\nSIX\n7\n8\n9\n10\n11\n12\n"
local changed = "1\nTWO\n3\n4\n5\nSIX\nSEVEN\n8\n9\n10\nELEVEN\n12\n"
write("g.txt", numbers)
git("init", "-q", "-b", "main")
local sed = tool("sed") .. (t.lua "return ned.os" == "windows" and " -b" or "")
git("config", "filter.up.clean", sed .. " s/LOCAL/STORED/")
git("config", "filter.up.smudge", sed .. " s/STORED/LOCAL/")
git("add", "f.txt", "g.txt")
git("commit", "-q", "-m", "Numbers")
for _, name in ipairs({ "f.txt", "g.txt" }) do
  write(name, staged)
  git("add", name)
  write(name, changed)
end

t.open(path)
expect_bars("2s 6s 7 11", "a staged hunk, one staged in part, an unstaged one")
t.eq(face(2), "git-gutter-staged-changed", "a staged change's face")
t.eq(face(11), "git-gutter-changed", "an unstaged change keeps diff-hl's face")

go(2)
t.keys "C-x v u"
says "Hunk unstaged"
t.ok(t.git.wait(20000), "the unstage settles")
t.eq(git("show", ":f.txt"), "1\n2\n3\n4\n5\nSIX\n7\n8\n9\n10\n11\n12\n", "line 2 is HEAD's in the index")
expect_bars("2 6s 7 11", "line 2 is unstaged")
go(7)
t.keys "C-x v u"
says "Hunk unstaged"
t.ok(t.git.wait(20000), "the unstage settles")
t.eq(git("show", ":f.txt"), numbers, "the index is HEAD's again")
t.eq(read("f.txt"), changed, "the work tree keeps every change")
expect_bars("2 6 7 11", "nothing staged")
t.keys "C-x v u"
says "Nothing staged here"

go(11)
t.keys "C-x v t"
says "Hunk staged"
t.ok(t.git.wait(20000), "the stage settles")
t.ok(git("diff", "--cached", "--", "f.txt"):find("+ELEVEN", 1, true), "line 11 is staged")
expect_bars("2 6 7 11s", "line 11 is staged")
t.keys "t"
says "Hunk unstaged"
t.ok(t.git.wait(20000), "the unstage settles")
t.eq(git("diff", "--cached", "--", "f.txt"), "", "nothing is staged")
expect_bars("2 6 7 11", "line 11 is unstaged")

t.open(dir .. "/g.txt")
expect_bars("2s 6s 7 11", "g.txt as f.txt was")
go(7)
t.keys "C-x v R"
asks("Discard staged and unstaged hunk in g.txt?")
t.keys "y"
says "Hunk reverted"
t.ok(t.git.wait(20000), "the revert settles")
t.eq(git("show", ":g.txt"), "1\nTWO\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n", "line 6 is HEAD's in the index")
t.eq(read("g.txt"), "1\nTWO\n3\n4\n5\n6\n7\n8\n9\n10\nELEVEN\n12\n", "lines 6 and 7 are HEAD's in the file")
expect_bars("2s 11", "the hunk is gone")

go(2)
t.keys "C-x v n"
asks("Discard staged hunk in g.txt?")
t.keys "y"
says "Hunk reverted"
t.ok(t.git.wait(20000), "the revert settles")
t.eq(git("show", ":g.txt"), numbers, "the index is HEAD's")
t.eq(read("g.txt"), "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\nELEVEN\n12\n", "the file holds HEAD's line 2")
t.lua "assert(not ned.buffer.current().modified, 'the revert saved the buffer')"
expect_bars("11", "only the unstaged hunk is left")
t.lua "ned.buffer.current():undo()"
t.eq(line(2), "TWO", "undo brings the reverted line back")

write(".gitattributes", "*.crlf text eol=crlf filter=up\n")
write("x.crlf", "one\r\nLOCAL two\r\nthree\r\nfour\r\nfive\r\nsix\r\nseven\r\n")
git("add", ".gitattributes", "x.crlf")
git("commit", "-q", "-m", "CRLF", "--", ".gitattributes", "x.crlf")
t.eq(git("show", "HEAD:x.crlf"), "one\nSTORED two\nthree\nfour\nfive\nsix\nseven\n", "stored with LF, filtered")
write("x.crlf", "ONE\r\nLOCAL TWO\r\nthree\r\nfour\r\nfive\r\nSIX\r\nseven\r\n")
git("add", "x.crlf")
t.open(dir .. "/x.crlf")
expect_bars("1s 2s 6s", "both hunks are staged")
go(1)
t.keys "C-x v u"
says "Hunk unstaged"
t.ok(t.git.wait(20000), "the unstage settles")
t.eq(git("show", ":x.crlf"), "one\nSTORED two\nthree\nfour\nfive\nSIX\nseven\n", "HEAD's stored lines are back")
expect_bars("1 2 6s", "the first hunk is unstaged")
t.keys "C-x v S"
says "Hunk staged"
t.ok(t.git.wait(20000), "the stage settles")
go(6)
t.keys "C-x v u"
says "Hunk unstaged"
t.ok(t.git.wait(20000), "the unstage settles")
t.eq(git("show", ":x.crlf"), "ONE\nSTORED TWO\nthree\nfour\nfive\nsix\nseven\n", "the stored form of the first hunk")
t.eq(read("x.crlf"), "ONE\r\nLOCAL TWO\r\nthree\r\nfour\r\nfive\r\nSIX\r\nseven\r\n", "the work tree is untouched")
expect_bars("1s 2s 6", "the second hunk is unstaged")

t.open(path)
expect_bars("2 6 7 11", "f.txt at the new HEAD")
t.open(dir .. "/x.crlf")
git("add", "f.txt", "x.crlf")
expect_bars("1s 2s 6s", "x.crlf is staged whole")
local quiet = os.time() + 2
while os.time() < quiet do
  t.git.wait(50)
end
t.open(path)
expect_bars("2s 6s 7s 11s", "f.txt's changes, staged while it was hidden")

write("new.txt", "a\nb\n")
git("add", "new.txt")
t.open(dir .. "/new.txt")
expect_bars("1s 2s", "the new file is staged")
go(1)
t.keys "C-x v u"
says "Hunk unstaged"
t.ok(t.git.wait(20000), "the unstage settles")
t.eq(git("status", "--porcelain", "--", "new.txt"), "?? new.txt\n", "the new file is untracked again")
t.eq(read("new.txt"), "a\nb\n", "the work tree keeps it")
expect_bars("", "an untracked file has no bars")
git("add", "new.txt")
expect_bars("1s 2s", "staged again by another program")
t.keys "C-x v n"
asks("Discard staged hunk in new.txt?")
t.keys "y"
says "Hunk reverted"
t.ok(t.git.wait(20000), "the revert settles")
t.eq(git("ls-files", "--stage", "--", "new.txt"), "", "the index has no entry for it")
t.eq(read("new.txt"), "", "the file holds HEAD's lines: none")
t.lua "ned.buffer.current():undo()"
t.eq(line(1), "a", "undo brings the file's lines back")
