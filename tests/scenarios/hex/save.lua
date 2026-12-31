-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Hex saves recheck external changes and switch paths only after a successful write.

local t = ned.test
t.area_keys()
t.config [[
  ned.keymap.set("global", "<f9>", "hex.mode")
]]
t.lua [[ ned.opt.server.persistent = false ]]

local function run(command, arg)
  t.lua(([[ ned.spawn(function() ned.command.run(%q, { %q }) end) ]]):format(command, arg))
  t.settle()
end

local function read(path)
  local file = assert(io.open(path, "rb"))
  local bytes = file:read("a")
  file:close()
  return bytes
end

local function write(path, bytes)
  local file = assert(io.open(path, "wb"))
  file:write(bytes)
  file:close()
end

local function asks(question)
  -- The directory length determines whether the question wraps inside a path or at a space.
  local screen = t.screen()
  return screen:gsub("\n", ""):find(question, 1, true) ~= nil
    or screen:gsub("%s*\n%s*", " "):find(question, 1, true) ~= nil
end

local function point()
  return t.lua "return ned.view.current():selections()[1].head"
end

local multi = t.file("multi.bin", ("abcdefghijklmnop"):rep(2))
run("hex.find_file", multi)
t.lua [[ ned.view.current():set_selections({ 10, 78 }) ]]
t.keys "4 1"
t.eq(t.lua "return ned.view.current():selections()[2].head", 80)
t.lua [[ ned.view.current():set_selections({ 52, 120 }) ]]
t.keys "Q C-x C-s"
t.settle()
t.eq(read(multi), ("AQcdefghijklmnop"):rep(2), "both columns edit every cursor")

local other = t.file("relative.bin", ("b"):rep(17))
local relative = t.file("nested/relative.bin", ("a"):rep(17))
t.open(t.file("nested/start.txt", "start"))
t.settle()
run("hex.find_file", "relative.bin:2:11")
t.eq(t.lua "return ned.buffer.current().name", "relative.bin (hex)")
t.eq(point(), 68 + 10)
t.keys "5 a C-x C-s"
t.settle()
t.eq(read(relative), ("a"):rep(16) .. "Z")
t.eq(read(other), ("b"):rep(17))

local data = t.file("data/data.bin", ("\2"):rep(32))
t.touch(data, 1577966400)
run("hex.find_file", data)
write(data, ("\0"):rep(32))
t.touch(data, 1577966400)
run("hex.find_file", data)
t.eq(t.buffer("data.bin (hex)"):sub(11, 14), "0000")

write(data, ("\1"):rep(32))
t.touch(data, 1577966400)
t.type "4"
run("hex.find_file", data)
t.eq(t.lua "return ned.buffer.current().modified", true)
t.eq(t.buffer("data.bin (hex)"):sub(11, 14), "4000")
t.keys "C-x C-s"
t.settle()
t.ok(asks "data.bin changed on disk since the hex view read it; save anyway? (y or n)", "the save asks:\n" .. t.screen())
t.keys "n"
t.settle()
t.eq(read(data), ("\1"):rep(32), "no keeps the changed bytes despite the identical size and time")

t.lua [[ ned.spawn(function() ned.command.run("editor.exit") end) ]]
t.settle()
t.ok(asks "1 hex view has unsaved bytes (data.bin (hex)); exit anyway? (y or n)", "exit asks:\n" .. t.screen())
t.keys "n"
t.settle()
t.eq(t.lua "return ned.buffer.current().name", "data.bin (hex)", "ned stays, the view too")

t.keys "C-x C-s"
t.settle()
t.keys "y"
t.settle()
t.eq(read(data), "\64" .. ("\0"):rep(31), "yes writes the view's bytes")
t.eq(t.lua "return ned.buffer.current().modified", false)

run("hex.goto_offset", "0x0f")
t.keys "a b 1 2"
run("hex.goto_offset", "0x1f")
t.keys "3 4 5"
t.keys "C-x C-s"
t.settle()
local edited = read(data)
t.eq(edited:byte(16), 0xab)
t.eq(edited:byte(17), 0x12)
t.eq(edited:byte(32), 0x35, "the final digit stays under point")

