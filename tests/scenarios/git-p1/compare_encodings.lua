-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

-- Copying a revision's hunk back to the file preserves its encoding, byte-order mark and line endings.
local t = ned.test
t.resize(160, 40)
local dir = t.git.fixture("hunks")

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
local function wait(ready, what)
  for _ = 1, 200 do
    t.git.wait(50)
    t.settle()
    if ready() then return end
  end
  t.ok(false, what .. "\n" .. t.screen() .. "\n" .. (t.buffer("Messages") or ""))
end
local function run(command)
  t.keys "M-x"
  t.type(command)
  t.keys "RET"
end
local function call(command)
  t.lua(("ned.spawn(function() ned.command.run(%q) end)"):format(command))
end
local function shown()
  return t.lua [[
    local names = {}
    for _, w in ipairs(ned.window.list()) do names[#names + 1] = w.buffer.name end
    return table.concat(names, "|")
  ]]
end
local function select(name)
  t.lua(([[
    for _, w in ipairs(ned.window.list()) do
      if w.buffer.name == %q then w:select() end
    end
    ned.view.current():set_selections({ 0 })
  ]]):format(name))
end
local function hunks()
  return t.lua [[
    local n = 0
    for _, d in ipairs(ned.decor.namespace("git-gutter"):get(ned.buffer.current())) do
      if d.data then n = n + 1 end
    end
    return n
  ]]
end

local bom = "\239\187\191"
local files = {
  { name = "bom.txt", bytes = bom .. "one\ntwo\n", text = "one\ntwo\n" },
  { name = "u16.txt", bytes = "\255\254o\0n\0e\0\n\0t\0w\0o\0\n\0", text = "one\ntwo\n" },
  { name = "both.crlf", bytes = bom .. "one\r\ntwo\r\n", text = "one\r\ntwo\r\n" },
}
write(".gitattributes", "*.crlf text eol=crlf\nu16.txt ident\n")
git("add", ".gitattributes")
for _, file in ipairs(files) do
  write(file.name, file.bytes)
  git("add", file.name)
end
git("commit", "-q", "-m", "Encodings", "--", ".gitattributes", "bom.txt", "u16.txt", "both.crlf")

local function take_back(file, version, open, bytes, meanwhile)
  t.open(dir .. "/" .. file.name)
  t.lua [[ ned.buffer.current():insert(0, "new ") ]]
  wait(function() return hunks() >= 1 end, file.name .. ": the change")
  open(file.name)
  local beside = file.name .. " @ " .. version
  wait(function() return shown() == beside .. "|" .. file.name end, file.name .. " beside " .. version)
  t.eq(t.buffer(beside), file.text, beside)
  if meanwhile then meanwhile(beside) end
  select(file.name)
  call "compare.revert_hunk"
  wait(function() return t.buffer(file.name) == file.text end, file.name .. ": the line is back")
  t.keys "C-x C-s"
  wait(function() return read(file.name) == bytes end, file.name .. " has the bytes Git has")
  select(file.name)
  call "compare.end"
  wait(function() return shown() == file.name end, "the end")
end
local function hunk() run "git.hunk_compare" end
local function menu(command)
  return function(name)
    run(command)
    wait(function() return t.screen():find("default " .. name, 1, true) end, command .. " asks for the file")
    t.keys "RET"
  end
end

for _, file in ipairs(files) do
  take_back(file, "HEAD", hunk, file.bytes)
  take_back(file, "HEAD", menu "git.compare_worktree", file.bytes)
  take_back(file, "index", menu "git.compare_unstaged", file.bytes)
end

for _, file in ipairs(files) do
  local staged = file.bytes:gsub("t(%z?)w", "T%1w")
  write(file.name, staged)
  git("add", file.name)
  t.open(dir .. "/" .. file.name)
  run "buffer.revert"
  wait(function() return t.buffer(file.name):find("Two", 1, true) end, "the staged text")
  local changed = { name = file.name, text = file.text:gsub("two", "Two") }
  take_back(changed, "index", hunk, staged)
end

git("reset", "-q", "--hard")
local file = files[1]
t.open(dir .. "/" .. file.name)
run "buffer.revert"
wait(function() return t.buffer(file.name) == file.text end, "the text of HEAD")
take_back(file, "HEAD", hunk, file.bytes, function(beside)
  select(file.name)
  run "window.split_below"
  wait(function() return shown() == beside .. "|" .. file.name .. "|" .. file.name end, "a third window")
  t.keys "C-x o"
  run "git.find_file"
  wait(function() return t.screen():find("Find file from revision", 1, true) end, "the revision prompt")
  t.type "HEAD"
  t.keys "RET"
  wait(function() return t.screen():find("Find file from HEAD", 1, true) end, "the file prompt")
  t.type(file.name)
  wait(function() return t.lua "local s = ned.picker.session(); return s and s.current" == file.name end, "the file")
  t.keys "RET"
  wait(function() return t.lua "return ned.buffer.current().name" == beside .. "<2>" end, "the visit")
  t.eq(t.buffer(beside), file.text, "the comparison's text")
  run "window.delete"
  wait(function() return shown() == beside .. "|" .. file.name end, "the comparison alone")
end)
wait(function() return t.buffer(file.name .. " @ HEAD") ~= nil end, "the visit stays, with the plain name")
