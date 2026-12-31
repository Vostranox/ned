-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc

-- Hard links share one buffer and still refer to one file after saving.
local t = ned.test
t.scheme "ned-adv360"
local a = t.file("links/a.txt", "original\n")
local dir = assert(a:match("^(.*)/a%.txt$"))
local b = dir .. "/b.txt"
t.eq(t.proc.run("ln", a, b).code, 0)

local function disk(path)
  local file = assert(io.open(path, "rb"))
  local text = file:read("a")
  file:close()
  return text
end

t.open(a)
t.open(b)
t.expect_messages "b.txt and "
t.ok(t.buffer "Messages":find("a.txt are the same file", 1, true), t.buffer "Messages")
t.eq(t.lua "return ned.buffer.current().name", "a.txt", "one buffer for both names")

local function save(text)
  t.lua(("ned.buffer.current():insert(0, %q)"):format(text))
  t.keys "C-x C-s"
  t.settle()
  t.ok(not t.lua "return ned.buffer.current().modified", "saved\n" .. t.buffer "Messages")
end

save "first "
t.eq(disk(a), "first original\n")
t.eq(disk(b), "first original\n", "the other name shows the save")

local function reread(text)
  t.lua [[ ned.spawn(function() ned.command.run("buffer.revert") end) ]]
  t.settle()
  t.eq(t.lua "return ned.buffer.current():text()", text, t.buffer "Messages")
end
t.lua(([[ ned.spawn(function() ned.fs.write(%q, "from Lua\n") end) ]]):format(b))
t.settle()
t.eq(disk(a), "from Lua\n", "ned.fs.write")
reread "from Lua\n"
t.lua(([[ ned.spawn(function() ned.command.run("hex.find_file", { %q }) end) ]]):format(b))
t.settle()
t.lua [[ ned.keymap.set("global", "<f9>", "hex.save") ]]
t.keys "t 4 <f9>"
t.settle()
t.eq(disk(b), "From Lua\n", t.buffer "Messages")
t.eq(disk(a), "From Lua\n", "hex.save")
t.open(a)
reread "From Lua\n"
t.lua [[ ned.buffer.current():replace(0, #"From Lua\n", "first original\n") ]]
save ""

if t.windows then
  -- FILE_ADD_FILE on this directory only. Its existing files remain writable.
  t.eq(t.proc.run("icacls.exe", (dir:gsub("/", "\\")), "/deny", "*S-1-1-0:(WD)").code, 0)
else
  t.eq(t.proc.run("chmod", "555", dir).code, 0)
end
save "second "
if not t.windows then t.eq(t.proc.run("chmod", "755", dir).code, 0) end
t.eq(disk(a), "second first original\n")
t.eq(disk(b), "second first original\n", "also where the directory takes no new file")

if not t.windows then
  local copies = t.lua "return ned.dirs.state" .. "/save-copies"
  t.eq(t.proc.run("ls", "-A", copies).stdout, "", "no safety copy stays")
end
