-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc

-- The gutter accounts for working-tree-encoding and rejects edits when the decoded text differs.

local t = ned.test
t.scheme "ned-adv360"
local h = dofile(t.root() .. "/tests/scenarios/gutter/support/line_ends.lua")

local log = t.file("runs/git.log", "")
t.lua(("ned.opt.git.program = %q"):format(t.proc.script(t.file("runs/git", ([[
echo "$*" >> '%s'
]]):format(log)), "before_git")))
local function runs()
  return select(2, h.read(log):gsub("\n", ""))
end

local function utf16(text)
  return "\255\254" .. text:gsub("[^%z]", "%0\0")
end

local edits = { [3] = "three", [30] = "thirty" }
for _, rule in ipairs({
  { name = "eol", attributes = "*.txt working-tree-encoding=UTF-16LE-BOM eol=crlf" },
  { name = "auto", attributes = "*.txt working-tree-encoding=UTF-16LE-BOM", autocrlf = true },
}) do
  local dir, path = h.repository("encoding/" .. rule.name, h.numbered("\n"))
  if rule.autocrlf then
    h.git(dir, "config", "core.autocrlf", "true")
  end
  h.write(dir .. "/.gitattributes", rule.attributes .. "\n")
  h.edit(path, utf16(h.numbered("\r\n")))
  t.open(path)
  h.wait_until(function() return h.read(log):find("cat-file", 1, true) end)
  for _ = 1, 10 do t.git.wait(50) end
  h.expect_bars(dir, "", rule.name .. ": an unchanged UTF-16 file has no bars")

  h.edit(path, utf16(h.numbered("\r\n", edits)))
  h.expect_bars(dir, "3 30", rule.name .. ": two edits")

  t.ok(t.git.wait(20000), "the readings are done")
  local before = runs()
  for n = 1, 20 do
    t.lua(("ned.buffer.current():insert({ line = 10 }, 'typed %d\\r\\n')"):format(n))
    t.advance(60)
    t.settle()
  end
  for _, name in ipairs({ "UTF-8", "UTF-16 LE with BOM" }) do
    t.lua(("ned.spawn(function() ned.command.run('file.set_encoding', { %q }) end)"):format(name))
    for _ = 1, 5 do t.git.wait(50) end
  end
  t.eq(h.bars():match("^3 10 11 12"), "3 10 11 12", "the edits are marked")
  t.eq(runs(), before, rule.name .. ": no git process after the reading\n" .. h.read(log))
  t.lua [[ for _ = 1, 20 do ned.buffer.current():undo() end ]]
  h.expect_bars(dir, "3 30", rule.name .. ": undone", true)

  h.stage(dir, 3, rule.name)
  h.same(h.git(dir, "cat-file", "-p", ":f.txt"), h.numbered("\n", { [3] = "three" }),
    rule.name .. ": the index holds UTF-8 with LFs")
  h.revert(30, path)
  t.eq(h.read(path), utf16(h.numbered("\r\n", { [3] = "three" })), rule.name .. ": the file keeps its encoding")
end

local function reopen(encoding)
  t.lua(("ned.spawn(function() ned.command.run('file.reopen_with_encoding', { %q }) end)"):format(encoding))
  t.settle()
end

-- git and ned read 0x5C, 0x7E and 0x81 0x7C of Shift JIS as different characters.
local minus = "\129\124"
local function sjis(changes)
  local lines = { [5] = "C:\\dir", [9] = "a~b", [12] = minus .. " 12" }
  for n, line in pairs(changes or {}) do lines[n] = line end
  return h.numbered("\n", lines)
end
local dir, path = h.repository("encoding/sjis", "")
h.write(dir .. "/.gitattributes", "*.txt working-tree-encoding=SHIFT-JIS\n")
h.write(path, sjis())
h.git(dir, "add", ".")
h.git(dir, "commit", "-q", "-m", "Shift JIS")
h.edit(path, sjis({ [20] = "twenty", [30] = "D:\\new~" .. minus }))
t.open(path)
reopen "shift_jis"
h.expect_bars(dir, "20 30", "Shift JIS: the lines git diff shows")
h.stage(dir, 30, "Shift JIS")
h.expect_bars(dir, "20 30s", "Shift JIS staged")
h.revert(20, path)
h.same(h.read(path), sjis({ [30] = "D:\\new~" .. minus }), "Shift JIS: line 20 is back, the other bytes stay")

local function refuses(line, why)
  t.ok(t.git.wait(20000), "the reading is done")
  t.eq(h.bars(), "", why .. ": no bars")
  local before = h.index(dir)
  h.go(line)
  t.keys "C-x v S"
  h.says(why)
  t.ok(t.git.wait(20000), "git is idle")
  t.eq(h.index(dir), before, why .. ": the index stays")
end

dir, path = h.repository("encoding/unmarked", h.numbered("\n"))
h.write(dir .. "/.gitattributes", "*.txt working-tree-encoding=UTF-16LE eol=crlf\n")
h.edit(path, utf16(h.numbered("\r\n", edits)):sub(3))
t.open(path)
local other = "Git may read the file in another encoding than the buffer"
refuses(3, other)
reopen "UTF-16 BE"
t.eq(t.lua "return ned.buffer.current():line(1)":sub(1, 3), "\230\176\128", "`l` read as U+6C00")
refuses(1, other)
reopen "UTF-16 LE"
h.expect_bars(dir, "3 30", "UTF-16 without a mark: two edits")
h.stage(dir, 30, "UTF-16 without a mark")
h.revert(3, path)
t.eq(h.read(path), utf16(h.numbered("\r\n", { [30] = "thirty" })):sub(3), "the file gets no mark")

dir, path = h.repository("encoding/raw", h.numbered("\n"))
h.edit(path, h.numbered("\n", { [3] = "caf\233" }))
t.open(path)
refuses(3, "The buffer shows the bytes of the file raw")
reopen "windows-1252"
h.expect_bars(dir, "3", "read as Windows 1252")
h.go(3)
t.keys "C-x v S"
h.says "Hunk staged"
t.ok(t.git.wait(20000), "the stage settles")
t.eq(h.index(dir), h.git(dir, "hash-object", "--no-filters", "f.txt"), "the index holds the byte of the file")
