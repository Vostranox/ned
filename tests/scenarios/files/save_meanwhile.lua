-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: watch

-- Approval to overwrite a file applies only to the version seen before the save hooks ran.

local t = ned.test
t.scheme "ned-adv360"
local path = t.file("a.txt", "one\n")
t.resize(#path + 64, 24)
t.config(([[
  writes = 0
  ned.on("buffer.pre_save", function()
    if writes == 0 then
      writes = 1
      ned.fs.write(%q, "agent's version\n")
      -- Long enough for the watch to report the write while the hook still runs.
      ned.sleep(800)
    end
  end)
]]):format(path))
t.open "a.txt"
t.ok(t.ext("watch", "wait_idle"), "the file is watched")
t.settle()
t.lua [[ ned.buffer.get("a.txt"):insert("x") ]]
t.settle()
t.keys "C-x C-s"
t.settle()
t.ext("watch", "wait_idle")
t.settle()

local function disk()
  local file = assert(io.open(path, "rb"))
  local text = file:read("a")
  file:close()
  return text
end

t.eq(disk(), "agent's version\n", "the other writer's text is kept")
t.eq(t.buffer("a.txt"), "xone\n", "the buffer keeps its own")
t.eq(t.lua "return ned.buffer.get('a.txt').modified", true, "and stays modified")
t.ok(t.screen():find("changed on disk", 1, true), "the banner shows")
local messages = t.buffer("Messages")
t.ok(messages:find("a.txt changed on disk", 1, true), messages)
t.ok(not messages:find("Wrote", 1, true), "nothing was written: " .. messages)

t.keys "C-x C-s"
t.settle()
t.ok(t.screen():find("save anyway?", 1, true), t.screen())
t.file("a.txt", "other's version\n")
t.keys "y"
t.settle()
t.eq(disk(), "other's version\n")
t.eq(t.lua "return ned.buffer.current().modified", true)
t.keys "C-x C-s"
t.settle()
t.keys "n"
t.settle()
t.eq(disk(), "other's version\n")
t.keys "C-x C-s"
t.settle()
t.keys "y"
t.settle()
t.eq(disk(), "xone\n", "a yes for this change writes the buffer")
t.eq(t.lua "return ned.buffer.get('a.txt').modified", false)

local existing = t.file("prefix.txt", "keep me")
t.keys "C-/ C-x C-w C-a C-k"
t.type(existing)
t.keys "RET"
t.settle()
t.ok(t.screen():find("exists; overwrite?", 1, true), t.screen())
t.keys "n"
t.settle()
local kept = assert(io.open(existing, "rb"))
t.eq(kept:read("a"), "keep me")
kept:close()
t.eq(t.lua [[ return ned.buffer.current().path ]], path)

t.scheme "emacs"
local ok, why = t.config [[
  ned.on("buffer.pre_save", function()
    if destination then ned.fs.write(destination, "someone else's text") end
  end)
]]
t.ok(ok, why)
for _, first in ipairs {false, true} do
  for _, exists in ipairs {false, true} do
    local name = (first and "first" or "copy") .. (exists and "-existing" or "-new") .. ".txt"
    local target = path:gsub("a%.txt$", name)
    if exists then t.file(name, "original") end
    if first then t.keys "M-x file.new RET" else t.open "a.txt" end
    local original = t.lua [[ return ned.buffer.current().path ]]
    t.lua(("destination = %q"):format(target))
    t.keys(first and "x C-x C-s" or "x C-x C-w")
    t.type(target)
    t.keys "RET"
    if exists then t.keys "y" end
    t.settle()
    local file = assert(io.open(target, "rb"))
    t.eq(file:read("a"), "someone else's text", name)
    file:close()
    t.eq(t.lua [[ return ned.buffer.current().path ]], original, name)
    t.eq(t.lua [[ return ned.buffer.current().modified ]], true, name)
    t.ok(t.buffer("Messages"):find(name .. " changed on disk", 1, true), t.screen())
    t.keys "M-x buffer.kill_current RET y"
  end
end
