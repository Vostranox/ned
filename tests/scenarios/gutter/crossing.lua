-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

-- Gutter actions isolate a visible hunk or refuse if the index change cannot be split.

local t = ned.test
t.scheme "ned-adv360"
local letters = "a\nb\nc\nd\ne\n"
local path = t.file("crossing/f.txt", letters)
local dir = path:match("^(.*)/f%.txt$")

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
      out[#out + 1] = (d.data and "^" or "") .. b:line_col(d.from).line
    end
    return table.concat(out, " ")
  ]]
end

local function wait_until(done)
  for _ = 1, 200 do
    if done() then return end
    t.git.wait(25)
  end
end

local function expect_bars(expected, what)
  wait_until(function() return bars() == expected end)
  t.eq(bars(), expected, what)
end

local function go(n)
  t.lua(("local b = ned.buffer.current(); ned.view.current():set_selections({ b:pos({ line = %d }) })"):format(n))
end

local function says(message)
  wait_until(function() return (t.echo() or ""):find(message, 1, true) == 1 end)
  t.eq((t.echo() or ""):sub(1, #message), message, "the echo area")
  t.ok(t.git.wait(20000), "git settles")
end

local names = { "f.txt", "revert.txt", "unstage.txt", "split.txt" }
for _, name in ipairs(names) do
  write(name, letters)
end
git("init", "-q", "-b", "main")
git("add", ".")
git("commit", "-q", "-m", "Letters")

local staged, changed = "a\nb\nC\nd\ne\n", "a\nB\nc\nD\ne\n"
for _, name in ipairs({ "f.txt", "revert.txt" }) do
  write(name, staged)
  git("add", name)
  write(name, changed)
end

t.open(path)
expect_bars("^2 ^4", "two hunks against HEAD")
go(2)
t.keys "C-x v S"
says "Hunk staged"
t.eq(git("show", ":f.txt"), "a\nB\nC\nd\ne\n", "line 2 alone is staged")
t.eq(read("f.txt"), changed, "the file stays")

t.open(dir .. "/revert.txt")
expect_bars("^2 ^4", "two hunks again")
go(2)
t.keys "C-x v n"
wait_until(function() return t.screen():find("Revert current hunk in revert.txt?", 1, true) end)
t.keys "y"
says "Hunk reverted"
t.eq(read("revert.txt"), "a\nb\nc\nD\ne\n", "line 2 alone is reverted")
t.eq(git("show", ":revert.txt"), staged, "the index stays")

write("unstage.txt", "a\nB\nC\nD\ne\n")
git("add", "unstage.txt")
write("unstage.txt", changed)
t.open(dir .. "/unstage.txt")
expect_bars("^2 ^4", "the staged hunk shows as two")
go(2)
t.keys "C-x v u"
says "Hunk unstaged"
t.eq(git("show", ":unstage.txt"), "a\nb\nC\nD\ne\n", "line 2 alone is unstaged")

-- The index collapsed three lines into one, so line 2 has no unambiguous counterpart.
write("split.txt", "a\nX\ne\n")
git("add", "split.txt")
write("split.txt", changed)
t.open(dir .. "/split.txt")
expect_bars("^2 ^4", "two hunks against HEAD")
for _, keys in ipairs({ "C-x v S", "C-x v u", "C-x v n" }) do
  go(2)
  t.keys "C-g"
  t.keys(keys)
  says "The index also differs around this hunk; use git.status for the whole change"
  t.eq(git("show", ":split.txt"), "a\nX\ne\n", keys .. " leaves the index alone")
  t.eq(read("split.txt"), changed, keys .. " leaves the file alone")
end
