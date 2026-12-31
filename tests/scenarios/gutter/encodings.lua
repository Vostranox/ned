-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc

-- The gutter compares checkout text, accounting for filters, byte-order marks and line endings.

local t = ned.test
t.scheme "ned-adv360"
local dir = t.git.fixture("hunks")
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
      if d.data then out[#out + 1] = tostring(b:line_col(d.from).line) end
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

local function wait_until(done)
  for _ = 1, 200 do
    if done() then return end
    t.git.wait(25)
  end
end

local function answer(question)
  wait_until(function() return t.screen():find(question, 1, true) end)
  t.ok(t.screen():find(question, 1, true), "asks " .. question .. "; echo: " .. tostring(t.echo()))
  t.keys "y"
end

local function says(message)
  wait_until(function() return (t.echo() or ""):find(message, 1, true) == 1 end)
  t.eq((t.echo() or ""):sub(1, #message), message, "the echo area")
end

local function go(n)
  t.lua(("local b = ned.buffer.current(); ned.view.current():set_selections({ b:pos({ line = %d }) })"):format(n))
end

local function revert_an_insertion(name, committed)
  t.lua [[ ned.buffer.current():insert({ line = 2 }, "new\n") ]]
  expect_bars("2", name .. ": the new line is a hunk")
  go(2)
  t.keys "C-x v n"
  answer("Buffer " .. name .. " modified; save it?")
  answer("Revert current hunk in " .. name .. "?")
  says "Hunk reverted"
  t.eq(read(name), committed, name .. " is written as it was committed")
  expect_bars("", name .. ": reverted, no bars")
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

local bom = "\239\187\191one\ntwo\nthree\n"
local utf16 = "\255\254a\0\n\0b\0\n\0c\0\n\0"
local crlf = "one\r\ntwo\r\nthree\r\nfour\r\n"
git("config", "filter.cut.smudge", tool("head") .. " -c 4")
git("config", "filter.cut.clean", tool("cat"))
git("config", "filter.gone.smudge", "ned-no-such-filter")
write(".gitattributes", "*.crlf text eol=crlf\n*.cut filter=cut\n")
write("bom.txt", bom)
write("u16.txt", utf16)
write("x.crlf", crlf)
write("x.cut", "long contents\n")
git("add", ".gitattributes", "bom.txt", "u16.txt", "x.crlf", "x.cut")
git("commit", "-q", "-m", "Encodings", "--", ".gitattributes", "bom.txt", "u16.txt", "x.crlf", "x.cut")
os.remove(dir .. "/x.cut")
git("checkout", "--", "x.cut")
t.eq(read("x.cut"), "long", "the filter shortens the file")

t.open(dir .. "/bom.txt")
for _ = 1, 20 do t.git.wait(50) end
expect_bars("", "an unchanged file with a BOM has no bars")
revert_an_insertion("bom.txt", bom)

t.open(dir .. "/u16.txt")
for _ = 1, 20 do t.git.wait(50) end
expect_bars("", "an unchanged UTF-16 file has no bars")
revert_an_insertion("u16.txt", utf16)

t.open(dir .. "/x.cut")
for _ = 1, 20 do t.git.wait(50) end
expect_bars("", "a filtered file as checked out has no bars")
t.open(dir .. "/a.txt")
expect_bars("3 30", "the next file read gets its own base")

t.open(dir .. "/x.crlf")
for _ = 1, 20 do t.git.wait(50) end
expect_bars("", "an unchanged eol=crlf file has no bars")
revert_an_insertion("x.crlf", crlf)
t.lua [[ ned.buffer.current():insert({ line = 3 }, "new\n") ]]
t.keys "C-x C-s"
expect_bars("3", "the saved line is a hunk")
t.eq(read("x.crlf"), "one\r\ntwo\r\nnew\r\nthree\r\nfour\r\n", "saved with the file's line ends")
go(3)
t.keys "C-x v S"
says "Hunk staged"
t.ok(t.git.wait(20000), "the stage settles")
t.eq(git("show", ":x.crlf"), "one\ntwo\nnew\nthree\nfour\n", "the index holds LF line ends")
t.eq(git("diff", "--", "x.crlf"), "", "nothing of x.crlf is left unstaged")

write(".gitattributes", "*.crlf text eol=crlf\n*.cut filter=cut\n*.gone filter=gone\n")
write("x.gone", "one\ntwo\n")
git("add", ".gitattributes", "x.gone")
git("commit", "-q", "-m", "A filter that cannot run", "--", ".gitattributes", "x.gone")
t.open(dir .. "/x.gone")
for _ = 1, 20 do t.git.wait(50) end
t.settle()
expect_bars("", "no base, no bars")
local function failures()
  local _, n = (t.buffer("Messages") or ""):gsub("The git gutter cannot read [^\n]*x%.gone", "")
  return n
end
local failed = failures()
t.ok(failed >= 1, "the failure is in Messages:\n" .. (t.buffer("Messages") or ""))
for _ = 1, 20 do t.git.wait(50) end
t.settle()
t.eq(failures(), failed, "and the read did not start again by itself")