local copy = t.file("copies/copy.bin", "keep")
run("hex.goto_offset", "0")
t.keys "f f"
t.keys "C-x C-w"
t.keys "C-a C-k"
t.type(copy)
t.keys "RET"
t.settle()
t.ok(asks("exists; overwrite?"), t.screen())
t.keys "n"
t.settle()
t.eq(read(copy), "keep")
t.eq(t.lua "return ned.buffer.current().name", "data.bin (hex)")
run("file.write", copy)
t.keys "y"
t.settle()
t.eq(read(copy), "\255" .. edited:sub(2))
t.eq(t.lua "return ned.buffer.current().name", "copy.bin (hex)")
t.eq(t.lua "return ned.buffer.current().modified", false)
run("hex.goto_offset", "1")
t.keys "8 0 C-x C-s"
t.settle()
local copied = "\255\128" .. edited:sub(3)
t.eq(read(copy), copied, "the next save writes bytes to the new file")
t.eq(read(data), edited, "the original file stays put")
run("hex.find_file", copy)
t.eq(t.lua "return ned.buffer.current().name", "copy.bin (hex)")

local rows = t.buffer("copy.bin (hex)")
local function refuses(command, value)
  t.lua(([[
    ned.spawn(function()
      local ok, err = pcall(ned.command.run, %q, { %q })
      refusal = not ok and err.message
    end)
  ]]):format(command, value))
  t.settle()
  t.eq(t.lua "return refusal", "Buffer does not seem to be associated with any file", command)
  t.eq(t.buffer("copy.bin (hex)"), rows)
