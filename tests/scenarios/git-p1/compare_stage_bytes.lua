-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox
-- ext: git, pointer, proc

-- A staging comparison keeps unedited bytes and shows an unsafe index side read-only.
local t = ned.test
local g = dofile(t.root() .. "/tests/data/git/prompt-at-point.lua")
t.resize(160, 40)
t.lua(("ned.opt.project.trusted_dirs = { %q }"):format(g.dir))

local function write(file, bytes)
  local f = assert(io.open(g.dir .. "/" .. file, "wb"))
  assert(f:write(bytes))
  f:close()
end

local function lines(first, last)
  return first .. "\n" .. ("same\n"):rep(20) .. last .. "\n"
end

local function commit(file, bytes)
  write(file, bytes)
  g.git("add", file)
  g.git("commit", "-qm", "Add " .. file, "--", file)
end

local function compare(command, file)
  g.command(command)
  g.wait(function() return t.lua("return ned.buffer.current().name") == "Minibuf-1" end, "the file prompt")
  t.type(file)
  g.selected(file)
  t.keys "RET"
end

local function end_comparison(file)
  t.keys "Q"
  g.wait(function() return t.buffer(file .. " @ index") == nil end, "the end of the comparison")
end

-- Let Git compare bytes because the harness decodes its output.
local function index_holds(file, bytes)
  write("expected.bin", bytes)
  local want = g.git("hash-object", "--no-filters", "expected.bin")
  return g.git("rev-parse", ":" .. file) == want
end

local function insert_in_index(file, text)
  local name = file .. " @ index"
  t.lua(([[ local b = ned.buffer.get(%q); b:insert(b:len(), %q) ]]):format(name, text))
end

local function read_only(file, expected)
  compare("git.compare_stage", file)
  local name = file .. " @ index"
  g.wait(function() return t.buffer(name) == expected end, "the index side of " .. file)
  t.eq(t.lua(("return ned.buffer.get(%q).read_only"):format(name)), true, "the index stays read-only")
  end_comparison(file)
end

local function tool(name)
  if not t.windows then return name end
  local found = t.proc.run("sh", "-c", "cygpath -m \"$(command -v " .. name .. ")\"")
  t.eq(found.code, 0, found.stderr)
  return "'" .. found.stdout:gsub("\n$", "") .. "'"
end
g.git("config", "filter.cut.smudge", tool("head") .. " -c 4")
g.git("config", "filter.cut.clean", tool("cat"))
write(".git/info/attributes", "*.cut filter=cut\n")
commit("long.cut", "long contents\n")
write("long.cut", "long")
read_only("long.cut", "long")
t.ok(index_holds("long.cut", "long contents\n"), "the unread suffix stays in the index")

commit("short.cut", "long")
compare("git.compare_stage", "short.cut")
g.wait(function() return t.buffer("short.cut @ index") == "long" end, "the original text fits")
local function focus()
  local frame = t.lua "return ned.frame.current().id"
  t.ext("pointer", "focus", frame, false)
  t.ext("pointer", "focus", frame, true)
end
write("short.cut", "long contents\n")
g.git("add", "short.cut")
focus()
g.wait(function() return t.lua [[ return ned.buffer.get("short.cut @ index").read_only ]] end,
  "a shortening checkout makes the index read-only")
write("short.cut", "long")
g.git("add", "short.cut")
focus()
g.wait(function() return t.lua [[ return not ned.buffer.get("short.cut @ index").read_only ]] end,
  "the same visible text becomes safe to stage again")
end_comparison("short.cut")

commit("broken.txt", lines("caf\233", "old"))
write("broken.txt", lines("café", "new"))
read_only("broken.txt", lines("caf\\351", "old"))

commit("binary.bin", "abc\0def")
write("binary.bin", "text")
read_only("binary.bin", "abc\0def")

commit("raw.txt", lines("café", "old"))
write("raw.txt", lines("caf\233", "new"))
compare("git.compare_stage", "raw.txt")
g.wait(function() return tostring(t.echo()):find("cannot be staged without losing text", 1, true) end,
  "the work tree's raw view is refused")
t.eq(t.buffer("raw.txt @ index"), nil)

commit("west.txt", lines("caf\233", "old"))
write("west.txt", lines("caf\233", "new"))
t.open(g.dir .. "/west.txt")
g.command "file.set_encoding"
g.wait(function() return t.lua("return ned.buffer.current().name") == "Minibuf-1" end, "the encoding prompt")
t.type "windows-1252"
t.keys "RET"
g.wait(function() return (t.buffer("west.txt") or ""):find("café", 1, true) end, "the file in its encoding")
compare("git.compare_stage", "west.txt")
g.wait(function() return t.buffer("west.txt @ index") == lines("café", "old") end, "the index in the file's encoding")
for n, bytes in ipairs { "one \233\n", "two\n" } do
  local text = n == 1 and "one é\n" or "two\n"
  insert_in_index("west.txt", text)
  local want = lines("caf\233", "old") .. (n == 1 and bytes or "one \233\ntwo\n")
  g.wait(function() return index_holds("west.txt", want) end, "edit " .. n .. " of west.txt is staged alone")
  t.ok(t.git.wait(20000))
end
end_comparison("west.txt")
compare("git.compare_unstaged", "west.txt")
g.wait(function() return (t.buffer("west.txt @ index") or ""):find("^café\n") end,
  "the unstaged comparison reads the index in the file's encoding")
end_comparison("west.txt")

-- A queued edit uses the original checkout's breaks even after a literal CR was inserted.
commit("classic.txt", "one\rtwo\r")
write("classic.txt", "one\rTWO\r")
compare("git.compare_stage", "classic.txt")
g.wait(function() return t.buffer("classic.txt @ index") == "one\ntwo\n" end, "CR lines in the index")
t.git.lock(g.dir)
insert_in_index("classic.txt", "x\ry\n")
t.ok(t.git.busy(10000), "the first write waits for the index")
insert_in_index("classic.txt", "z\n")
t.git.unlock(g.dir)
g.wait(function() return index_holds("classic.txt", "one\rtwo\rx\ry\rz\r") end, "both edits keep CR breaks")
t.ok(t.git.wait(20000))
end_comparison("classic.txt")

local bom = "\239\187\191"
commit("mark.txt", bom .. lines("one", "old"))
write("mark.txt", bom .. lines("one", "new"))
compare("git.compare_stage", "mark.txt")
g.wait(function() return t.buffer("mark.txt @ index") == lines("one", "old") end, "the mark is not shown")
local want = bom .. lines("one", "old")
for _, text in ipairs { "two\n", "three\n" } do
  insert_in_index("mark.txt", text)
  want = want .. text
  g.wait(function() return index_holds("mark.txt", want) end, "the mark stays with " .. text)
  t.ok(t.git.wait(20000))
end
end_comparison("mark.txt")

compare("git.compare_stage", "mark.txt")
g.wait(function() return t.buffer("mark.txt @ index") ~= nil end, "the comparison again")
local function stage_elsewhere(bytes)
  local kept = lines("one", "new")
  write("mark.txt", bytes)
  g.git("add", "mark.txt")
  write("mark.txt", bom .. kept)
  focus()
end
t.keys "C-x o"
g.command "buffer.read_only_toggle"
stage_elsewhere(lines("one", "elsewhere"))
g.wait(function() return t.buffer("mark.txt @ index") == lines("one", "elsewhere") end, "the index read again")
t.ok(t.git.wait(20000))
t.eq(t.lua [[ return ned.buffer.get("mark.txt @ index").read_only ]], true, "manual read-only stays on")
g.command "buffer.read_only_toggle"
t.keys "C-x o"
insert_in_index("mark.txt", "four\n")
g.wait(function() return index_holds("mark.txt", lines("one", "elsewhere") .. "four\n") end, "no mark is added")
stage_elsewhere(lines("caf\233", "elsewhere"))
g.wait(function() return (t.buffer("mark.txt @ index") or ""):find("caf\\351", 1, true) end, "the raw bytes")
t.eq(t.lua [[ return ned.buffer.get("mark.txt @ index").read_only ]], true, "raw bytes take no edits")
t.ok(t.git.wait(20000))
local work = t.buffer("mark.txt")
t.lua [[ ned.view.current():set_selections({0}) ]]
g.command "compare.revert_hunk"
t.settle()
t.eq(t.buffer("mark.txt"), work, "raw escapes cannot be copied to the work tree")
t.keys "C-x o"
local raw = g.git("rev-parse", ":mark.txt")
g.command "buffer.read_only_toggle"
t.expect_messages "The index is read%-only"
t.eq(t.lua [[ return ned.buffer.get("mark.txt @ index").read_only ]], true, "a toggle leaves raw bytes protected")
t.eq(t.lua [[
  local b = ned.buffer.get("mark.txt @ index")
  return (pcall(function() b.read_only = false end))
]], false, "Lua cannot unlock a raw index view")
t.ok(not pcall(insert_in_index, "mark.txt", "five\n"), "the raw index still rejects edits")
t.ok(t.git.wait(20000))
t.eq(g.git("rev-parse", ":mark.txt"), raw, "a toggle cannot make raw escapes into index text")
t.keys "Q"

compare("git.compare_stage", "west.txt")
g.wait(function() return t.buffer("west.txt @ index") ~= nil end, "west.txt again")
local west = g.git("rev-parse", ":west.txt")
insert_in_index("west.txt", "漢\n")
g.wait(function() return tostring(t.echo()):find("cannot be written in Western", 1, true) end, "the message")
t.eq(g.git("rev-parse", ":west.txt"), west, "the index is as it was")