end
refuses("file.set_line_endings", "CR")
refuses("file.set_encoding", "UTF-16 LE")
refuses("file.reopen_with_encoding", "UTF-8")
t.lua [[
  local b = ned.buffer.current()
  b.read_only = false
  b:replace(0, #b:text(), (b:text():gsub("\n", "\r")))
  b.read_only = true
]]
t.keys "C-x C-s"
t.settle()
t.expect_messages "the view was not saved"
t.eq(read(copy), copied)
t.eq(t.lua "return ned.buffer.current().modified", true)
t.keys "C-x k RET y"
t.settle()

local notes = t.file("data/notes.txt", "one\n")
t.open(notes)
t.lua [[ ned.buffer.get("notes.txt"):insert(0, "my ") ]]
write(notes, "two\n")
for _, shown in ipairs { "nobody reported", "the banner shows" } do
  if shown == "the banner shows" then
    t.open(notes)
    t.settle()
  end
  local banner = t.screen():find("changed on disk by", 1, true) ~= nil
  t.eq(banner, shown == "the banner shows", t.screen())
  t.keys "<f9>"
  t.settle()
  t.eq(t.lua "return ned.buffer.current().mode", "hex")
  t.ok(t.lua "return ned.buffer.current():text()":find("my one.", 1, true), "the unsaved text")
  t.lua "ned.view.current():set_selections({ 10 })"
  t.type "4"
  t.keys "C-x C-s"
  t.settle()
  t.ok(asks "notes.txt changed on disk since the hex view read it; save anyway? (y or n)", shown .. ":\n" .. t.screen())
  t.keys "n"
  t.settle()
  t.eq(read(notes), "two\n", shown)
  t.keys "C-x k RET y"
  t.settle()
end
t.open(notes)
t.keys "C-x C-s"
t.settle()
t.ok(asks "save anyway?", t.screen())
t.keys "y"
t.settle()
t.eq(read(notes), "my one\n", "saved with confirmation")
t.lua [[ ned.buffer.get("notes.txt"):insert(0, "all ") ]]
t.keys "<f9>"
t.settle()
t.lua "ned.view.current():set_selections({ 10 })"
t.type "4"
t.keys "C-x C-s"
t.settle()
t.eq(read(notes), "All my one\n")
t.keys "C-c C-c"
t.settle()
t.eq(t.buffer("notes.txt"), "All my one\n", "the hex save includes the source edits")
t.eq(t.lua "return ned.buffer.current().modified", false)
t.ok(not asks("changed on disk"), t.screen())
t.keys "C-/"
t.settle()
t.eq(t.buffer("notes.txt"), "all my one\n", "undo only the byte edit")
t.eq(t.lua "return ned.buffer.current().modified", true)

for _, name in ipairs { "later.txt", "invalid.txt" } do
  local path = t.file(name, "node\n")
  t.open(path)
  t.type "a "
  t.keys "<f9>"
  t.settle()
  if name == "later.txt" then
    t.lua [[ ned.buffer.get("later.txt"):insert(0, "later ") ]]
    t.keys "4 1"
  else
    t.keys "f f"
  end
  t.keys "C-x C-s"
  t.settle()
  t.eq(read(path), name == "later.txt" and "A node\n" or "\255 node\n")
  t.keys "C-c C-c"
  t.settle()
  t.eq(t.buffer(name), name == "later.txt" and "later a node\n" or "a node\n")
  t.eq(t.lua "return ned.buffer.current().modified", true)
end

local new = data:match("^(.*)/") .. "/new.txt"
t.open(new)
t.settle()
t.keys "<f9>"
t.settle()
t.eq(t.lua "return ned.buffer.current().name", "new.txt (hex)", "hex.mode works in a new file's buffer")
t.eq(t.buffer("new.txt (hex)"), "")
t.keys "C-c C-c"
t.settle()
t.type "a node"
t.keys "<f9>"
t.settle()
t.keys "4 1 C-x C-s"
t.settle()
t.eq(read(new), "A node")
t.keys "C-c C-c"
t.settle()
t.eq(t.buffer("new.txt"), "A node", "the first save creates the source file")
t.eq(t.lua "return ned.buffer.current().modified", false)
t.ok(not asks("changed on disk"), t.screen())
t.keys "C-/"
t.settle()
t.eq(t.buffer("new.txt"), "a node")
t.eq(t.lua "return ned.buffer.current().modified", true)

local size = 3 * 1024 * 1024
local big = t.file("data/big.bin", ("\171"):rep(size))
t.lua(([[ ned.spawn(function()
  ned.command.run("hex.find_file", { %q })
  ned.command.run("hex.goto_offset", { "0x2ffff0" })
end) ]]):format(big))
t.settle()
local view = "big.bin (hex)"
t.eq(t.lua "return ned.buffer.current().name", view)
t.eq(select(2, t.buffer(view):gsub("\n", "")), size // 16, "every row is in")
t.eq(t.lua "return ned.buffer.current().modified", false, "a loaded view is unmodified")
t.eq(point(), 0x2ffff * 68 + 10, "point on the byte asked for")
t.type "1"
t.keys "C-x C-s"
t.settle()
local saved = read(big)
t.eq(#saved, size, "the file keeps its size")
t.eq(saved:byte(0x2ffff0 + 1), 0x1b, "the late byte is saved")
t.eq(saved:byte(0x2ffff0), 0xab, "the byte before is the file's")

write(big, "another version")
t.touch(big, 1577966400)
t.type "3"
t.keys "C-x C-s"
t.settle()
t.ok(asks("save anyway?"), t.screen())
write(big, "another VERSION")
t.touch(big, 1577966400)
t.keys "y"
t.settle()
t.eq(read(big), "another VERSION", "a stale confirmation cannot replace newer bytes")
t.eq(t.lua "return ned.buffer.current().modified", true)
t.keys "C-x C-s"
t.settle()
t.keys "y"
t.settle()
t.eq(#read(big), size)

local jumps=t.file("data/jumps.bin",("0"):rep(size))
t.lua(([[ned.spawn(function()
    ned.command.run("hex.find_file", { %q })
    ned.command.run("hex.goto_offset", {"0x2ffff0"})
    ned.command.run("hex.goto_offset", {"0"})
end)]]):format(jumps))
t.settle()
t.eq(point(),10)

local destination=t.file("data/existing.bin","keep")
t.lua [[ ned.spawn(function() ned.command.run("file.new") end) ]]
t.settle()
t.lua [[ ned.buffer.current():insert(0,"test") ]]
t.keys "<f9>"
t.settle()
t.keys "C-x C-s"
t.settle()
t.keys "C-a C-k"
t.type(destination)
t.keys "RET"
t.settle()
t.ok(asks("exists; overwrite?"),t.screen())
t.keys "n"
t.settle()
t.eq(read(destination),"keep")
